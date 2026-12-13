//! Regex violation scanner — port of `src/regex-engine.mjs` (`scanRegex`).
//! Uses `fancy-regex` for lookaround/backref parity with JS RegExp.

use crate::config::ResolvedConfig;
use crate::glob::CompiledGlobs;
use crate::report::Violation;
use crate::rules::packs::Pattern;
use fancy_regex::{Regex, RegexBuilder};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

/// Process-local memoization of expensive, deterministic compile artifacts.
/// Both engines are pure functions of their inputs, so a cache hit returns
/// exactly what a rebuild would produce; matching semantics cannot change.
/// The limit bounds memory for adversarial project rule packs. A fresh CLI
/// process starts with empty caches, so this is not a cross-run result cache
/// (SG-PERF-002): it only removes duplicate work within one invocation
/// (config validation compiles patterns, then scanning compiles them again).
const COMPILE_CACHE_LIMIT: usize = 512;

// Type aliases keep the cache statics readable and clippy-clean
// (type_complexity fires on the raw nested-generic spellings).
type FancyCache = HashMap<(String, String), Arc<Regex>>;
type LiteralProofCache = HashMap<(String, bool), Arc<Vec<NecessaryLiteral>>>;
type MatcherCache = HashMap<(String, String), Arc<Matcher>>;

static FANCY_CACHE: LazyLock<Mutex<FancyCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static LITERALS_CACHE: LazyLock<Mutex<LiteralProofCache>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static MATCHER_CACHE: LazyLock<Mutex<MatcherCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Linear-time matching is preferred. Compatibility features retain an explicit
/// work limit and a proven necessary-literal prefilter, never a rule-ID shortcut.
#[derive(Debug)]
pub(crate) enum Matcher {
    Linear {
        regex: regex::Regex,
        body: String,
        casei: bool,
        necessary: OnceLock<Arc<Vec<NecessaryLiteral>>>,
    },
    Compatibility {
        regex: Arc<Regex>,
        necessary: Arc<Vec<NecessaryLiteral>>,
    },
}

/// Literal proofs need no regex engine unless Unicode case folding is required.
/// Keep the folding engine identical to the original prefilter; ASCII-only
/// comparisons would miss, for example, Kelvin sign / K equivalence.
/// Crate-visible because the `pub(crate)` `Matcher` variants expose it.
#[derive(Debug)]
pub(crate) enum NecessaryLiteral {
    Exact(String),
    Folded(regex::Regex),
}

impl NecessaryLiteral {
    fn new(value: String, casei: bool) -> Option<Self> {
        if !casei {
            return Some(Self::Exact(value));
        }
        regex::RegexBuilder::new(&regex::escape(&value))
            .case_insensitive(true)
            .build()
            .ok()
            .map(Self::Folded)
    }

    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Exact(value) => text.contains(value),
            Self::Folded(regex) => regex.is_match(text),
        }
    }
}

fn normalized_pattern(pattern: &str, flags: &str) -> Result<String, String> {
    if pattern.len() > 64 * 1024 {
        return Err("regex pattern exceeds 64 KiB".into());
    }
    if flags.chars().any(|flag| !"giyums".contains(flag)) {
        return Err(format!("unsupported regex flag in {flags:?}"));
    }
    let mut body = translate_js_unicode_escapes(pattern);
    if !flags.contains('u') {
        body = asciiize_shorthands(&body);
    }
    Ok(body)
}

