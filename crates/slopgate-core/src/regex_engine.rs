//! Regex violation scanner — port of `src/regex-engine.mjs` (`scanRegex`).
//! Uses `fancy-regex` for lookaround/backref parity with JS RegExp.

use crate::config::ResolvedConfig;
use crate::glob::CompiledGlobs;
use crate::report::Violation;
use crate::rules::packs::Pattern;
use fancy_regex::{Regex, RegexBuilder};
use std::cell::OnceCell;
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

/// Linear-time matching is preferred. Compatibility features retain an explicit
/// work limit and a proven necessary-literal prefilter, never a rule-ID shortcut.
#[derive(Debug)]
enum Matcher {
    Linear {
        regex: regex::Regex,
        body: String,
        casei: bool,
        necessary: OnceLock<Vec<NecessaryClause>>,
    },
    Compatibility {
        regex: Regex,
        necessary: Vec<NecessaryClause>,
    },
}

/// Literal proofs need no regex engine unless Unicode case folding is required.
/// Keep the folding engine identical to the original prefilter; ASCII-only
/// comparisons would miss, for example, Kelvin sign / K equivalence.
#[derive(Debug)]
enum NecessaryLiteral {
    Exact(String),
    Folded(regex::Regex),
}

impl NecessaryLiteral {
    /// One engine covers every folded alternative of a clause.
    fn folded(values: &[String]) -> Option<Self> {
        let escaped: Vec<String> = values.iter().map(|value| regex::escape(value)).collect();
        regex::RegexBuilder::new(&escaped.join("|"))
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

/// Alternative literals and whether each one is matched case-insensitively.
type LiteralClause = Vec<(String, bool)>;

/// Every successful match contains at least one of these literals. A plain
/// mandatory literal is a clause with a single alternative.
#[derive(Debug)]
struct NecessaryClause(Vec<NecessaryLiteral>);

impl NecessaryClause {
    /// `None` when any alternative cannot be represented: a clause missing one
    /// of its alternatives would reject text that the expression accepts.
    fn new(clause: LiteralClause) -> Option<Self> {
        let (folded, exact): (Vec<_>, Vec<_>) = clause.into_iter().partition(|(_, casei)| *casei);
        let mut literals: Vec<NecessaryLiteral> = exact
            .into_iter()
            .map(|(value, _)| NecessaryLiteral::Exact(value))
            .collect();
        if !folded.is_empty() {
            let values: Vec<String> = folded.into_iter().map(|(value, _)| value).collect();
            literals.push(NecessaryLiteral::folded(&values)?);
        }
        Some(Self(literals))
    }

    fn is_match(&self, text: &str) -> bool {
        self.0.iter().any(|literal| literal.is_match(text))
    }
}

/// Alternations wider than this carry no proof; searching for every branch
/// would cost more than the expression itself.
const MAX_CLAUSE_ALTERNATIVES: usize = 32;

/// Length of a clause's least selective alternative.
fn shortest_alternative(clause: &LiteralClause) -> usize {
    clause
        .iter()
        .map(|(value, _)| value.len())
        .min()
        .unwrap_or(0)
}

/// Most selective clauses first; the remaining keys only fix the order.
fn compare_clauses(a: &LiteralClause, b: &LiteralClause) -> std::cmp::Ordering {
    shortest_alternative(b)
        .cmp(&shortest_alternative(a))
        .then_with(|| a.len().cmp(&b.len()))
        .then_with(|| a.cmp(b))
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

/// Every returned clause must hold for every successful match. Optional
/// branches contribute no proof. An alternation contributes one clause, the
/// union of its branches' most selective clauses, and only when every branch
/// has one. Advanced control-flow constructs disable the optimization for the
/// whole expression. This is a necessary test, not a replacement for the
/// configured expression.
fn mandatory_clauses(expr: &fancy_regex::Expr) -> Option<Vec<LiteralClause>> {
    use fancy_regex::Expr;
    match expr {
        Expr::Empty
        | Expr::Any { .. }
        | Expr::Assertion(_)
        | Expr::Delegate { .. }
        | Expr::GeneralNewline { .. } => Some(vec![]),
        Expr::Literal { val, casei } => Some(vec![vec![(val.clone(), *casei)]]),
        Expr::Group(child) => mandatory_clauses(child),
        Expr::AtomicGroup(child) => mandatory_clauses(child),
        Expr::Repeat { child, lo, .. } => {
            let clauses = mandatory_clauses(child)?;
            Some(if *lo > 0 { clauses } else { vec![] })
        }
        Expr::LookAround(child, _) => {
            mandatory_clauses(child)?;
            Some(vec![])
        }
        Expr::Alt(children) => {
            let mut union = Vec::new();
            let mut every_branch_proven = true;
            for child in children {
                let best = mandatory_clauses(child)?
                    .into_iter()
                    .filter(|clause| shortest_alternative(clause) >= 2)
                    .min_by(compare_clauses);
                match best {
                    Some(clause) => union.extend(clause),
                    None => every_branch_proven = false,
                }
            }
            union.sort();
            union.dedup();
            let proven = every_branch_proven && union.len() <= MAX_CLAUSE_ALTERNATIVES;
            Some(if proven { vec![union] } else { vec![] })
        }
        Expr::Concat(children) => {
            let mut clauses = Vec::new();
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
                        clauses.push(vec![previous]);
                    }
                    consecutive = Some((val.clone(), *casei));
                } else {
                    if let Some(previous) = consecutive.take() {
                        clauses.push(vec![previous]);
                    }
                    clauses.extend(mandatory_clauses(child)?);
                }
            }
            if let Some(previous) = consecutive {
                clauses.push(vec![previous]);
            }
            Some(clauses)
        }
        // Backreferences, subroutines, conditionals and backtracking control
        // verbs are valid compatibility expressions, but have no proof here.
        _ => None,
    }
}

