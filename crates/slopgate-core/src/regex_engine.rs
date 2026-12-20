//! Regex violation scanner — port of `src/regex-engine.mjs` (`scanRegex`).
//! Uses `fancy-regex` for lookaround/backref parity with JS RegExp.

use crate::config::ResolvedConfig;
use crate::glob::CompiledGlobs;
use crate::hash::hex;
use crate::report::Violation;
use crate::rules::packs::Pattern;
use fancy_regex::{Regex, RegexBuilder};
use sha2::{Digest as Sha2Digest, Sha256};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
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

/// Test-only instrumentation for the mid-scan cancel race stress test
/// (REVIEW-LOG E4): counts phase-1 walks that truncated at the 1024-line
/// cancel poll. Compiled out of every non-test build; it lets the stress
/// test prove the race path actually executed instead of passing
/// vacuously.
#[cfg(test)]
static MID_SCAN_ABORT_COUNT: AtomicUsize = AtomicUsize::new(0);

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

/// File-local limit test. A file whose own contribution crosses a limit
/// decides the violation by itself: the merge's cumulative counters grow
/// monotonically from ≥ 0, so the limit error fires at or before this file —
/// later files in order can never influence the outcome.
fn crossed_local_limits(hit_count: usize, excerpt_bytes: usize) -> bool {
    hit_count > crate::protocol::MAX_DIAGNOSTICS || excerpt_bytes > 16 * 1024 * 1024
}

/// Phase-1 (bounded collection) per-file outcome: compact facts that let the
/// ordered merge replay the sequential scan's exact limit/error decisions —
/// no finding text is buffered during parallel collection, and every counter
/// is bounded by the scan's own limits.
#[derive(Default)]
struct FileScanFacts {
    /// Formatted "source {file:?}: …" diagnostic; accumulated in file order.
    read_error: Option<String>,
    /// Formatted "rule {id} at {file:?}:{line}: …" diagnostic — the first
    /// fatal match error inside this file (rule/line order); masks everything.
    match_error: Option<String>,
    /// Matched lines recorded before `match_error` fired (and their summed
    /// excerpt length). Lets the merge decide whether the cumulative limits
    /// were already crossed at the match error's position.
    hits_before_match_error: usize,
    bytes_before_match_error: usize,
    /// Total matched lines / excerpt bytes inside this file. When the worker
    /// stopped at its file-local bound, these are the values at the stop —
    /// sufficient on their own to decide the violation (cumulative grows
    /// monotonically from ≥ 0).
    hit_count: usize,
    excerpt_bytes: usize,
    /// sha256 (hex) of the file contents, recorded for hit-carrying files so
    /// phase 2 can prove the file did not change between phases (fail-closed
    /// TOCTOU guard). `None` for clean files and for limit-crossing files,
    /// which decide the violation without phase 2.
    content_fingerprint: Option<String>,
    /// Byte length of the successfully-read contents. The phase-2 dispatch
    /// combines this with `excerpt_bytes` to bound how many detail workers
    /// may run at once, so near-limit selections cannot multiply peak RSS
    /// by machine width.
    content_bytes: usize,
}

/// Phase-2 (detail collection) per-file outcome, requested only for files the
/// ordered merge proved non-fatal and hit-carrying. Their combined recorded
/// text is bounded by the limits that did not fire (≤ 10 000 findings,
/// ≤ 16 MiB excerpt).
struct FileScanDetails {
    /// (compiled rule index → line hits). Empty when the file carries none.
    hits: Vec<(usize, Vec<LineHit>)>,
    /// Fail-closed guard: set when the rescan observes a condition phase 1
    /// proved impossible (the file changed between phases — a concurrent
    /// writer). The scan reports incomplete instead of silently wrong.
    anomaly: Option<String>,
}

/// One hit-carrying file admitted to phase 2 by the ordered merge: its
/// index, the phase-1 content fingerprint the rescan must reproduce (the
/// fail-closed TOCTOU guard), and the phase-1 size accounting the memory
/// guard uses to bound concurrent detail workers.
struct ContributingFile {
    index: usize,
    fingerprint: Option<String>,
    excerpt_bytes: usize,
    content_bytes: usize,
}

/// Phase-2 memory-guard budget. Each in-flight detail worker transiently
/// holds the file's contents plus its regenerated hit text (estimated as
/// `content_bytes` plus `excerpt_bytes`). Capping concurrency so the summed
/// estimate stays under this keeps the peak of near-limit selections O(1)
/// instead of O(limits × machine width). Selections far from the limits have
/// tiny per-file retentions, so the cap never binds there and full
/// parallelism is kept. Phase 1 applies the analogous guard through
/// `PHASE_ONE_MEMORY_BUDGET`: wave-file sizes are known before dispatch
/// (one fstat per file), so its worker count is capped the same way.
const PHASE_TWO_MEMORY_BUDGET: usize = 4 * 1024 * 1024;

/// Worker ceiling from the worst contributing file's estimated retention.
/// Pure scheduling input: `map_limit` preserves input order for any worker
/// count, so the violation output is identical at every value (SG-PERF-001).
fn phase_two_memory_cap(contributing: &[ContributingFile]) -> usize {
    let worst = contributing
        .iter()
        .map(|f| f.content_bytes.saturating_add(f.excerpt_bytes))
        .max()
        .unwrap_or(1);
    (PHASE_TWO_MEMORY_BUDGET / worst.max(1)).max(1)
}

/// Phase-1 memory-guard budget: the same 4 MiB envelope as the phase-2
/// guard, applied to the parallel wave's sustained content retention. Each
/// wave worker's read is bounded at `MAX_SOURCE_BYTES + 1` and its live
/// retention is the file's own contents, so capping the worker count so
/// the largest file's bounded read times the workers stays under this
/// keeps near-limit parallel shapes O(1) instead of O(machine width).
const PHASE_ONE_MEMORY_BUDGET: usize = 4 * 1024 * 1024;