/// Every returned literal must occur in every successful match. Optional and
/// alternative branches contribute no proof. Advanced control-flow constructs
/// disable the optimization for the whole expression. This is a necessary test,
/// not a replacement for the configured expression.
fn mandatory_literals(expr: &fancy_regex::Expr) -> Option<Vec<(String, bool)>> {
    use fancy_regex::Expr;
    match expr {
        Expr::Empty
        | Expr::Any { .. }
        | Expr::Assertion(_)
        | Expr::Delegate { .. }
        | Expr::GeneralNewline { .. } => Some(vec![]),
        Expr::Literal { val, casei } => Some(vec![(val.clone(), *casei)]),
        Expr::Group(child) => mandatory_literals(child),
        Expr::AtomicGroup(child) => mandatory_literals(child),
        Expr::Repeat { child, lo, .. } => {
            let literals = mandatory_literals(child)?;
            Some(if *lo > 0 { literals } else { vec![] })
        }
        Expr::LookAround(child, _) => {
            mandatory_literals(child)?;
            Some(vec![])
        }
        Expr::Alt(children) => {
            for child in children {
                mandatory_literals(child)?;
            }
            Some(vec![])
        }
        Expr::Concat(children) => {
            let mut literals = Vec::new();
            let mut consecutive: Option<(String, bool)> = None;
            for child in children {
                if let Expr::Literal { val, casei } = child {
                    if let Some((buffer, flag)) = &mut consecutive {
                        if flag == casei {
                            buffer.push_str(val);
                            continue;
                        }
                    }
                    if let Some(previous) = consecutive.take() {
                        literals.push(previous);
                    }
                    consecutive = Some((val.clone(), *casei));
                } else {
                    if let Some(previous) = consecutive.take() {
                        literals.push(previous);
                    }
                    literals.extend(mandatory_literals(child)?);
                }
            }
            if let Some(previous) = consecutive {
                literals.push(previous);
            }
            Some(literals)
        }
        // Backreferences, subroutines, conditionals and backtracking control
        // verbs are valid compatibility expressions, but have no proof here.
        _ => None,
    }
}

fn compile_necessary_literals_uncached(body: &str, casei: bool) -> Vec<NecessaryLiteral> {
    let parse_body = if casei {
        format!("(?i:{body})")
    } else {
        body.to_owned()
    };
    let mut literals = fancy_regex::Expr::parse_tree(&parse_body)
        .ok()
        .and_then(|tree| mandatory_literals(&tree.expr))
        .unwrap_or_default();
    literals.retain(|(value, _)| value.len() >= 2);
    literals.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.cmp(b)));
    literals.dedup();
    literals
        .into_iter()
        .take(8)
        .filter_map(|(value, casei)| NecessaryLiteral::new(value, casei))
        .collect()
}

/// Memoized literal-proof construction: deterministic in (body, casei), so
/// repeat compiles of the same expression share one parse-tree walk.
fn compile_necessary_literals(body: &str, casei: bool) -> Arc<Vec<NecessaryLiteral>> {
    let key = (body.to_string(), casei);
    if let Some(hit) = LITERALS_CACHE.lock().expect("literals cache").get(&key) {
        return hit.clone();
    }
    let computed: Arc<Vec<NecessaryLiteral>> =
        Arc::new(compile_necessary_literals_uncached(body, casei));
    let mut cache = LITERALS_CACHE.lock().expect("literals cache");
    if cache.len() < COMPILE_CACHE_LIMIT {
        cache.insert(key, computed.clone());
    }
    computed
}

/// Compile one rule pattern with the linear-first / compatibility-fallback
/// engine choice. Memoized per (pattern, flags): the result is deterministic,
/// so configuration validation and the scan share one compiled artifact
/// instead of paying for it twice. Public so validation accepts exactly what
/// the scanner can execute (SG-RULE-001 engine policy).
pub(crate) fn compile_matcher(pattern: &str, flags: &str) -> Result<Arc<Matcher>, String> {
    let key = (pattern.to_string(), flags.to_string());
    if let Some(hit) = MATCHER_CACHE.lock().expect("matcher cache").get(&key) {
        return Ok(hit.clone());
    }
    let matcher = Arc::new(build_matcher(pattern, flags)?);
    let mut cache = MATCHER_CACHE.lock().expect("matcher cache");
    if cache.len() < COMPILE_CACHE_LIMIT {
        cache.insert(key, matcher.clone());
    }
    Ok(matcher)
}