fn compile_necessary_clauses(body: &str, casei: bool) -> Vec<NecessaryClause> {
    let parse_body = if casei {
        format!("(?i:{body})")
    } else {
        body.to_owned()
    };
    let mut clauses = fancy_regex::Expr::parse_tree(&parse_body)
        .ok()
        .and_then(|tree| mandatory_clauses(&tree.expr))
        .unwrap_or_default();
    clauses.retain(|clause| shortest_alternative(clause) >= 2);
    clauses.sort_by(compare_clauses);
    clauses.dedup();
    clauses
        .into_iter()
        .take(8)
        .filter_map(NecessaryClause::new)
        .collect()
}

/// The proof for an expression that the `regex` crate may match. It is read off
/// fancy-regex's parse, so it counts only where both parsers read the expression alike.
fn compile_linear_clauses(body: &str, casei: bool) -> Vec<NecessaryClause> {
    if parsers_agree(body) {
        compile_necessary_clauses(body, casei)
    } else {
        vec![]
    }
}

/// The parsers scope inline flags differently, and only the `regex` crate accepts a count
/// that contains spaces or follows another quantifier. A character class cannot hold either.
fn parsers_agree(body: &str) -> bool {
    let mut class_start = None;
    for (at, character) in body.char_indices() {
        if is_escaped(body, at) {
            continue;
        }
        let rest = &body[at + character.len_utf8()..];
        match (class_start, character) {
            // A bracket right behind the opening one is an ordinary character.
            (Some(start), ']') if at > start => class_start = None,
            (Some(_), _) => {}
            (None, '[') => class_start = Some(at + 1 + usize::from(rest.starts_with('^'))),
            (None, '(') if sets_flags(rest) => return false,
            (None, '{') if !is_single_count(&body[..at], rest) => return false,
            _ => {}
        }
    }
    true
}

fn sets_flags(group: &str) -> bool {
    matches!(group.as_bytes(), [b'?', flag, ..]
        if *flag == b'-' || (flag.is_ascii_alphabetic() && *flag != b'P'))
}

fn is_single_count(before: &str, after: &str) -> bool {
    let is_count = |count: &str| {
        count.starts_with(|first: char| first.is_ascii_digit())
            && count
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b',')
    };
    !before.ends_with(['*', '+', '?', '}'])
        && after
            .split_once('}')
            .is_some_and(|(count, _)| is_count(count))
}

fn compile_matcher(pattern: &str, flags: &str) -> Result<Matcher, String> {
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
    let necessary = compile_necessary_clauses(&body, flags.contains('i'));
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
            } => necessary.get_or_init(|| compile_linear_clauses(body, *casei)),
            Self::Compatibility { necessary, .. } => necessary,
        };
        necessary.iter().all(|clause| clause.is_match(contents))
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
                if necessary.iter().any(|clause| !clause.is_match(line)) {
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

/// The proof and the engine stay empty until a scanned file needs them.
struct ScopedPattern<'a> {
    pattern: &'a Pattern,
    include: CompiledGlobs,
    exclude: CompiledGlobs,
    necessary: OnceCell<Vec<NecessaryClause>>,
    matcher: OnceCell<Matcher>,
}

impl ScopedPattern<'_> {
    fn flags(&self) -> &str {
        self.pattern.flags.as_deref().unwrap_or("")
    }

    fn covers(&self, file: &str, is_test_file: bool) -> bool {
        (!is_test_file || self.pattern.scan_test_files.unwrap_or(false))
            && (self.include.is_empty() || self.include.is_match(file))
            && !self.exclude.is_match(file)
    }

    /// Building an engine costs more than scanning a few ordinary files with it. The
    /// necessary-literal proof needs none, so it goes first: no literal in the
    /// file means no line can match. `Ok(None)` is that proof.
    fn matcher_for(&self, contents: &str) -> Result<Option<&Matcher>, String> {
        if let Some(matcher) = self.matcher.get() {
            return Ok(Some(matcher));
        }
        let necessary = match self.necessary.get() {
            Some(necessary) => necessary,
            None => {
                let body = normalized_pattern(&self.pattern.pattern, self.flags())?;
                self.necessary
                    .get_or_init(|| compile_linear_clauses(&body, self.flags().contains('i')))
            }
        };
        if !necessary.iter().all(|clause| clause.is_match(contents)) {
            return Ok(None);
        }
        let matcher = compile_matcher(&self.pattern.pattern, self.flags())?;
        Ok(Some(self.matcher.get_or_init(|| matcher)))
    }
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

