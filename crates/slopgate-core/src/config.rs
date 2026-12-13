//! Native TOML config resolver — mirrors `src/config.mjs` `resolveConfig`.

use crate::rules::packs::{self, Pattern, UxPack};
use indexmap::IndexMap;
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateAllow {
    pub file: HashSet<String>,
    pub staged: HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedConfig {
    pub repo_root: String,
    pub config_dir: String,
    pub roots: Vec<String>,
    pub roots_rel: Vec<String>,
    pub exts: HashSet<String>,
    pub skip_dirs: HashSet<String>,
    pub patterns: Vec<Pattern>,
    pub project_rule_ids: HashSet<String>,
    pub project_ast_dirs: Vec<String>,
    pub ast_rule_dirs: Vec<String>,
    pub checkers: BTreeMap<String, serde_json::Value>,
    pub external_adapters: BTreeMap<String, crate::protocol::ExternalAdapterConfig>,
    pub ast_enabled: bool,
    pub ast_binary: Option<String>,
    pub ast_disable: HashSet<String>,
    pub baseline_path: String,
    pub suppressions_path: String,
    pub fixtures_dirs: Vec<String>,
    pub checker_concurrency: u32,
    pub gate: GateAllow,
    pub ux_ast_severity: BTreeMap<String, String>,
    pub ux_ast_all: HashSet<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    roots: Vec<String>,
    exts: Option<Vec<String>>,
    skip_dirs: Option<Vec<String>>,
    #[serde(default)]
    baseline: Vec<String>,
    #[serde(default)]
    stack: Vec<String>,
    #[serde(default)]
    rules: Vec<String>,
    #[serde(default)]
    rule_overrides: Vec<String>,
    ast_rules: Option<String>,
    ast_enabled: Option<bool>,
    ast_binary: Option<String>,
    #[serde(default)]
    adapters: BTreeMap<String, crate::protocol::ExternalAdapterConfig>,
    #[serde(default)]
    ast_disable: Vec<String>,
    #[serde(default)]
    checkers: BTreeMap<String, toml::Value>,
    gate: Option<RawGate>,
    suppressions: Option<String>,
    fixtures: Option<String>,
    checker_concurrency: Option<u32>,
    #[serde(default)]
    ux: BTreeMap<String, toml::Value>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGate {
    file: Option<Vec<String>>,
    staged: Option<Vec<String>>,
}

fn repository_root(config_dir: &Path) -> Result<PathBuf, String> {
    let directory = config_dir
        .canonicalize()
        .map_err(|error| format!("config directory: {error}"))?;
    for parent in directory.ancestors() {
        match std::fs::symlink_metadata(parent.join(".git")) {
            Ok(_) => return Ok(parent.to_path_buf()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("repository discovery: {error}")),
        }
    }
    let assets = crate::assets::engine_root();
    if let Ok(assets) = assets.canonicalize() {
        if directory.starts_with(&assets) {
            return Ok(assets);
        }
    }
    // Standalone non-Git projects are valid for file/full scans. Only the
    // conventional policy directory implies its parent is the project root.
    if directory
        .file_name()
        .is_some_and(|name| name == ".slopgate" || name == ".slop-gate")
    {
        return Ok(directory.parent().unwrap_or(&directory).to_path_buf());
    }
    Ok(directory)
}

fn resolve_path(config_dir: &Path, rel: &str) -> PathBuf {
    let p = Path::new(rel);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        config_dir.join(p)
    };
    // lexically drop `.` components — an embedded `/./` breaks ast-grep glob matching
    joined.components().collect()
}

fn path_to_string(p: PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

fn toml_to_json(v: toml::Value) -> serde_json::Value {
    match v {
        toml::Value::String(s) => serde_json::Value::String(s),
        toml::Value::Integer(i) => serde_json::json!(i),
        toml::Value::Float(f) => serde_json::json!(f),
        toml::Value::Boolean(b) => serde_json::Value::Bool(b),
        toml::Value::Array(a) => {
            serde_json::Value::Array(a.into_iter().map(toml_to_json).collect())
        }
        toml::Value::Table(t) => {
            let mut map = serde_json::Map::new();
            for (k, v) in t {
                map.insert(k, toml_to_json(v));
            }
            serde_json::Value::Object(map)
        }
        toml::Value::Datetime(d) => serde_json::Value::String(d.to_string()),
    }
}

fn process_checkers(raw: BTreeMap<String, toml::Value>) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    for (name, v) in raw {
        match &v {
            toml::Value::Boolean(false) => {
                out.insert(name, serde_json::Value::Bool(false));
            }
            toml::Value::Boolean(true) => {
                out.insert(name, serde_json::json!({}));
            }
            _ => {
                out.insert(name, toml_to_json(v));
            }
        }
    }
    out
}

fn resolve_ux_severity(value: &toml::Value, pack: &UxPack) -> Option<String> {
    match value {
        toml::Value::Boolean(false) => None,
        toml::Value::Boolean(true) => Some(pack.default_severity.clone()),
        toml::Value::String(s) => {
            if s == "advisory" || s == "report" {
                Some("medium".to_string())
            } else {
                Some(s.clone())
            }
        }
        _ => None,
    }
}

fn ux_ast_all_ids() -> HashSet<String> {
    packs::ux_packs()
        .values()
        .flat_map(|p| p.ast_ids.iter().cloned())
        .collect()
}

/// Validate a pattern's required fields and regex compile-ability.
pub fn validate_pattern(p: &Pattern) -> Result<(), String> {
    validate_pattern_fields(p)?;
    validate_pattern_str(&p.pattern, p.flags.as_deref())
}

/// Required-field + severity checks (cheap, allocation-light). Regex
/// compile-ability is validated separately in `resolve_inner` so larger rule
/// sets can compile across machine parallelism without changing diagnostics.
fn validate_pattern_fields(p: &Pattern) -> Result<(), String> {
    for (k, v) in [
        ("id", p.id.as_str()),
        ("severity", p.severity.as_str()),
        ("pattern", p.pattern.as_str()),
        ("resolution", p.resolution.as_str()),
    ] {
        if v.is_empty() {
            return Err(format!(
                "slopgate: rule missing \"{k}\" (id={})",
                if p.id.is_empty() { "?" } else { &p.id }
            ));
        }
    }
    if !matches!(
        p.severity.as_str(),
        "critical" | "high" | "medium" | "low" | "info"
    ) {
        return Err(format!("slopgate: invalid severity for rule {}", p.id));
    }
    Ok(())
}

/// Adaptive rule compilation: sample this many patterns sequentially, then
/// extrapolate. Measured (WSL2, 16 vCPU): thread spawn costs ~0.1 ms each,
/// trivial patterns compile in ~15 µs and fancy lookaheads in ~200 µs, so a
/// static pattern-count threshold cannot tell "parallelize" from "don't" —
/// 4 trivial patterns cost 0.50 ms parallel vs 0.05 ms sequential, while a
/// 7-pattern fancy pack is 1.23 ms parallel vs 1.49 ms sequential. Sampling
/// decides from the real per-pattern cost instead.
const SAMPLED_COMPILE_COUNT: usize = 2;

/// Parallelize the remaining compiles once their estimated sequential cost
/// (sampled average × remaining count) exceeds this — comfortably above the
/// ~0.45 ms measured spawn+sync overhead, so the decision is noise-robust.
const PARALLEL_SWITCH_AFTER_MS: f64 = 0.5;

/// Spawn cap for rule compilation: beyond ~8 concurrent builds, malloc
/// contention and spawn cost outweigh additional parallelism (measured).
const PARALLEL_RULE_COMPILE_MAX_WORKERS: usize = 8;

/// Validate a raw regex pattern + optional flags by compiling it through the SAME
/// engine selection the scanner uses (`regex_engine::compile_matcher` — linear
/// engine when compatible, bounded fancy-regex fallback otherwise). Validation
/// therefore accepts exactly what scanning can execute, and both share one
/// memoized compiled artifact per (pattern, flags). The former fancy-only check
/// existed because strict-`regex`-crate validation wrongly rejected look-ahead
/// patterns that both the matcher and JS `RegExp` accept (e.g. baseline
/// `raw-rgb-color`'s `(?![^)]*var\()`); linear-first keeps that acceptance
/// while removing a duplicate expensive build per pattern per invocation.
pub fn validate_pattern_str(pattern: &str, flags: Option<&str>) -> Result<(), String> {
    crate::regex_engine::compile_matcher(pattern, flags.unwrap_or(""))
        .map(|_| ())
        .map_err(|e| format!("slopgate: bad regex: {e}"))
}

fn resolve_inner(
    raw: RawConfig,
    config_dir: PathBuf,
    repo_root: PathBuf,
) -> Result<ResolvedConfig, String> {
    let baseline_packs = packs::baseline_packs();
    let stack_packs = packs::stack_packs();
    let ux_packs = packs::ux_packs();

    let mut patterns: Vec<Pattern> = Vec::new();
    // Aligned with `patterns`: source attribution for deferred regex validation.
    let mut rule_sources: Vec<String> = Vec::new();

    for name in &raw.baseline {
        let Some(pack) = baseline_packs.get(name) else {
            let known: Vec<&String> = baseline_packs.keys().collect();
            return Err(format!(
                "slopgate: unknown baseline pack \"{name}\" (known: {})",
                known
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        for p in pack {
            validate_pattern_fields(p).map_err(|e| format!("{e} (from baseline:{name})"))?;
            rule_sources.push(format!("baseline:{name}"));
            patterns.push(p.clone());
        }
    }

    for name in &raw.stack {
        let Some(pack) = stack_packs.get(name) else {
            let known: Vec<&String> = stack_packs.keys().collect();
            return Err(format!(
                "slopgate: unknown stack pack \"{name}\" (known: {})",
                known
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        for p in pack {
            validate_pattern_fields(p).map_err(|e| format!("{e} (from stack:{name})"))?;
            rule_sources.push(format!("stack:{name}"));
            patterns.push(p.clone());
        }
    }

    let mut project_rule_ids = HashSet::new();
    for rel_path in &raw.rules {
        let abs = resolve_path(&config_dir, rel_path);
        let pack = packs::load_project_pack(&abs)?;
        for (pack_name, patterns_in) in &pack {
            for p in patterns_in {
                validate_pattern_fields(p)
                    .map_err(|e| format!("{e} (from project:{pack_name} in {})", abs.display()))?;
                rule_sources.push(format!("project:{pack_name} in {}", abs.display()));
                project_rule_ids.insert(p.id.clone());
                patterns.push(p.clone());
            }
        }
    }

    let mut ux_ast_severity: BTreeMap<String, String> = BTreeMap::new();
    let mut ux_enabled_ast = false;

    for (key, value) in &raw.ux {
        let Some(pack) = ux_packs.get(key) else {
            let known: Vec<&String> = ux_packs.keys().collect();
            return Err(format!(
                "slopgate: unknown ux sub-module \"{key}\" (known: {})",
                known
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        };
        if !matches!(value, toml::Value::Boolean(_) | toml::Value::String(_)) {
            return Err(format!(
                "slopgate: ux module {key} must be a boolean or severity string"
            ));
        }
        let Some(sev) = resolve_ux_severity(value, pack) else {
            continue;
        };
        if !matches!(
            sev.as_str(),
            "critical" | "high" | "medium" | "low" | "info"
        ) {
            return Err(format!(
                "slopgate: invalid severity {sev:?} for ux module {key}"
            ));
        }
        for p in &pack.regex {
            let mut overridden = p.clone();
            overridden.severity = sev.clone();
            validate_pattern_fields(&overridden).map_err(|e| format!("{e} (from ux:{key})"))?;
            rule_sources.push(format!("ux:{key}"));
            patterns.push(overridden);
        }
        for id in &pack.ast_ids {
            ux_ast_severity.insert(id.clone(), sev.clone());
            ux_enabled_ast = true;
        }
    }

    // Regex compile-ability. Compilation is deterministic and memoized (see
    // regex_engine). Adaptive scheduling: sample a few patterns sequentially,
    // extrapolate the per-pattern cost, and parallelize the remainder only
    // when its estimated sequential cost clearly exceeds thread-spawn
    // overhead. Deterministic on every path: results merge in collection
    // order and the first failure in order is reported — identical
    // diagnostics to the previous inline sequential validation.
    let perf_diag = std::env::var_os("SLOPGATE_PERF_DIAG").is_some();
    let compile_started = std::time::Instant::now();
    let sample_count = patterns.len().min(SAMPLED_COMPILE_COUNT);
    let mut compile_results: Vec<Result<(), String>> = Vec::with_capacity(patterns.len());
    let mut sampled_ms = 0f64;
    for p in patterns.iter().take(sample_count) {
        let sampled = std::time::Instant::now();
        let result = validate_pattern_str(&p.pattern, p.flags.as_deref());
        sampled_ms += sampled.elapsed().as_secs_f64() * 1000.0;
        compile_results.push(result);
    }
    let remaining = patterns.len() - sample_count;
    let estimated_remaining_ms = if sample_count > 0 {
        sampled_ms / sample_count as f64 * remaining as f64
    } else {
        0.0
    };
    let workers = if remaining > 0 && estimated_remaining_ms > PARALLEL_SWITCH_AFTER_MS {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(remaining)
            .min(PARALLEL_RULE_COMPILE_MAX_WORKERS)
    } else {
        1
    };
    if workers > 1 {
        let rest: Vec<Result<(), String>> =
            crate::checkers::shared::map_limit(&patterns[sample_count..], workers, |p| {
                validate_pattern_str(&p.pattern, p.flags.as_deref())
            });
        compile_results.extend(rest);
    } else {
        for p in patterns.iter().skip(sample_count) {
            compile_results.push(validate_pattern_str(&p.pattern, p.flags.as_deref()));
        }
    }
    if perf_diag {
        eprintln!(
            "SLOPGATE_PERF rule_compile_ms={:.3} patterns={} workers={} est_remaining_seq_ms={:.2}",
            compile_started.elapsed().as_secs_f64() * 1000.0,
            patterns.len(),
            workers,
            estimated_remaining_ms
        );
    }
    for (index, result) in compile_results.into_iter().enumerate() {
        result.map_err(|e| format!("{e} (from {})", rule_sources[index]))?;
    }

    // Dedupe by id: last value wins, first-occurrence order (JS Map semantics).
    let approved_overrides: HashSet<&str> = raw.rule_overrides.iter().map(String::as_str).collect();
    let mut used_overrides = HashSet::new();
    let mut by_id: IndexMap<String, Pattern> = IndexMap::new();
    for pattern in patterns {
        if let Some(existing) = by_id.get(&pattern.id) {
            if existing != &pattern {
                if !approved_overrides.contains(pattern.id.as_str()) {
                    return Err(format!("slopgate: rule ID {} is redefined; explicitly declare it in reviewed ruleOverrides before overriding a policy", pattern.id));
                }
                used_overrides.insert(pattern.id.clone());
            }
        }
        by_id.insert(pattern.id.clone(), pattern);
    }
    for id in &raw.rule_overrides {
        if !used_overrides.contains(id) {
            return Err(format!("slopgate: unused ruleOverrides declaration: {id}"));
        }
    }
    let patterns: Vec<Pattern> = by_id.into_values().collect();

    for (id, adapter) in &raw.adapters {
        adapter.validate(id)?;
    }
    if raw.checker_concurrency.is_some_and(|n| n == 0 || n > 64) {
        return Err("slopgate: checkerConcurrency must be 1..64".into());
    }
    let engine = crate::assets::engine_root();
    let mut ast_rule_dirs = vec![engine.join("rules/baseline/ast")];
    let mut project_ast_dirs = Vec::new();
    if let Some(ast_rules) = &raw.ast_rules {
        let abs = resolve_path(&config_dir, ast_rules);
        if !abs.is_dir() {
            return Err(format!(
                "slopgate: configured AST rule directory does not exist: {}",
                abs.display()
            ));
        }
        project_ast_dirs.push(abs.to_string_lossy().into_owned());
        ast_rule_dirs.push(abs);
    }
    if ux_enabled_ast {
        ast_rule_dirs.push(engine.join("rules/ux/ast"));
    }

    let checkers = process_checkers(raw.checkers);

    let roots_rel = if raw.roots.is_empty() {
        vec!["src".to_string()]
    } else {
        raw.roots
    };
    let roots: Vec<String> = roots_rel
        .iter()
        .map(|r| path_to_string(repo_root.join(r)))
        .collect();

    let exts: HashSet<String> = raw.exts.unwrap_or_default().into_iter().collect();

    let skip_dirs: HashSet<String> = raw
        .skip_dirs
        .unwrap_or_else(|| {
            vec![
                ".git".into(),
                "node_modules".into(),
                "dist".into(),
                "target".into(),
                ".worktrees".into(),
            ]
        })
        .into_iter()
        .collect();

    let gate_file: HashSet<String> = raw
        .gate
        .as_ref()
        .and_then(|gate| gate.file.as_ref())
        .map(|values| values.iter().cloned().collect())
        .unwrap_or_else(|| ["critical", "high"].iter().map(|s| s.to_string()).collect());

    let gate_staged: HashSet<String> = raw
        .gate
        .as_ref()
        .and_then(|gate| gate.staged.as_ref())
        .map(|values| values.iter().cloned().collect())
        .unwrap_or_else(|| ["critical", "high"].iter().map(|s| s.to_string()).collect());

    for value in gate_file.iter().chain(gate_staged.iter()) {
        if !matches!(
            value.as_str(),
            "critical" | "high" | "medium" | "low" | "info"
        ) {
            return Err(format!("slopgate: invalid gate severity {value}"));
        }
    }
    let suppressions_path = raw
        .suppressions
        .as_ref()
        .map(|s| path_to_string(resolve_path(&config_dir, s)))
        .unwrap_or_else(|| path_to_string(config_dir.join("suppressions.json")));

    // An explicit fixture directory is the project's self-test contract. Do not
    // inject engine fixtures: doing so makes a project self-test pass or fail
    // based on files outside its checkout. Retain engine fixtures only for
    // legacy configs that have no `fixtures` setting.
    let fixtures_dirs = match &raw.fixtures {
        Some(fixtures) => vec![path_to_string(resolve_path(&config_dir, fixtures))],
        None => vec![path_to_string(engine.join("rules/baseline/fixtures"))],
    };

    let baseline_path = path_to_string(config_dir.join("baseline.json"));
    let ast_binary = raw.ast_binary.map(|binary| {
        if Path::new(&binary).is_absolute() {
            binary
        } else {
            path_to_string(resolve_path(&config_dir, &binary))
        }
    });
    Ok(ResolvedConfig {
        repo_root: path_to_string(repo_root),
        config_dir: path_to_string(config_dir),
        roots,
        roots_rel,
        exts,
        skip_dirs,
        patterns,
        project_rule_ids,
        project_ast_dirs,
        ast_rule_dirs: ast_rule_dirs.into_iter().map(path_to_string).collect(),
        checkers,
        external_adapters: raw.adapters,
        ast_enabled: raw.ast_enabled.unwrap_or(true),
        ast_binary,
        ast_disable: raw.ast_disable.into_iter().collect(),
        baseline_path,
        suppressions_path,
        fixtures_dirs,
        checker_concurrency: raw.checker_concurrency.unwrap_or(3),
        gate: GateAllow {
            file: gate_file,
            staged: gate_staged,
        },
        ux_ast_severity,
        ux_ast_all: ux_ast_all_ids(),
    })
}

/// Resolve a TOML config file at `path` into a fully expanded `ResolvedConfig`.
pub fn resolve_config(path: &str) -> Result<ResolvedConfig, String> {
    let abs_config = {
        let p = Path::new(path);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| format!("slopgate: cwd unavailable: {e}"))?
                .join(p)
        }
    };
    if !abs_config.is_file() {
        return Err(format!(
            "slopgate: config not found: {}",
            abs_config.display()
        ));
    }
    let config_dir = abs_config.parent().unwrap_or(Path::new(".")).to_path_buf();
    let repo_root = repository_root(&config_dir)?;

    let contents = std::fs::read_to_string(&abs_config)
        .map_err(|e| format!("slopgate: read config {}: {e}", abs_config.display()))?;

    let raw: RawConfig = toml::from_str(&contents).map_err(|error| format!("slopgate: parse config {}: {error}. The configuration must be TOML; use explicit init/migration for legacy formats.", abs_config.display()))?;
    resolve_inner(raw, config_dir, repo_root)
}

/// Resolve inline TOML (unit tests). Uses `.` as `config_dir` and git/cwd for `repo_root`.
pub fn resolve_config_str(toml_src: &str) -> Result<ResolvedConfig, String> {
    let config_dir = PathBuf::from(".");
    let repo_root = repository_root(&config_dir)?;
    let raw: RawConfig =
        toml::from_str(toml_src).map_err(|e| format!("slopgate: parse config: {e}"))?;
    resolve_inner(raw, config_dir, repo_root)
}

impl crate::stats::store::ProjectStatsConfig for ResolvedConfig {
    fn config_dir(&self) -> &Path {
        Path::new(&self.config_dir)
    }
}

/// Resolve generated TOML against its final paths before committing it to disk.
pub fn resolve_config_text_at(
    contents: &str,
    config_dir: &Path,
    repo_root: &Path,
) -> Result<ResolvedConfig, String> {
    let raw: RawConfig =
        toml::from_str(contents).map_err(|error| format!("slopgate: parse config: {error}"))?;
    resolve_inner(raw, config_dir.to_path_buf(), repo_root.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    fn cfg_path() -> String {
        format!("{}/tests/fixtures/config.toml", env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn validate_pattern_rejects_bad_regex() {
        assert!(validate_pattern_str("a(b", Some("")).is_err());
        assert!(validate_pattern_str(r"\d+", Some("i")).is_ok());
    }

    #[test]
    fn defaults_present() {
        let c = resolve_config(&cfg_path()).unwrap();
        assert!(c.exts.contains(".ts") && c.exts.contains(".tsx"));
        assert!(c.skip_dirs.contains("node_modules"));
        assert!(c.gate.staged.contains("critical") && c.gate.staged.contains("high"));
        assert_eq!(c.checker_concurrency, 3);
    }

    #[test]
    fn explicit_fixtures_are_config_relative_without_engine_fixture_injection() {
        let repo = tempfile::tempdir().unwrap();
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success());

        let config_dir = repo.path().join(".slopgate");
        let fixture_dir = config_dir.join("fixtures");
        fs::create_dir_all(&fixture_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            "roots = []\nfixtures = \"./fixtures\"\n",
        )
        .unwrap();

        let config = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap();
        assert_eq!(config.fixtures_dirs, vec![fixture_dir.to_string_lossy()]);
        assert!(!repo.path().join("rules").exists());
    }

    #[test]
    fn resolves_baseline_packs_and_dedupes() {
        let c = resolve_config(&cfg_path()).unwrap();
        let ids: Vec<&str> = c.patterns.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.iter().any(|i| i.starts_with("no-stubs")));
        let mut seen = std::collections::HashSet::new();
        for p in &c.patterns {
            assert!(seen.insert(&p.id), "dup id {}", p.id);
        }
    }

    #[test]
    fn matches_js_resolver_machine_surface() {
        let vp = format!(
            "{}/tests/parity_vectors/resolved_config.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let js: Value = serde_json::from_str(&std::fs::read_to_string(vp).unwrap()).unwrap();
        let rust = resolve_config(&cfg_path()).unwrap();
        let js_ids = sorted_id_sev(&js["patterns"]);
        let mut rust_ids: Vec<String> = rust
            .patterns
            .iter()
            .map(|p| format!("{}:{}", p.id, p.severity))
            .collect();
        rust_ids.sort();
        assert_eq!(
            rust_ids, js_ids,
            "pattern id:severity set must match JS resolver"
        );
        assert_eq!(sorted_strs(&js["exts"]), sorted_set(&rust.exts));
        assert_eq!(
            sorted_strs(&js["gate"]["staged"]),
            sorted_set(&rust.gate.staged)
        );
    }

    #[test]
    fn unknown_baseline_pack_errors() {
        assert!(resolve_config_str("baseline = [\"nope\"]\n").is_err());
    }

    fn write_temp_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn resolves_project_rule_pack() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        write_temp_file(
            &config_dir.join("rules/proj.json"),
            r#"{"proj":[{"id":"proj-x","severity":"high","pattern":"FORBIDDEN_TOKEN","resolution":"remove it","canary":"FORBIDDEN_TOKEN","excludeGlobs":["**/*.md"]}]}"#,
        );
        write_temp_file(
            &config_dir.join("config.toml"),
            r#"rules = ["./rules/proj.json"]"#,
        );
        let cfg = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap();
        let proj = cfg
            .patterns
            .iter()
            .find(|p| p.id == "proj-x")
            .expect("proj-x pattern");
        assert_eq!(proj.resolution, "remove it");
        assert_eq!(proj.exclude_globs, Some(vec!["**/*.md".to_string()]));
    }

    #[test]
    fn project_rule_pack_bad_regex_errors_with_pack_tag() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        write_temp_file(
            &config_dir.join("rules/proj.json"),
            r#"{"proj":[{"id":"bad","severity":"high","pattern":"(","resolution":"fix it"}]}"#,
        );
        write_temp_file(
            &config_dir.join("config.toml"),
            r#"rules = ["./rules/proj.json"]"#,
        );
        let err = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap_err();
        assert!(err.contains("(from project:proj in"), "err={err}");
        assert!(err.contains("proj.json"), "err={err}");
    }

    #[test]
    fn project_rule_pack_missing_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        write_temp_file(
            &config_dir.join("config.toml"),
            r#"rules = ["./rules/nope.json"]"#,
        );
        let err = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap_err();
        assert!(
            err.contains("cannot read project rule pack") && err.contains("nope.json"),
            "err={err}"
        );
    }

    #[test]
    fn resolves_two_project_rule_packs() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        write_temp_file(
            &config_dir.join("rules/a.json"),
            r#"{"pack-a":[{"id":"proj-a","severity":"high","pattern":"TOKEN_A","resolution":"remove a","canary":"TOKEN_A"}]}"#,
        );
        write_temp_file(
            &config_dir.join("rules/b.json"),
            r#"{"pack-b":[{"id":"proj-b","severity":"medium","pattern":"TOKEN_B","resolution":"remove b","canary":"TOKEN_B"}]}"#,
        );
        write_temp_file(
            &config_dir.join("config.toml"),
            r#"rules = ["./rules/a.json", "./rules/b.json"]"#,
        );
        let cfg = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap();
        let ids: std::collections::HashSet<_> =
            cfg.patterns.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains("proj-a"));
        assert!(ids.contains("proj-b"));
    }

    #[test]
    fn project_rule_pack_second_path_missing_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        write_temp_file(
            &config_dir.join("rules/a.json"),
            r#"{"pack-a":[{"id":"proj-a","severity":"high","pattern":"TOKEN_A","resolution":"remove a","canary":"TOKEN_A"}]}"#,
        );
        write_temp_file(
            &config_dir.join("config.toml"),
            r#"rules = ["./rules/a.json", "./rules/b.json"]"#,
        );
        let err = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap_err();
        assert!(
            err.contains("cannot read project rule pack") && err.contains("b.json"),
            "err={err}"
        );
    }

    #[test]
    fn project_rule_pack_malformed_json_errors_at_resolve_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        let pack_path = config_dir.join("rules/bad.json");
        write_temp_file(&pack_path, "{not json");
        write_temp_file(
            &config_dir.join("config.toml"),
            r#"rules = ["./rules/bad.json"]"#,
        );
        let err = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap_err();
        assert!(err.contains("invalid project rule pack"), "err={err}");
        assert!(err.contains("bad.json"), "err={err}");
    }

    #[test]
    fn project_rule_pack_overrides_colliding_baseline_id() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path();
        let r_baseline = {
            write_temp_file(&config_dir.join("config.toml"), r#"baseline = ["raw-hex"]"#);
            let cfg = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap();
            let baseline_rule = cfg
                .patterns
                .iter()
                .find(|p| p.id == "raw-hex-color")
                .expect("raw-hex-color from baseline");
            baseline_rule.resolution.clone()
        };
        let r_project = "PROJECT override resolution";
        assert_ne!(r_project, r_baseline);
        write_temp_file(
            &config_dir.join("rules/proj.json"),
            r##"{"proj":[{"id":"raw-hex-color","severity":"high","pattern":"#PROJECT","resolution":"PROJECT override resolution","canary":"#abc"}]}"##,
        );
        write_temp_file(
            &config_dir.join("config.toml"),
            r#"baseline = ["raw-hex"]
rules = ["./rules/proj.json"]
ruleOverrides = ["raw-hex-color"]"#,
        );
        let cfg = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap();
        let matches: Vec<_> = cfg
            .patterns
            .iter()
            .filter(|p| p.id == "raw-hex-color")
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].resolution, r_project);
    }

    fn sorted_id_sev(v: &Value) -> Vec<String> {
        let mut out: Vec<String> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                format!(
                    "{}:{}",
                    p["id"].as_str().unwrap(),
                    p["severity"].as_str().unwrap()
                )
            })
            .collect();
        out.sort();
        out
    }

    fn sorted_strs(v: &Value) -> Vec<String> {
        let mut out: Vec<String> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_string())
            .collect();
        out.sort();
        out
    }

    fn sorted_set(s: &std::collections::HashSet<String>) -> Vec<String> {
        let mut out: Vec<String> = s.iter().cloned().collect();
        out.sort();
        out
    }
}