fn build_matcher(pattern: &str, flags: &str) -> Result<Matcher, String> {
    let body = normalized_pattern(pattern, flags)?;
    let mut linear = regex::RegexBuilder::new(&body);
    linear
        .case_insensitive(flags.contains('i'))
        .dot_matches_new_line(flags.contains('s'))
        .multi_line(flags.contains('m'))
        .size_limit(8 * 1024 * 1024);
    if let Ok(regex) = linear.build() {
        return Ok(Matcher::Linear {
            regex,
            body,
            casei: flags.contains('i'),
            necessary: OnceLock::new(),
        });
    }
    let regex = compile_line_regex(pattern, flags)?;
    let necessary = compile_necessary_literals(&body, flags.contains('i'));
    Ok(Matcher::Compatibility { regex, necessary })
}

impl Matcher {
    /// A literal absent from the complete file is absent from every line. This
    /// is only a necessary condition: a positive result still requires the
    /// original line-scoped matcher, including its anchors and error handling.
    fn may_match_file(&self, contents: &str) -> bool {
        let necessary = match self {
            Self::Linear {
                body,
                casei,
                necessary,
                ..
            } => necessary.get_or_init(|| compile_necessary_literals(body, *casei)),
            Self::Compatibility { necessary, .. } => necessary,
        };
        necessary.iter().all(|literal| literal.is_match(contents))
    }

    fn should_prefilter_file(&self, line_count: usize, file_count: usize) -> bool {
        // Linear matching already has cheap literal searches. Amortize the
        // auxiliary proof/Unicode regex construction over estimated line visits
        // instead of making a single small-file scan pay duplicate setup costs.
        line_count >= 8
            && match self {
                Self::Linear { .. } => line_count.saturating_mul(file_count) >= 4096,
                Self::Compatibility { .. } => true,
            }
    }

    fn is_match(&self, line: &str) -> Result<bool, String> {
        match self {
            Self::Linear { regex, .. } => Ok(regex.is_match(line)),
            Self::Compatibility { regex, necessary } => {
                if necessary.iter().any(|literal| !literal.is_match(line)) {
                    return Ok(false);
                }
                regex
                    .is_match(line)
                    .map_err(|error| format!("regex work limit/execution failure: {error}"))
            }
        }
    }
}

/// Exercise the same bounded matcher and line-scoped semantics as a real scan.
pub fn evaluate_text_pattern(pattern: &str, flags: &str, text: &str) -> Result<bool, String> {
    let matcher = compile_matcher(pattern, flags)?;
    let mut matched = false;
    for line in text.split('\n') {
        matched |= matcher.is_match(line)?;
    }
    Ok(matched)
}

pub const MAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

struct CompiledPattern<'a> {
    pattern: &'a Pattern,
    re: Arc<Matcher>,
    include: CompiledGlobs,
    exclude: CompiledGlobs,
}

struct LineHit {
    line: u32,
    text: String,
}