/// Worker ceiling from the largest wave file's bounded read retention
/// (`min(file size, MAX_SOURCE_BYTES + 1)` per file). Pure scheduling
/// input: `map_limit` preserves input order for any worker count, so the
/// violation output is identical at every value (SG-PERF-001). A worst
/// size of zero (no wave files, or every file empty) never binds; anything
/// larger floors the ceiling at one worker rather than dropping to zero.
fn phase_one_memory_cap(sizes: &[usize]) -> usize {
    match sizes.iter().copied().max() {
        None | Some(0) => usize::MAX,
        Some(worst) => (PHASE_ONE_MEMORY_BUDGET / worst).max(1),
    }
}

/// Phase-1 wave worker count: the machine-width choice narrowed by the
/// size-aware memory guard. Stats each wave file once (`fs::metadata`;
/// paid only on the branch that dispatches a wave — the index-0 probe
/// runs first, and an early-cancel shape never reaches here, so the extra
/// syscalls cost nothing when no wave runs). A stat failure maps to
/// `usize::MAX`, which is fail-closed: the ceiling floors to one worker.
/// The index-0 file is excluded from the sizing: the probe scans it
/// single-threaded and releases its contents before the wave starts, so
/// it is never concurrent with wave retention.
fn phase_one_wave_workers(
    repo_root: &str,
    wave_files: &[impl AsRef<str>],
    machine_width: usize,
) -> usize {
    if machine_width <= 1 {
        return 1;
    }
    let sizes: Vec<usize> = wave_files
        .iter()
        .map(|file| {
            std::fs::metadata(Path::new(repo_root).join(file.as_ref()))
                .map(|m| m.len().min(MAX_SOURCE_BYTES + 1) as usize)
                .unwrap_or(usize::MAX)
        })
        .collect();
    machine_width.min(phase_one_memory_cap(&sizes))
}

// Test-only observable for the phase-1 wave dispatch: the worker count
// `scan_regex_checked` actually hands to the ordered pool. Thread-local so
// parallel test threads never observe each other's dispatches (the
// `MID_SCAN_ABORT_COUNT` static works only because its write is gated on
// the stress shape's abort path; a dispatch record would race across every
// wave test). The `usize::MAX` sentinel means "no wave dispatched on this
// thread" — also the expected value on single-processor hosts, where the
// serial branch runs instead.
#[cfg(test)]
std::thread_local! {
    static PHASE_ONE_DISPATCHED_WORKERS: AtomicUsize = const { AtomicUsize::new(usize::MAX) };
}

/// Identity in production; in test builds it records the limit the phase-1
/// wave is dispatched with. Wrapping the argument AT THE CALL SITE is the
/// point: on any host wide enough to dispatch a wave, an edit that passes
/// `workers` instead of `wave_workers` records the wrong value, and
/// dropping the wrapper leaves the sentinel — so both regressions fail the
/// dispatch-consumption pin instead of silently restoring machine-width
/// wave retention (SG-PERF-001 keeps that invisible to output-identity
/// tests).
fn wave_dispatch_limit(n: usize) -> usize {
    #[cfg(test)]
    PHASE_ONE_DISPATCHED_WORKERS.with(|cell| cell.store(n, Ordering::Relaxed));
    n
}