/// Reject a rule the expression parser cannot read, without building an engine.
/// The scan still compiles every rule it uses and reports one that does not build.
pub fn check_syntax(pattern: &str, flags: &str) -> Result<(), String> {
    let body = normalized_pattern(pattern, flags)?;
    fancy_regex::Expr::parse_tree(&body)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Compile a rule regex for line-by-line scanning (never stateful). Never panics.
pub fn compile_line_regex(pattern: &str, flags: &str) -> Result<Regex, String> {
    let body = normalized_pattern(pattern, flags)?;
    let mut builder = RegexBuilder::new(&body);
    builder
        .case_insensitive(flags.contains('i'))
        .unicode_mode(true)
        .dot_matches_new_line(flags.contains('s'))
        .multi_line(flags.contains('m'))
        .backtrack_limit(1_000_000);
    builder.build().map_err(|error| error.to_string())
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

/// Two-pass regex scan mirroring `scanRegex` in `regex-engine.mjs`.
///
/// Engines are built for the rules that some file needs. That every rule compiles is
/// checked when the configuration is loaded, except for the scan of one edited file.
/// `file_mode` is that scan. It leaves out rules that compare several files.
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
        let entry = (|| -> Result<ScopedPattern<'_>, String> {
            Ok(ScopedPattern {
                pattern: p,
                include: CompiledGlobs::new(p.include_globs.as_deref().unwrap_or(&[]))?,
                exclude: CompiledGlobs::new(p.exclude_globs.as_deref().unwrap_or(&[]))?,
                necessary: OnceCell::new(),
                matcher: OnceCell::new(),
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

    // pass 1: one read per file; hits per pattern id → file → line hits
    let mut hits: HashMap<&str, HashMap<&str, Vec<LineHit>>> = HashMap::new();
    let mut total_hits = 0usize;
    let mut excerpt_bytes = 0usize;
    for file in files {
        let path = Path::new(&config.repo_root).join(file);
        let read = (|| -> Result<String, String> {
            let file = std::fs::File::open(&path).map_err(|error| error.to_string())?;
            let mut bytes = Vec::new();
            file.take(MAX_SOURCE_BYTES + 1)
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
                errors.push(format!("source {file:?}: {error}"));
                continue;
            }
        };
        if contents.split('\n').any(|line| line.len() > MAX_LINE_BYTES) {
            errors.push(format!(
                "source {file:?}: line exceeds 1 MiB regex scan limit"
            ));
            continue;
        }
        let lines: Vec<&str> = contents.split('\n').collect();
        let is_test_file = crate::enumerate::is_test_file(file);

        for cp in &compiled {
            let p = cp.pattern;
            if !cp.covers(file, is_test_file) {
                continue;
            }
            let matcher = match cp.matcher_for(&contents) {
                Ok(Some(matcher)) => matcher,
                Ok(None) => continue,
                Err(error) => {
                    errors.push(format!("rule {}: {error}", p.id));
                    continue;
                }
            };
            // Amortize the extra whole-file search over multiline inputs. Read
            // and size-limit checks above still run even if no rule can match.
            if matcher.should_prefilter_file(lines.len(), files.len())
                && !matcher.may_match_file(&contents)
            {
                continue;
            }

            let mut per_file: Vec<LineHit> = Vec::new();
            for (i, line) in lines.iter().enumerate() {
                let matched = match matcher.is_match(line) {
                    Ok(matched) => matched,
                    Err(error) => {
                        return Err(vec![format!(
                            "rule {} at {file:?}:{}: {error}",
                            p.id,
                            i + 1
                        )]);
                    }
                };
                if matched {
                    total_hits += 1;
                    excerpt_bytes = excerpt_bytes.saturating_add(line.len());
                    if total_hits > crate::protocol::MAX_DIAGNOSTICS
                        || excerpt_bytes > 16 * 1024 * 1024
                    {
                        return Err(vec![
                            "regex diagnostics exceed the 10000 finding / 16 MiB excerpt limit"
                                .into(),
                        ]);
                    }
                    per_file.push(LineHit {
                        line: (i + 1) as u32,
                        text: (*line).to_string(),
                    });
                }
            }
            if !per_file.is_empty() {
                hits.entry(&p.id)
                    .or_default()
                    .insert(file.as_str(), per_file);
            }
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

    /// The text rules leave code to the structural rules only where those run.
    fn text_only_config() -> String {
        let shared = fs::read_to_string(cfg_path()).unwrap();
        format!("astEnabled = false\n{shared}")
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

        let config = resolve_config_str_with_root(root, &text_only_config());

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

        let config = resolve_config_str_with_root(root, &text_only_config());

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