/// Replace JS non-`u` ASCII shorthands so `\d`/`\w`/`\s` match ASCII under fancy-regex.
fn asciiize_shorthands(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 16);
    let bytes = pattern.as_bytes();
    let mut i = 0;
    let mut in_class = false;
    // Byte index where an immediate `]` is literal (right after `[` or `[^`).
    let mut class_literal_close: Option<usize> = None;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && !is_escaped(pattern, i) {
            let esc = bytes[i + 1];
            let rep = if in_class {
                match esc {
                    b'd' => Some("0-9"),
                    b'D' => Some("\x00-\x2F\x3A-\u{10FFFF}"),
                    b'w' => Some("0-9A-Za-z_"),
                    b'W' => Some("\x00-\x2F\x3A-\x40\x5B-\x5E\x60-\u{10FFFF}"),
                    b's' => Some(" \t\n\r\x0c\x0b"),
                    b'S' => Some("\x00-\x08\x0B\x0C\x0E-\x1F\x21-\u{10FFFF}"),
                    _ => None,
                }
            } else {
                match esc {
                    b'd' => Some("[0-9]"),
                    b'D' => Some("[^0-9]"),
                    b'w' => Some("[0-9A-Za-z_]"),
                    b'W' => Some("[^0-9A-Za-z_]"),
                    b's' => Some("[\\t\\n\\r\\f\\v ]"),
                    b'S' => Some("[^\\t\\n\\r\\f\\v ]"),
                    _ => None,
                }
            };
            if let Some(r) = rep {
                out.push_str(r);
                i += 2;
                continue;
            }
        }
        let ch = pattern[i..].chars().next().unwrap();
        if !is_escaped(pattern, i) {
            if ch == '[' && !in_class {
                in_class = true;
                let mut start = i + ch.len_utf8();
                if bytes.get(start) == Some(&b'^') {
                    start += 1;
                }
                class_literal_close = Some(start);
            } else if ch == ']' && in_class && class_literal_close != Some(i) {
                in_class = false;
                class_literal_close = None;
            }
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_escaped(s: &str, pos: usize) -> bool {
    let mut slashes = 0usize;
    let mut i = pos;
    while i > 0 {
        i -= 1;
        if s.as_bytes()[i] == b'\\' {
            slashes += 1;
        } else {
            break;
        }
    }
    slashes % 2 == 1
}

/// Translate JS `\uXXXX` (incl. surrogate pairs) to Rust `\u{...}` for fancy-regex.
fn translate_js_unicode_escapes(pattern: &str) -> String {
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'u'
            && !is_escaped(pattern, i)
        {
            if i + 2 < bytes.len() && bytes[i + 2] == b'{' {
                let start = i;
                i += 3;
                while i < bytes.len() && bytes[i] != b'}' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                out.push_str(&pattern[start..i]);
                continue;
            }
            if i + 6 <= bytes.len() && bytes[i + 2..i + 6].iter().all(u8::is_ascii_hexdigit) {
                let hex = &pattern[i + 2..i + 6];
                let code = u32::from_str_radix(hex, 16).unwrap_or(0);
                if (0xD800..=0xDBFF).contains(&code) && i + 12 <= bytes.len() {
                    let rest = &pattern[i + 6..];
                    if rest.starts_with("\\u")
                        && rest.as_bytes()[2..6].iter().all(u8::is_ascii_hexdigit)
                    {
                        let low_hex = &rest[2..6];
                        let low = u32::from_str_radix(low_hex, 16).unwrap_or(0);
                        if (0xDC00..=0xDFFF).contains(&low) {
                            let combined = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                            out.push_str(&format!("\\u{{{combined:X}}}"));
                            i += 12;
                            continue;
                        }
                    }
                }
                out.push_str(&format!("\\u{{{code:X}}}"));
                i += 6;
                continue;
            }
        }
        out.push(pattern[i..].chars().next().unwrap());
        i += pattern[i..].chars().next().unwrap().len_utf8();
    }
    out
}

/// Compile a rule regex for line-by-line scanning (never stateful). Never panics.
/// Memoized per (pattern, flags): the fancy build is deterministic, so the
/// config-validation compile and the later scan compile share one build.
pub fn compile_line_regex(pattern: &str, flags: &str) -> Result<Arc<Regex>, String> {
    let key = (pattern.to_string(), flags.to_string());
    if let Some(hit) = FANCY_CACHE.lock().expect("compile cache").get(&key) {
        return Ok(hit.clone());
    }
    let body = normalized_pattern(pattern, flags)?;
    let mut builder = RegexBuilder::new(&body);
    builder
        .case_insensitive(flags.contains('i'))
        .unicode_mode(true)
        .dot_matches_new_line(flags.contains('s'))
        .multi_line(flags.contains('m'))
        .backtrack_limit(1_000_000);
    let regex: Arc<Regex> = Arc::new(builder.build().map_err(|error| error.to_string())?);
    let mut cache = FANCY_CACHE.lock().expect("compile cache");
    if cache.len() < COMPILE_CACHE_LIMIT {
        cache.insert(key, regex.clone());
    }
    Ok(regex)
}