/// One file's walk, shared by both phases. `details` collects hit text only
/// when requested (phase 2); phase 1 passes `None` and receives compact facts,
/// stopping at the file-local bound (the violation is already decided there).
/// `cancel` (phase 1 only) carries the shared cancel atomic plus this file's
/// index: the walk truncates itself once a lower-indexed file has decided the
/// violation, because the ordered merge never consults files past the decider.
/// Pure function of (file, compiled rules): safe on worker threads;
/// determinism is restored by the ordered merge in the caller.
fn scan_file_walk(
    repo_root: &str,
    file: &str,
    file_count: usize,
    compiled: &[CompiledPattern<'_>],
    mut details: Option<&mut Vec<(usize, Vec<LineHit>)>>,
    cancel: Option<(&AtomicUsize, usize)>,
) -> FileScanFacts {
    let mut facts = FileScanFacts {
        read_error: None,
        match_error: None,
        hits_before_match_error: 0,
        bytes_before_match_error: 0,
        hit_count: 0,
        excerpt_bytes: 0,
        content_fingerprint: None,
        content_bytes: 0,
    };
    let path = Path::new(repo_root).join(file);
    let read = (|| -> Result<String, String> {
        let handle = std::fs::File::open(&path).map_err(|error| error.to_string())?;
        // Pre-size the buffer from the open handle's metadata — an fstat on
        // the already-open fd, no extra syscall. `read_to_end` on a fresh
        // Vec grows geometrically and transiently holds the old plus the
        // new buffer (up to ~1.7x the file size per worker); near-limit
        // parallel phase-1 shapes multiply that churn by machine width. The
        // capacity is only a hint: a file that grows past it still reads to
        // completion (read_to_end regrows), and the take bound caps any
        // single allocation at 16 MiB + 1.
        let size_hint = handle
            .metadata()
            .map(|m| m.len().min(MAX_SOURCE_BYTES + 1) as usize)
            .unwrap_or(0);
        let mut bytes = Vec::with_capacity(size_hint);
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
            facts.read_error = Some(format!("source {file:?}: {error}"));
            return facts;
        }
    };
    // Recorded for the phase-2 memory guard; files that error out below
    // (line-limit) or are skipped dead-on-arrival never contribute, so a
    // stale value here is unobservable.
    facts.content_bytes = contents.len();
    // Dead-on-arrival check: a lower-indexed file may have published its
    // limit crossing while this worker was blocked on I/O. Default facts
    // are exactly what the claim-time skip produces, and the merge never
    // consults files after the decider, so truncating here is unobservable.
    if cancel.is_some_and(|(cancel_after, index)| index > cancel_after.load(Ordering::Relaxed)) {
        return FileScanFacts::default();
    }
    if contents.split('\n').any(|line| line.len() > MAX_LINE_BYTES) {
        facts.read_error = Some(format!(
            "source {file:?}: line exceeds 1 MiB regex scan limit"
        ));
        return facts;
    }
    // Lazy line iteration: collecting split's output pins a Vec of one
    // (pointer, length) pair per line — up to ~16 MiB for a newline-filled
    // 1 MiB file — multiplied by concurrent workers. The prefilter only needs
    // the line count, which split('\n') defines as the number of '\n'
    // characters plus one.
    let line_count = contents.matches('\n').count() + 1;
    let is_test_file = crate::enumerate::is_test_file(file);
    let recording = details.is_some();
    let mut aborted = false;

    'rules: for (rule_index, cp) in compiled.iter().enumerate() {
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
        if cp.re.should_prefilter_file(line_count, file_count) && !cp.re.may_match_file(&contents) {
            continue;
        }

        let mut per_file: Vec<LineHit> = Vec::new();
        for (i, line) in contents.split('\n').enumerate() {
            // Mid-scan abort: once a lower-indexed file has decided the
            // violation, this file sits past the decider and the merge will
            // never read its facts, so truncating cannot change the outcome.
            // The mask keeps the common path to one predictable branch per
            // line (the atomic loads only once per 1024 lines, and files
            // shorter than the interval never load it at all).
            if cancel.is_some_and(|(cancel_after, index)| {
                (i & 1023) == 1023 && index > cancel_after.load(Ordering::Relaxed)
            }) {
                aborted = true;
                #[cfg(test)]
                MID_SCAN_ABORT_COUNT.fetch_add(1, Ordering::Relaxed);
                break 'rules;
            }
            let matched = match cp.re.is_match(line) {
                Ok(matched) => matched,
                Err(error) => {
                    facts.match_error =
                        Some(format!("rule {} at {file:?}:{}: {error}", p.id, i + 1));
                    facts.hits_before_match_error = facts.hit_count;
                    facts.bytes_before_match_error = facts.excerpt_bytes;
                    return facts;
                }
            };
            if matched {
                facts.hit_count += 1;
                facts.excerpt_bytes = facts.excerpt_bytes.saturating_add(line.len());
                if recording {
                    per_file.push(LineHit {
                        line: (i + 1) as u32,
                        text: line.to_string(),
                    });
                }
                // Phase-1 bound: once this file alone crosses a limit, the
                // merge's cumulative check (monotonic, starting from ≥ 0)
                // crosses at or before this point, so the reported counters
                // decide the violation on their own. Phase 2 never reaches
                // this branch: the merge proved no violation is possible.
                if !recording && crossed_local_limits(facts.hit_count, facts.excerpt_bytes) {
                    break 'rules;
                }
            }
        }
        if recording {
            if let Some(out) = details.as_mut() {
                if !per_file.is_empty() {
                    out.push((rule_index, per_file));
                }
            }
        }
    }
    // Content fingerprint for the phase-2 fail-closed guard (both phases):
    // recorded for hit-carrying files whose limits did not fire. A
    // limit-crossing file decides the violation without phase 2, and an
    // aborted file sits past the decider the merge already returned at, so
    // hashing either would be wasted work; read/match errors returned above
    // never get here, and clean files carry no hits to prove.
    if facts.hit_count > 0
        && !aborted
        && !crossed_local_limits(facts.hit_count, facts.excerpt_bytes)
    {
        let mut h = Sha256::new();
        h.update(contents.as_bytes());
        facts.content_fingerprint = Some(hex(&h.finalize()));
    }
    facts
}

/// Phase-2 worker: rescan one proven-non-fatal, hit-carrying file and record
/// its hit details. Any observed error means the tree changed between phases
/// (concurrent writer) — fail closed rather than emit a silently wrong result.
fn scan_file_details(
    repo_root: &str,
    file: &str,
    file_count: usize,
    compiled: &[CompiledPattern<'_>],
    expected_fingerprint: Option<&str>,
) -> FileScanDetails {
    let mut hits: Vec<(usize, Vec<LineHit>)> = Vec::new();
    // Phase 2 runs only for trees the merge proved non-fatal: no cancel can
    // fire there, so the walk takes no cancel slot.
    let facts = scan_file_walk(repo_root, file, file_count, compiled, Some(&mut hits), None);
    let anomaly = facts.read_error.or(facts.match_error).or_else(|| {
        // TOCTOU guard: phase 1 proved this file non-fatal and hit-carrying
        // and recorded its content hash. The rescan must observe the same
        // content — a different fingerprint, or hits that vanished from a
        // file phase 1 proved dirty, means a concurrent writer replaced the
        // file between phases. Fail closed instead of reporting a silently
        // wrong (clean) result.
        match (&facts.content_fingerprint, expected_fingerprint) {
            (Some(current), Some(expected)) if current == expected => None,
            (_, Some(_)) => Some(format!("source {file:?} changed between scan phases")),
            _ => None,
        }
    });
    FileScanDetails { hits, anomaly }
}

/// Phase-1 worker body with the early-cancel protocol: a file that starts
/// after some earlier-indexed file crossed a local limit returns empty facts
/// (the merge fires the limit error at or before the crossing file, so later
/// files can never influence the outcome). Files at or before the crossing
/// index keep complete facts, keeping every decision bit-identical. The walk
/// also polls the cancel atomically mid-scan, so a file already in flight
/// truncates instead of finishing its remaining lines once a lower-indexed
/// file has decided the violation — its truncated facts belong to files the
/// merge never consults, so every decision stays bit-identical.
fn scan_file_with_cancel(
    cancel_after: &AtomicUsize,
    repo_root: &str,
    files: &[String],
    compiled: &[CompiledPattern<'_>],
    index: usize,
) -> FileScanFacts {
    if index > cancel_after.load(Ordering::Acquire) {
        return FileScanFacts::default();
    }
    let facts = scan_file_walk(
        repo_root,
        &files[index],
        files.len(),
        compiled,
        None,
        Some((cancel_after, index)),
    );
    if crossed_local_limits(facts.hit_count, facts.excerpt_bytes) {
        cancel_after.fetch_min(index, Ordering::Release);
    }
    facts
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

    // pass 1 (bounded collection): workers compute compact per-file facts —
    // counters, the first match error, and pre-error hit totals — without
    // buffering any finding text. Peak memory therefore stays at the scan's
    // own limits regardless of tree shape. The ordered merge below replays
    // the sequential scan's exact fatal decisions. Small selections stay
    // sequential so thread-spawn cost never dominates a tiny scan; worker
    // concurrency is bounded by machine parallelism and joined before any
    // nested checker scheduling (SG-PERF-001).
    let workers = if files.len() >= 32 {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(files.len())
    } else {
        1
    };
    // Index-granular early cancel: once a file's own contribution crosses a
    // limit, every later-indexed file is irrelevant (the merge fires at or
    // before the crossing file), so workers skip them instead of scanning
    // the rest of the tree. Files at or before the crossing index keep
    // complete facts, so the merge decision is bit-identical either way.
    let cancel_after = AtomicUsize::new(usize::MAX);
    let facts: Vec<FileScanFacts> = if workers > 1 {
        // Order-preserving probe: the sequential reference reads files in
        // index order and returns at the first violation, so a limit crossed
        // by the FIRST file decides the whole scan before any other file is
        // read. Scanning index 0 single-threaded first reproduces that
        // ordering exactly: when it crosses, every remaining index sits past
        // the decider and the parallel wave is skipped entirely (no threads
        // spawn, no later file is even read). When it does not cross, the
        // probe costs one file scan the wave would have done anyway — the
        // loss is bounded by a single file's scan time while the wave still
        // parallelizes the remaining n−1 files, which amortizes to
        // negligible on large selections.
        let first = scan_file_with_cancel(&cancel_after, &config.repo_root, files, &compiled, 0);
        if cancel_after.load(Ordering::Acquire) == 0 {
            let mut decided = Vec::with_capacity(files.len());
            decided.push(first);
            decided.extend((1..files.len()).map(|_| FileScanFacts::default()));
            decided
        } else {
            let indices: Vec<usize> = (1..files.len()).collect();
            // Size-aware wave cap: stat the wave files once and bound the
            // concurrent content retention. Scheduling-only, like the
            // phase-2 cap: the ordered merge replays identical facts at any
            // worker count (SG-PERF-001).
            let wave_workers = phase_one_wave_workers(&config.repo_root, &files[1..], workers);
            let mut collected = Vec::with_capacity(files.len());
            collected.push(first);
            collected.extend(crate::checkers::shared::map_limit(
                &indices,
                wave_dispatch_limit(wave_workers),
                |&index| {
                    scan_file_with_cancel(&cancel_after, &config.repo_root, files, &compiled, index)
                },
            ));
            collected
        }
    } else {
        (0..files.len())
            .map(|index| {
                scan_file_with_cancel(&cancel_after, &config.repo_root, files, &compiled, index)
            })
            .collect()
    };

    // Ordered replay: a match error is compared against the cumulative limits
    // at its position (the hits recorded before it); a limit violation fires
    // at the first file in order whose contribution crosses them; read errors
    // accumulate in order and are masked by any later fatal, exactly like the
    // sequential loop. Only files that survive without a fatal and carry hits
    // proceed to detail collection.
    let mut cum_hits = 0usize;
    let mut cum_bytes = 0usize;
    let mut contributing: Vec<ContributingFile> = Vec::new();
    for (index, facts) in facts.into_iter().enumerate() {
        if let Some(error) = facts.match_error {
            if cum_hits.saturating_add(facts.hits_before_match_error)
                > crate::protocol::MAX_DIAGNOSTICS
                || cum_bytes.saturating_add(facts.bytes_before_match_error) > 16 * 1024 * 1024
            {
                return Err(vec![
                    "regex diagnostics exceed the 10000 finding / 16 MiB excerpt limit".into(),
                ]);
            }
            return Err(vec![error]);
        }
        if let Some(error) = facts.read_error {
            errors.push(error);
            continue;
        }
        cum_hits = cum_hits.saturating_add(facts.hit_count);
        cum_bytes = cum_bytes.saturating_add(facts.excerpt_bytes);
        if cum_hits > crate::protocol::MAX_DIAGNOSTICS || cum_bytes > 16 * 1024 * 1024 {
            return Err(vec![
                "regex diagnostics exceed the 10000 finding / 16 MiB excerpt limit".into(),
            ]);
        }
        if facts.hit_count > 0 {
            // Carry the phase-1 content fingerprint so phase 2 can prove the
            // file did not change between phases (fail-closed TOCTOU guard),
            // plus the size accounting the phase-2 memory guard uses.
            contributing.push(ContributingFile {
                index,
                fingerprint: facts.content_fingerprint,
                excerpt_bytes: facts.excerpt_bytes,
                content_bytes: facts.content_bytes,
            });
        }
    }

    // pass 2 (detail collection): only files proven non-fatal and hit-carrying
    // are rescanned; their combined finding text is bounded by the limits that
    // did not fire (≤ 10 000 findings, ≤ 16 MiB excerpt), so this phase cannot
    // grow unbounded. The rescan reproduces the same matches (pure functions
    // of file content); a file that changed between phases fails the scan
    // closed instead of silently reporting a wrong result. Worker concurrency
    // is additionally capped by `phase_two_memory_cap` so the per-worker
    // transient (contents + regenerated hit text) cannot multiply peak RSS by
    // machine width on selections that approach the limits; typical trees
    // have tiny per-file retentions and keep the full worker count. The cap
    // is scheduling-only — `map_limit` preserves input order for any worker
    // count, so the output is identical at every value.
    let mut hits: HashMap<&str, HashMap<&str, Vec<LineHit>>> = HashMap::new();
    if !contributing.is_empty() {
        let detail_workers = if contributing.len() >= 32 {
            workers
                .min(contributing.len())
                .min(phase_two_memory_cap(&contributing))
        } else {
            1
        };
        let details: Vec<(usize, FileScanDetails)> = if detail_workers > 1 {
            crate::checkers::shared::map_limit(&contributing, detail_workers, |entry| {
                (
                    entry.index,
                    scan_file_details(
                        &config.repo_root,
                        &files[entry.index],
                        files.len(),
                        &compiled,
                        entry.fingerprint.as_deref(),
                    ),
                )
            })
        } else {
            contributing
                .iter()
                .map(|entry| {
                    (
                        entry.index,
                        scan_file_details(
                            &config.repo_root,
                            &files[entry.index],
                            files.len(),
                            &compiled,
                            entry.fingerprint.as_deref(),
                        ),
                    )
                })
                .collect()
        };
        for (index, detail) in details {
            if let Some(anomaly) = detail.anomaly {
                return Err(vec![anomaly]);
            }
            for (rule_index, per_file) in detail.hits {
                hits.entry(compiled[rule_index].pattern.id.as_str())
                    .or_default()
                    .insert(files[index].as_str(), per_file);
            }
        }
    }

    // pass 2: min_files threshold + expand to violations. The finding text
    // is MOVED out of the detail map into each Violation, never cloned:
    // rule ids are unique after config dedupe (IndexMap last-wins in
    // config.rs; unapproved redefinitions are a hard error), so removing an
    // entry is exactly equivalent to reading it once. Near the finding /
    // excerpt limits this keeps ONE bounded copy of the recorded text
    // resident instead of map copy + violation copy — measured −20 MiB
    // peak RSS on a 32-file tree just under both limits.
    let mut violations = Vec::new();
    for cp in &compiled {
        let p = cp.pattern;
        let min_files = p.min_files.unwrap_or(1);
        let Some(mut by_file) = hits.remove(p.id.as_str()) else {
            continue;
        };
        if by_file.len() < min_files as usize {
            continue;
        }

        let mut files_sorted: Vec<&str> = by_file.keys().copied().collect();
        files_sorted.sort();

        for file in files_sorted {
            let Some(hits_for_file) = by_file.remove(file) else {
                continue;
            };
            for hit in hits_for_file {
                let text = violation_text(&hit.text);
                violations.push(Violation {
                    id: p.id.clone(),
                    severity: p.severity.clone(),
                    category: p.category.clone().unwrap_or_default(),
                    file: file.to_string(),
                    line: hit.line,
                    full_line: hit.text,
                    text,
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

    /// Maintainer review issue 1 (TOCTOU false clean): phase 1 proved a file
    /// dirty and recorded its content fingerprint; a concurrent writer
    /// replacing the file between phases must fail the scan closed instead of
    /// reporting phase 1's now-stale result.
    #[test]
    fn phase_two_fails_closed_when_content_changed_between_phases() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let path = root.join("src/race.ts");
        fs::write(&path, "const x = foo as any;\n").unwrap();

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let compiled: Vec<CompiledPattern<'_>> = config
            .patterns
            .iter()
            .map(|p| CompiledPattern {
                pattern: p,
                re: compile_matcher(&p.pattern, p.flags.as_deref().unwrap_or("")).unwrap(),
                include: CompiledGlobs::new(p.include_globs.as_deref().unwrap_or(&[])).unwrap(),
                exclude: CompiledGlobs::new(p.exclude_globs.as_deref().unwrap_or(&[])).unwrap(),
            })
            .collect();
        let root_str = root.to_string_lossy().into_owned();
        let rel = "src/race.ts";

        let facts = scan_file_walk(&root_str, rel, 1, &compiled, None, None);
        assert!(facts.hit_count > 0, "fixture content must match a rule");
        let fingerprint = facts
            .content_fingerprint
            .clone()
            .expect("hit-carrying file records a fingerprint");

        // Unchanged content: phase 2 stays silent and reproduces the hits.
        let detail = scan_file_details(&root_str, rel, 1, &compiled, Some(&fingerprint));
        assert!(detail.anomaly.is_none());
        assert!(!detail.hits.is_empty());

        // Replaced with different dirty content: the fingerprint proves the
        // swap, so the scan must fail closed.
        fs::write(&path, "const y = bar as any;\n").unwrap();
        let detail = scan_file_details(&root_str, rel, 1, &compiled, Some(&fingerprint));
        assert!(detail.anomaly.is_some(), "changed content must fail closed");

        // Replaced with clean content: phase 1 proved the file dirty, so
        // vanished hits are equally fatal.
        fs::write(&path, "const y = 1;\n").unwrap();
        let detail = scan_file_details(&root_str, rel, 1, &compiled, Some(&fingerprint));
        assert!(detail.anomaly.is_some(), "vanished hits must fail closed");
    }

    /// Maintainer review issue 2 companion: dropping the eager line-vector
    /// collection must not shift or drop hit line numbers deep in a large
    /// file (the lazy split iterates identically; only the Vec is gone).
    #[test]
    fn lazy_line_iteration_keeps_hit_line_numbers() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let mut contents = String::new();
        for i in 0..50_000 {
            contents.push_str(&format!("const clean_{i} = {i};\n"));
        }
        contents.push_str("const x = foo as any;\n");
        fs::write(root.join("src/many.ts"), &contents).unwrap();

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let findings = scan_regex(&config, &["src/many.ts".to_string()], false);
        let hit = findings
            .iter()
            .find(|v| v.full_line == "const x = foo as any;")
            .expect("deep hit must be found");
        assert_eq!(hit.line, 50_001);
    }

    /// Maintainer review issue 3: the index-granular early cancel must not
    /// change the outcome — the first file alone crosses the finding limit,
    /// later files are skipped, and the fixed limit error still fires.
    #[test]
    fn early_cancel_reports_the_limit_error_unchanged() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let mut hot = String::new();
        for _ in 0..(crate::protocol::MAX_DIAGNOSTICS + 1) {
            hot.push_str("const x = foo as any;\n");
        }
        fs::write(root.join("src/a.ts"), &hot).unwrap();
        let mut files = vec!["src/a.ts".to_string()];
        for i in 0..40 {
            let name = format!("src/clean_{i}.ts");
            fs::write(root.join(&name), "const clean = 1;\n").unwrap();
            files.push(name);
        }

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let errors = scan_regex_checked(&config, &files, false).unwrap_err();
        assert_eq!(
            errors,
            vec!["regex diagnostics exceed the 10000 finding / 16 MiB excerpt limit".to_string()]
        );
    }

    /// Maintainer review issue 3 companion: the deciding file does not have
    /// to be the first one. A limit crossed at a later index still decides
    /// the scan (the ordered merge fires there), and files after the decider
    /// — including ones carrying hits that would extend the report if the
    /// merge consulted them — cannot change the outcome. Pins the
    /// cancel/abort invariant: skipped or truncated facts are unobservable.
    #[test]
    fn mid_tree_violation_reports_limit_error_regardless_of_later_files() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.ts"), "const x = foo as any;\n").unwrap();
        let mut hot = String::new();
        for _ in 0..(crate::protocol::MAX_DIAGNOSTICS + 1) {
            hot.push_str("const x = foo as any;\n");
        }
        fs::write(root.join("src/b.ts"), &hot).unwrap();
        let mut files = vec!["src/a.ts".to_string(), "src/b.ts".to_string()];
        for i in 0..31 {
            let name = format!("src/clean_{i}.ts");
            let mut dirty = String::new();
            for _ in 0..64 {
                dirty.push_str("const x = foo as any;\n");
            }
            fs::write(root.join(&name), &dirty).unwrap();
            files.push(name);
        }

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let errors = scan_regex_checked(&config, &files, false).unwrap_err();
        assert_eq!(
            errors,
            vec!["regex diagnostics exceed the 10000 finding / 16 MiB excerpt limit".to_string()]
        );
    }

    /// Boundary companion to the limit-crossing tests above: every limit
    /// check compares with a strict `>` (the per-file `crossed_local_limits`
    /// and the ordered merge's cumulative counters), so a selection with
    /// exactly MAX_DIAGNOSTICS findings is legal and must scan clean — the
    /// sibling tests only pin the crossing side (MAX_DIAGNOSTICS + 1 hits
    /// in one file). A `>=` flip would turn legitimate limit-adjacent trees
    /// into hard errors. One hit line matches exactly one baseline rule
    /// (as-any-cast), so lines and findings are 1:1.
    #[test]
    fn exactly_max_diagnostics_single_file_stays_under_the_limit() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let mut contents = String::new();
        for _ in 0..crate::protocol::MAX_DIAGNOSTICS {
            contents.push_str("const x = foo as any;\n");
        }
        fs::write(root.join("src/a.ts"), &contents).unwrap();

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let files = vec!["src/a.ts".to_string()];
        let findings = scan_regex(&config, &files, false);
        assert_eq!(
            findings.len(),
            crate::protocol::MAX_DIAGNOSTICS,
            "a tree at exactly the finding limit must not trigger the limit error"
        );
    }

    /// Boundary companion to the line-limit error pin (performance_tests.rs
    /// `file_prefilter_cannot_skip_input_validation`, MAX_LINE_BYTES + 1):
    /// the worker check is a strict `>`, so a line of EXACTLY MAX_LINE_BYTES
    /// must scan clean — a `>=` flip would hard-error legitimate 1 MiB lines.
    /// The leading as-any hit proves the scan completed past the boundary
    /// line instead of erroring before any rule ran.
    #[test]
    fn exact_max_line_bytes_stays_under_the_limit() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let mut contents = String::with_capacity(MAX_LINE_BYTES + 64);
        contents.push_str("const x = foo as any;\n");
        contents.push_str(&"x".repeat(MAX_LINE_BYTES));
        contents.push('\n');
        fs::write(root.join("src/a.ts"), &contents).unwrap();

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let files = vec!["src/a.ts".to_string()];
        let findings = scan_regex(&config, &files, false);
        assert_eq!(
            findings.len(),
            1,
            "a line of exactly MAX_LINE_BYTES must not trigger the line-limit error"
        );
        assert_eq!(findings[0].line, 1);
    }

    /// Boundary companion on the other strict limit: the read site errors
    /// only ABOVE MAX_SOURCE_BYTES (strict `>` at the take-bound check), so
    /// a file of EXACTLY 16 MiB must scan clean — a `>=` flip would
    /// hard-error legitimate limit-sized files. The 22-byte as-any lead
    /// keeps the total exact (even 2-byte filler) and proves completion.
    #[test]
    fn exact_max_source_bytes_stays_under_the_limit() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        let lead = "const x = foo as any;\n";
        let target = MAX_SOURCE_BYTES as usize;
        assert_eq!(lead.len() % 2, 0, "filler math needs an even lead");
        let mut contents = String::with_capacity(target + 1);
        contents.push_str(lead);
        for _ in 0..((target - lead.len()) / 2) {
            contents.push_str("x\n");
        }
        assert_eq!(contents.len(), target);
        fs::write(root.join("src/a.ts"), &contents).unwrap();

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let files = vec!["src/a.ts".to_string()];
        let findings = scan_regex(&config, &files, false);
        assert_eq!(
            findings.len(),
            1,
            "a file of exactly MAX_SOURCE_BYTES must not trigger the source-limit error"
        );
        assert_eq!(findings[0].line, 1);
    }

    /// The repo-mode min_files threshold (pass-2 `by_file.len() < min_files`)
    /// had no boundary coverage — only the file-mode skip was pinned. Pins
    /// BOTH sides of the strict `<`: min_files=2 must fire when EXACTLY 2
    /// distinct files contribute hits (len == min_files) and stay silent
    /// when 2 hits land in 1 file (len == min_files - 1; the check counts
    /// distinct files, not hits). A `<=` flip would silence rules sitting
    /// exactly at their threshold.
    #[test]
    fn min_files_repo_mode_boundary_is_strict() {
        let make_config = |root: &std::path::Path| {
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
            config
        };

        // Exactly at the threshold: 2 distinct files × 1 hit must fire.
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/a.ts"), "eval(x);\n").unwrap();
        fs::write(root.join("src/b.ts"), "eval(y);\n").unwrap();
        let config = make_config(root);
        let files = vec!["src/a.ts".to_string(), "src/b.ts".to_string()];
        let violations = scan_regex(&config, &files, false);
        assert_eq!(
            violations.len(),
            2,
            "min_files=2 with exactly 2 contributing files must fire"
        );

        // One below: 2 hits in a single file must stay silent.
        let dir2 = TempDir::new().unwrap();
        let root2 = dir2.path();
        fs::create_dir_all(root2.join("src")).unwrap();
        fs::write(root2.join("src/a.ts"), "eval(x);\neval(y);\n").unwrap();
        let config2 = make_config(root2);
        let files2 = vec!["src/a.ts".to_string()];
        let violations2 = scan_regex(&config2, &files2, false);
        assert!(
            violations2.is_empty(),
            "min_files=2 with hits in only 1 distinct file must not fire"
        );
    }

    /// REVIEW-LOG E4 robustness: stress the true mid-scan truncation race.
    /// The existing cancel tests exercise the deterministic claim-time path
    /// (the decider publishes before later files start, so they skip
    /// dead-on-arrival), and files under 1024 lines never reach the mid-scan
    /// poll at all. Here the decider (index 1) is small and crosses the
    /// local limit at its 10001st hit, while 30 large files (60k lines at
    /// 20% hit density — they cross locally only at line 50000, after the
    /// decider's publish under every per-line cost regime: even with free
    /// literal rejection, completing costs 12k match-equivalent evaluations
    /// versus the decider's 10k) are still in flight when it publishes.
    /// Every run must return the byte-identical limit error whatever the
    /// interleaving, and on machines with ≥2 workers the test-only counter
    /// must show the mid-scan abort path actually executed (no vacuous
    /// pass). A single worker takes the sequential path, where later files
    /// always hit the claim-time check instead — hence the parallelism
    /// gate on the coverage assertion.
    #[test]
    fn mid_scan_cancel_race_stress_preserves_outcome() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("src")).unwrap();
        // Index 0 stays clean: the sequential probe must not decide.
        fs::write(root.join("src/a.ts"), "const clean = 1;\n").unwrap();
        // Index 1 is the decider: crosses the local limit at hit 10001.
        let mut hot = String::new();
        for _ in 0..(crate::protocol::MAX_DIAGNOSTICS + 1) {
            hot.push_str("const x = foo as any;\n");
        }
        fs::write(root.join("src/b.ts"), &hot).unwrap();
        // Indices 2..31: large files in flight past the decider's publish,
        // each offering ~48 mid-scan polls after line 1024.
        let mut sparse = String::new();
        for line in 0..60_000 {
            if line % 5 == 0 {
                sparse.push_str("const x = foo as any;\n");
            } else {
                sparse.push_str("const clean = 1;\n");
            }
        }
        let mut files = vec!["src/a.ts".to_string(), "src/b.ts".to_string()];
        for i in 2..32 {
            let name = format!("src/big_{i}.ts");
            fs::write(root.join(&name), &sparse).unwrap();
            files.push(name);
        }

        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let aborts_before = MID_SCAN_ABORT_COUNT.load(Ordering::Relaxed);
        for run in 0..30 {
            let errors = scan_regex_checked(&config, &files, false).unwrap_err();
            assert_eq!(
                errors,
                vec![
                    "regex diagnostics exceed the 10000 finding / 16 MiB excerpt limit".to_string()
                ],
                "run {run}: parallel cancel must not change the outcome"
            );
        }
        let parallelism = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1);
        if parallelism >= 2 {
            // 30 runs × up to ~15 large files in flight per run: for the
            // counter to stay flat would require systematic starvation,
            // not bad luck.
            assert!(
                MID_SCAN_ABORT_COUNT.load(Ordering::Relaxed) > aborts_before,
                "mid-scan cancel abort never executed (parallelism={parallelism})"
            );
        }
    }

    #[test]
    fn phase_two_memory_cap_bounds_worker_transient() {
        let file = |content_bytes: usize, excerpt_bytes: usize| ContributingFile {
            index: 0,
            fingerprint: None,
            excerpt_bytes,
            content_bytes,
        };
        // Typical tree: ~5 KiB retained per file — the cap sits far above any
        // machine width, so the min() with the worker count never binds.
        let typical: Vec<ContributingFile> = (0..32)
            .map(|i| ContributingFile {
                index: i,
                fingerprint: None,
                excerpt_bytes: 1024,
                content_bytes: 4096,
            })
            .collect();
        assert_eq!(
            phase_two_memory_cap(&typical),
            PHASE_TWO_MEMORY_BUDGET / 5120
        );
        // Near-limit selection (~0.92 MiB retained per file): the cap binds
        // well below machine width, keeping the concurrent worker transient
        // at or under the budget.
        let near_limit: Vec<ContributingFile> = (0..32)
            .map(|i| ContributingFile {
                index: i,
                fingerprint: None,
                excerpt_bytes: 470_000,
                content_bytes: 490_000,
            })
            .collect();
        assert_eq!(
            phase_two_memory_cap(&near_limit),
            PHASE_TWO_MEMORY_BUDGET / 960_000
        );
        // A file larger than the budget alone forces sequential phase 2.
        let huge = vec![file(15 * 1024 * 1024, 1024)];
        assert_eq!(phase_two_memory_cap(&huge), 1);
        // Degenerate inputs never divide by zero and never return 0 workers.
        assert!(phase_two_memory_cap(&[]) >= 1);
        assert!(phase_two_memory_cap(&[file(0, 0)]) >= 1);
    }

    #[test]
    fn phase_one_memory_cap_bounds_wave_retention() {
        // Never binds: no wave files, or every file empty (zero retention).
        assert_eq!(phase_one_memory_cap(&[]), usize::MAX);
        assert_eq!(phase_one_memory_cap(&[0, 0]), usize::MAX);
        // Typical tree (~2.7 KiB worst file): the ceiling sits far above any
        // machine width, so the min() with the worker count never binds.
        assert!(phase_one_memory_cap(&[2_752; 64]) > 16);
        // Near-limit32 shape (~465 KiB bounded reads per file): the budget
        // binds the wave to PHASE_ONE_MEMORY_BUDGET / 465_504 = 9 workers,
        // below the 16-wide machine ceiling that would hold ~7.2 MiB of
        // concurrent contents.
        let per_file = 465_504;
        assert_eq!(
            phase_one_memory_cap(&[per_file; 32]),
            PHASE_ONE_MEMORY_BUDGET / per_file
        );
        assert!(PHASE_ONE_MEMORY_BUDGET / per_file < 16);
        // A file larger than the budget alone forces a sequential wave.
        assert_eq!(phase_one_memory_cap(&[8 * 1024 * 1024]), 1);
        // Fail-closed: a stat failure (usize::MAX) floors to one worker.
        assert_eq!(phase_one_memory_cap(&[usize::MAX]), 1);
    }

    #[test]
    fn phase_one_wave_workers_fail_closed_on_missing_files() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().to_str().expect("utf-8 tempdir path");
        fs::write(dir.path().join("a.ts"), b"const x = 1;\n").unwrap();
        fs::write(dir.path().join("b.ts"), b"const y = 2;\n").unwrap();
        // Small existing files: the cap never binds, machine width kept.
        assert_eq!(phase_one_wave_workers(root, &["a.ts", "b.ts"], 16), 16);
        // A vanished file fails its stat: fail-closed to one worker.
        assert_eq!(phase_one_wave_workers(root, &["a.ts", "gone.ts"], 16), 1);
        // Machine width 1 short-circuits before any stat.
        assert_eq!(phase_one_wave_workers(root, &["gone.ts"], 1), 1);
    }

    #[test]
    fn phase_one_wave_workers_binds_on_large_existing_files() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path().to_str().expect("utf-8 tempdir path");
        // The binding case for the stat path. The pure-function pin cannot
        // observe a broken stat -> clamp -> min wiring, and the cap is
        // scheduling-only (SG-PERF-001: identical output at any worker
        // count), so no output-semantics test can catch a regression that
        // silently restores machine-width wave retention. Real 1 MiB files
        // pin the end-to-end path: the 4 MiB budget over the 1 MiB worst
        // file binds the wave to 4 workers, below the width-16 ceiling.
        let per_file = 1024 * 1024;
        let content = vec![b'x'; per_file];
        let names: Vec<String> = (0..4).map(|i| format!("big_{i}.ts")).collect();
        for name in &names {
            fs::write(dir.path().join(name), &content).unwrap();
        }
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(
            phase_one_wave_workers(root, &refs, 16),
            PHASE_ONE_MEMORY_BUDGET / per_file
        );
        // Zero-size siblings are inert: the worst (not the mean) size drives
        // the cap, so an empty file never lifts the ceiling.
        fs::write(dir.path().join("empty.ts"), b"").unwrap();
        let with_empty: Vec<&str> = std::iter::once("empty.ts")
            .chain(refs.iter().copied())
            .collect();
        assert_eq!(
            phase_one_wave_workers(root, &with_empty, 16),
            PHASE_ONE_MEMORY_BUDGET / per_file
        );
    }

    /// End-to-end counterpart to the pure/stat pins above: nothing else
    /// observes what `scan_regex_checked` actually hands the ordered pool.
    /// The wave slice's 4 MiB worst file caps dispatch at
    /// `PHASE_ONE_MEMORY_BUDGET / 4 MiB` = 1 worker — below the machine
    /// width of every host that dispatches a wave at all (width ≥ 2), so
    /// the recorded dispatch pins the cap AND its consumption: a `workers`
    /// substitution records the width (≥ 2 ≠ 1), a dropped wrapper leaves
    /// the sentinel, and both fail the equality assert on every
    /// dispatching host. The expected value is recomputed through the same
    /// pinned function, so single-processor hosts (serial branch, sentinel
    /// expected) stay green — and that MAX==MAX pass is not vacuous: it
    /// pins that the serial branch records no dispatch.
    #[test]
    fn phase_one_dispatch_consumes_the_capped_wave_width() {
        let dir = TempDir::new().expect("tempdir");
        let root = dir.path();
        fs::create_dir_all(root.join("src")).expect("src dir");
        // Index 0 is the serial probe; the big file sits at index 1 so the
        // wave's worst size (not the probe's) drives the cap. "x\n" lines
        // stay under the 1 MiB per-line bound and match nothing, so no
        // local limit is crossed and the wave always dispatches.
        let per_file = 4 * 1024 * 1024;
        let big: Vec<u8> = b"x\n".iter().copied().cycle().take(per_file).collect();
        fs::write(root.join("src/big.ts"), &big).expect("write big");
        let mut names: Vec<String> = (0..31).map(|i| format!("src/f_{i}.ts")).collect();
        names.insert(1, "src/big.ts".to_string());
        for name in &names {
            if name != "src/big.ts" {
                fs::write(root.join(name), b"x\n").expect("write small");
            }
        }
        let config = resolve_config_str_with_root(root, &fs::read_to_string(cfg_path()).unwrap());
        let width = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(names.len());
        let expected = if width > 1 {
            phase_one_wave_workers(&config.repo_root, &names[1..], width)
        } else {
            usize::MAX
        };
        // The scan outcome is not the subject of the pin (every file exists
        // and stays under every limit, but findings depend on the fixture
        // config); the dispatch record is.
        let _ = scan_regex_checked(&config, &names, false);
        let recorded = PHASE_ONE_DISPATCHED_WORKERS.with(|cell| cell.load(Ordering::Relaxed));
        assert_eq!(recorded, expected);
    }
}

#[cfg(test)]
mod performance_tests;