#[cfg(test)]
fn regex_matches(re: &Regex, line: &str) -> bool {
    re.is_match(line).expect("fixture regex must complete")
}

fn violation_text(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.encode_utf16().count() <= 90 {
        return trimmed.to_string();
    }
    let mut units = 0usize;
    trimmed
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 90
        })
        .collect()
}

/// Outcome of scanning one file in pass 1. All diagnostics are pre-formatted
/// so the ordered merge reproduces single-threaded output exactly.
struct FileScanOutcome {
    /// Formatted "source {file:?}: …" diagnostic; accumulated in file order.
    read_error: Option<String>,
    /// Formatted "rule {id} at {file:?}:{line}: …" diagnostic; masks everything
    /// else, exactly like the original immediate return.
    match_error: Option<String>,
    /// (compiled-pattern index → line hits) for rules that hit in this file.
    hits: Vec<(usize, Vec<LineHit>)>,
    hit_count: usize,
    excerpt_bytes: usize,
}

/// Scan one file exactly as the sequential loop did: read + size limits, then
/// per-rule glob/prefilter gating and per-line matching with local hit
/// accounting. Pure function of (file, compiled rules): safe to run on worker
/// threads; determinism is restored by the ordered merge in the caller.
fn scan_one_file(
    repo_root: &str,
    file: &str,
    file_count: usize,
    compiled: &[CompiledPattern<'_>],
) -> FileScanOutcome {
    let mut outcome = FileScanOutcome {
        read_error: None,
        match_error: None,
        hits: Vec::new(),
        hit_count: 0,
        excerpt_bytes: 0,
    };
    let path = Path::new(repo_root).join(file);
    let read = (|| -> Result<String, String> {
        let handle = std::fs::File::open(&path).map_err(|error| error.to_string())?;
        let mut bytes = Vec::new();
        handle
            .take(MAX_SOURCE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() as u64 > MAX_SOURCE_BYTES {
            return Err("source exceeds 16 MiB regex scan limit".into());
        }
        String::from_utf8(bytes).map_err(|error| error.to_string())
    })();
    let contents = match read {
        Ok(content) => content,
        Err(error) => {
            outcome.read_error = Some(format!("source {file:?}: {error}"));
            return outcome;
        }
    };
    if contents.split('\n').any(|line| line.len() > MAX_LINE_BYTES) {
        outcome.read_error = Some(format!(
            "source {file:?}: line exceeds 1 MiB regex scan limit"
        ));
        return outcome;
    }
    let lines: Vec<&str> = contents.split('\n').collect();
    let is_test_file = crate::enumerate::is_test_file(file);

    for (rule_index, cp) in compiled.iter().enumerate() {
        let p = cp.pattern;
        if is_test_file && !p.scan_test_files.unwrap_or(false) {
            continue;
        }
        if !cp.include.is_empty() && !cp.include.is_match(file) {
            continue;
        }
        if cp.exclude.is_match(file) {
            continue;
        }
        // Amortize the extra whole-file search over multiline inputs. Read
        // and size-limit checks above still run even if no rule can match.
        if cp.re.should_prefilter_file(lines.len(), file_count) && !cp.re.may_match_file(&contents)
        {
            continue;
        }

        let mut per_file: Vec<LineHit> = Vec::new();
        for (i, line) in lines.iter().enumerate() {
            let matched = match cp.re.is_match(line) {
                Ok(matched) => matched,
                Err(error) => {
                    outcome.match_error =
                        Some(format!("rule {} at {file:?}:{}: {error}", p.id, i + 1));
                    return outcome;
                }
            };
            if matched {
                outcome.hit_count += 1;
                outcome.excerpt_bytes = outcome.excerpt_bytes.saturating_add(line.len());
                per_file.push(LineHit {
                    line: (i + 1) as u32,
                    text: (*line).to_string(),
                });
            }
        }
        if !per_file.is_empty() {
            outcome.hits.push((rule_index, per_file));
        }
    }
    outcome
}

/// Two-pass regex scan mirroring `scanRegex` in `regex-engine.mjs`. Per-file
/// work may run across machine parallelism for larger selections; the ordered
/// merge reproduces single-threaded output exactly (SG-PERF-001 determinism).
pub fn scan_regex_checked(
    config: &ResolvedConfig,
    files: &[String],
    file_mode: bool,
) -> Result<Vec<Violation>, Vec<String>> {
    let mut errors = Vec::new();
    let mut compiled = Vec::new();
    for p in &config.patterns {
        let min_files = p.min_files.unwrap_or(1);
        if file_mode && min_files > 1 {
            continue;
        }
        let entry = (|| -> Result<CompiledPattern<'_>, String> {
            Ok(CompiledPattern {
                pattern: p,
                re: compile_matcher(&p.pattern, p.flags.as_deref().unwrap_or(""))?,
                include: CompiledGlobs::new(p.include_globs.as_deref().unwrap_or(&[]))?,
                exclude: CompiledGlobs::new(p.exclude_globs.as_deref().unwrap_or(&[]))?,
            })
        })();
        match entry {
            Ok(entry) => compiled.push(entry),
            Err(error) => errors.push(format!("rule {}: {error}", p.id)),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    if compiled.is_empty() {
        return Ok(vec![]);
    }

    // pass 1: one read per file; hits per pattern id → file → line hits.
    // CPU-bound per-file work is distributed across machine parallelism for
    // larger selections; the ordered merge below reproduces the original
    // single-threaded diagnostics, ordering and limits exactly. Small
    // selections stay sequential so thread-spawn cost never dominates a
    // tiny scan. Concurrency is bounded by the machine's parallelism and is
    // joined before any nested checker scheduling (SG-PERF-001).
    let workers = if files.len() >= 32 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(files.len())
    } else {
        1
    };
    let outcomes: Vec<FileScanOutcome> = if workers > 1 {
        crate::checkers::shared::map_limit(files, workers, |file| {
            scan_one_file(&config.repo_root, file, files.len(), &compiled)
        })
    } else {
        files
            .iter()
            .map(|file| scan_one_file(&config.repo_root, file, files.len(), &compiled))
            .collect()
    };

    let mut hits: HashMap<&str, HashMap<&str, Vec<LineHit>>> = HashMap::new();
    let mut total_hits = 0usize;
    let mut excerpt_bytes = 0usize;
    for (file, outcome) in files.iter().zip(outcomes) {
        // Diagnostics precedence is identical to the sequential loop: a match
        // error masks everything (immediate return), read errors accumulate in
        // file order, and the finding/excerpt limits trigger on the first file
        // whose cumulative contribution crosses them.
        if let Some(error) = outcome.match_error {
            return Err(vec![error]);
        }
        if let Some(error) = outcome.read_error {
            errors.push(error);
            continue;
        }
        total_hits = total_hits.saturating_add(outcome.hit_count);
        excerpt_bytes = excerpt_bytes.saturating_add(outcome.excerpt_bytes);
        if total_hits > crate::protocol::MAX_DIAGNOSTICS || excerpt_bytes > 16 * 1024 * 1024 {
            return Err(vec![
                "regex diagnostics exceed the 10000 finding / 16 MiB excerpt limit".into(),
            ]);
        }
        for (rule_index, per_file) in outcome.hits {
            hits.entry(compiled[rule_index].pattern.id.as_str())
                .or_default()
                .insert(file.as_str(), per_file);
        }
    }

    // pass 2: min_files threshold + expand to violations
    let mut violations = Vec::new();
    for cp in &compiled {
        let p = cp.pattern;
        let min_files = p.min_files.unwrap_or(1);
        let Some(by_file) = hits.get(p.id.as_str()) else {
            continue;
        };
        if by_file.len() < min_files as usize {
            continue;
        }

        let mut files_sorted: Vec<&str> = by_file.keys().copied().collect();
        files_sorted.sort();

        for file in files_sorted {
            let Some(hits_for_file) = by_file.get(file) else {
                continue;
            };
            for hit in hits_for_file {
                violations.push(Violation {
                    id: p.id.clone(),
                    severity: p.severity.clone(),
                    category: p.category.clone().unwrap_or_default(),
                    file: file.to_string(),
                    line: hit.line,
                    full_line: hit.text.clone(),
                    text: violation_text(&hit.text),
                    resolution: p.resolution.clone(),
                    engine: "regex".to_string(),
                });
            }
        }
    }
    if errors.is_empty() {
        Ok(violations)
    } else {
        Err(errors)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scan_regex(config: &ResolvedConfig, files: &[String], file_mode: bool) -> Vec<Violation> {
        scan_regex_checked(config, files, file_mode).expect("fixture scan must complete")
    }
    use crate::hash::line_hash;
    use crate::rules::packs::{self, Pattern};
    use serde_json::Value;
    use std::fs;
    use tempfile::TempDir;

    fn vectors(name: &str) -> Value {
        let p = format!("{}/tests/parity_vectors/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
    }

    fn cfg_path() -> String {
        format!("{}/tests/fixtures/config.toml", env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn compile_lookahead_pattern() {
        let packs = packs::baseline_packs();
        let p = packs["raw-hex"]
            .iter()
            .find(|r| r.id == "raw-rgb-color")
            .unwrap();
        assert!(compile_line_regex(&p.pattern, p.flags.as_deref().unwrap_or("")).is_ok());
    }

    #[test]
    fn compile_lookbehind_pattern() {
        let packs = packs::stack_packs();
        let p = packs["cloudflare"]
            .iter()
            .find(|r| r.id == "waituntil-bare-method-ref")
            .unwrap();
        assert!(compile_line_regex(&p.pattern, p.flags.as_deref().unwrap_or("")).is_ok());
    }

    #[test]
    fn non_u_d_matches_ascii_digit_not_arabic_indic() {
        let re = compile_line_regex(r"\d", "").unwrap();
        assert!(regex_matches(&re, "0"));
        assert!(!regex_matches(&re, "\u{0660}"));
    }

    #[test]
    fn non_u_class_d_matches_ascii_not_arabic_indic() {
        let re = compile_line_regex(r"[\d]", "").unwrap();
        assert!(regex_matches(&re, "0"));
        assert!(!regex_matches(&re, "\u{0660}"));
    }

    #[test]
    fn i_flag_case_insensitive() {
        let re = compile_line_regex("foo", "i").unwrap();
        assert!(regex_matches(&re, "FOO"));
        assert!(regex_matches(&re, "foo"));
    }

    #[test]
    fn u_flag_pattern_compiles() {
        let packs = packs::ux_packs();
        let p = packs["taste"]
            .regex
            .iter()
            .find(|r| r.id == "ux-emoji-in-ui")
            .unwrap();
        let re = compile_line_regex(&p.pattern, p.flags.as_deref().unwrap_or("")).unwrap();
        assert!(regex_matches(&re, "const label = \"🚀 Launch\";"));
    }

    #[test]
    fn regex_compat_matches_js_oracle() {
        for entry in vectors("regex_compat.json").as_array().unwrap() {
            let pattern = entry["pattern"].as_str().unwrap();
            let flags = entry["flags"].as_str().unwrap_or("");
            let id = entry["id"].as_str().unwrap();
            let re =
                compile_line_regex(pattern, flags).unwrap_or_else(|e| panic!("compile {id}: {e}"));
            for case in entry["cases"].as_array().unwrap() {
                let line = case["line"].as_str().unwrap();
                let expect = case["match"].as_bool().unwrap();
                assert_eq!(regex_matches(&re, line), expect, "id={id} line={line:?}");
            }
        }
    }

    #[test]
    fn scan_regex_finds_known_violation() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/bad.ts"), "const x = foo as any;\n").unwrap();

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());

        let files = vec!["src/bad.ts".to_string()];
        let violations = scan_regex(&config, &files, false);
        let v = violations
            .iter()
            .find(|v| v.id == "as-any-cast")
            .expect("as-any-cast violation");
        assert_eq!(v.line, 1);
        assert_eq!(v.severity, "high");
        assert_eq!(v.engine, "regex");
        assert_eq!(line_hash(&v.full_line), line_hash("const x = foo as any;"));
        assert_eq!(v.text, "const x = foo as any;");
    }

    #[test]
    fn scan_regex_file_mode_skips_min_files_gt_one() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.ts"), "eval(x);\n").unwrap();
        fs::write(root.join("src/b.ts"), "eval(y);\n").unwrap();

        let mut config = resolve_config_str_with_root(
            root,
            r#"
baseline = []
rules = []
[gate]
file = ["critical"]
staged = ["critical"]
"#,
        );
        config.patterns.push(Pattern {
            id: "cross-file-eval".into(),
            severity: "critical".into(),
            pattern: r"eval\(".into(),
            resolution: "no eval".into(),
            title: None,
            description: None,
            category: Some("test".into()),
            flags: None,
            canary: None,
            negative_canary: None,
            include_globs: None,
            exclude_globs: None,
            min_files: Some(2),
            scan_test_files: None,
        });

        let files = vec!["src/a.ts".to_string()];
        let violations = scan_regex(&config, &files, true);
        assert!(
            violations.is_empty(),
            "min_files>1 must be skipped in file_mode"
        );
    }

    #[test]
    fn scan_regex_include_exclude_globs() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("tokens")).unwrap();
        fs::write(root.join("src/a.ts"), "color: #ff0044;\n").unwrap();
        fs::write(root.join("tokens/a.ts"), "color: #ff0044;\n").unwrap();

        let mut config = resolve_config_str_with_root(
            root,
            r#"
baseline = []
rules = []
[gate]
file = ["high"]
staged = ["high"]
"#,
        );
        config.patterns.push(Pattern {
            id: "raw-hex-color".into(),
            severity: "high".into(),
            pattern: r"#[0-9a-fA-F]{3,8}\b".into(),
            resolution: "token".into(),
            title: None,
            description: None,
            category: Some("convention".into()),
            flags: None,
            canary: None,
            negative_canary: None,
            include_globs: None,
            exclude_globs: Some(vec!["**/tokens/**".into()]),
            min_files: None,
            scan_test_files: None,
        });

        let files = vec!["src/a.ts".to_string(), "tokens/a.ts".to_string()];
        let violations = scan_regex(&config, &files, false);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].file, "src/a.ts");
    }

    #[test]
    fn scan_regex_reports_unreadable_file_without_panic() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/ok.ts"), "const x = foo as any;\n").unwrap();

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());

        let files = vec!["src/missing.ts".to_string(), "src/ok.ts".to_string()];
        let errors = scan_regex_checked(&config, &files, false).unwrap_err();
        assert!(errors.iter().any(|error| error.contains("missing.ts")));
        let findings = scan_regex_checked(&config, &["src/ok.ts".into()], false).unwrap();
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].file, "src/ok.ts");
    }

    fn resolve_config_str_with_root(root: &std::path::Path, toml: &str) -> ResolvedConfig {
        use crate::config::resolve_config_str;
        let mut config = resolve_config_str(toml).unwrap();
        config.repo_root = root.to_string_lossy().into_owned();
        config
    }
}

#[cfg(test)]
mod performance_tests;
