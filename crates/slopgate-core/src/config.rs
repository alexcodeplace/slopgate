//! Native TOML config resolver — mirrors `src/config.mjs` `resolveConfig`.

use crate::rules::packs::{self, Pattern, UxPack};
use crate::source_view::SourceView;
use indexmap::IndexMap;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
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
    /// Supplied by the composition root, like the checkers.
    pub source_views: Vec<SourceView>,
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

/// How far a text rule's expression is checked while the configuration loads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleCheck {
    /// Build the engine, as every command except a single-file scan does.
    Compile,
    /// Parse the expression only. The scan reports a rule it needs and cannot build.
    Syntax,
}

/// Validate a pattern's required fields and regex compile-ability.
pub fn validate_pattern(p: &Pattern) -> Result<(), String> {
    check_pattern(p, RuleCheck::Compile)
}

fn check_pattern(p: &Pattern, check: RuleCheck) -> Result<(), String> {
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
    match check {
        RuleCheck::Compile => validate_pattern_str(&p.pattern, p.flags.as_deref()),
        RuleCheck::Syntax => {
            crate::regex_engine::check_syntax(&p.pattern, p.flags.as_deref().unwrap_or(""))
                .map_err(|e| format!("slopgate: bad regex: {e}"))
        }
    }
}

/// Validate a raw regex pattern + optional flags by compiling it through the SAME
/// engine used for matching (`regex_engine::compile_line_regex` — fancy-regex with
/// JS-compat translation). Validating with the strict `regex` crate wrongly rejected
/// look-ahead patterns that both the matcher and JS `RegExp` accept (e.g. baseline
/// `raw-rgb-color`'s `(?![^)]*var\()`).
pub fn validate_pattern_str(pattern: &str, flags: Option<&str>) -> Result<(), String> {
    crate::regex_engine::compile_line_regex(pattern, flags.unwrap_or(""))
        .map(|_| ())
        .map_err(|e| format!("slopgate: bad regex: {e}"))
}

/// `check` concerns the project's own text rules. The built-in ones are part of this
/// executable, and a test compiles every one of them.
fn resolve_inner(
    raw: RawConfig,
    config_dir: PathBuf,
    repo_root: PathBuf,
    check: RuleCheck,
) -> Result<ResolvedConfig, String> {
    let baseline_packs = packs::baseline_packs();
    let stack_packs = packs::stack_packs();
    let ux_packs = packs::ux_packs();
    let structural_packs = packs::structural_packs();
    let ast_enabled = raw.ast_enabled.unwrap_or(true);
    let engine = crate::assets::engine_root();

    let mut patterns: Vec<Pattern> = Vec::new();
    let mut pack_ast_dirs: Vec<PathBuf> = Vec::new();

    for name in &raw.baseline {
        let text = baseline_packs.get(name);
        let structural = structural_packs.get(name);
        if text.is_none() && structural.is_none() {
            let known: BTreeSet<&String> = baseline_packs
                .keys()
                .chain(structural_packs.keys())
                .collect();
            return Err(format!(
                "slopgate: unknown baseline pack \"{name}\" (known: {})",
                known
                    .iter()
                    .map(|s| s.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if text.is_none() && !ast_enabled {
            return Err(format!(
                "slopgate: baseline pack \"{name}\" has only structural rules, but astEnabled is false"
            ));
        }
        let mut rules = text.cloned().unwrap_or_default();
        if let (Some(files), true) = (structural, ast_enabled) {
            pack_ast_dirs.push(engine.join("rules/packs").join(name));
            for rule in &mut rules {
                let excluded = rule.exclude_globs.get_or_insert_default();
                excluded.extend(files.iter().cloned());
            }
        }
        patterns.extend(rules);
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
        patterns.extend(pack.iter().cloned());
    }

    let mut project_rule_ids = HashSet::new();
    for rel_path in &raw.rules {
        let abs = resolve_path(&config_dir, rel_path);
        let pack = packs::load_project_pack(&abs)?;
        if pack.values().all(Vec::is_empty) {
            return Err(format!(
                "slopgate: project rule pack \"{}\" contains no rule",
                abs.display()
            ));
        }
        for (pack_name, patterns_in) in &pack {
            for p in patterns_in {
                check_pattern(p, check)
                    .map_err(|e| format!("{e} (from project:{pack_name} in {})", abs.display()))?;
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
            patterns.push(overridden);
        }
        for id in &pack.ast_ids {
            ux_ast_severity.insert(id.clone(), sev.clone());
            ux_enabled_ast = true;
        }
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
    // A reviewed override replaces the policy, so its structural rule is off as well.
    let mut ast_disable: HashSet<String> = raw.ast_disable.into_iter().collect();
    ast_disable.extend(raw.rule_overrides);

    for (id, adapter) in &raw.adapters {
        adapter.validate(id)?;
    }
    if raw.checker_concurrency.is_some_and(|n| n == 0 || n > 64) {
        return Err("slopgate: checkerConcurrency must be 1..64".into());
    }
    let mut ast_rule_dirs = vec![engine.join("rules/baseline/ast")];
    pack_ast_dirs.sort();
    pack_ast_dirs.dedup();
    ast_rule_dirs.extend(pack_ast_dirs);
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
        ast_enabled,
        ast_binary,
        ast_disable,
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
        source_views: vec![],
    })
}

/// Resolve a TOML config file at `path` into a fully expanded `ResolvedConfig`.
pub fn resolve_config(path: &str) -> Result<ResolvedConfig, String> {
    resolve_config_checked(path, RuleCheck::Compile)
}

/// Resolve a configuration for scanning one file. Rule expressions are parsed but
/// not compiled, because the scan compiles the ones that can apply to the file.
pub fn resolve_config_for_file(path: &str) -> Result<ResolvedConfig, String> {
    resolve_config_checked(path, RuleCheck::Syntax)
}

fn resolve_config_checked(path: &str, check: RuleCheck) -> Result<ResolvedConfig, String> {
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
    resolve_inner(raw, config_dir, repo_root, check)
}

/// Resolve inline TOML (unit tests). Uses `.` as `config_dir` and git/cwd for `repo_root`.
pub fn resolve_config_str(toml_src: &str) -> Result<ResolvedConfig, String> {
    let config_dir = PathBuf::from(".");
    let repo_root = repository_root(&config_dir)?;
    let raw: RawConfig =
        toml::from_str(toml_src).map_err(|e| format!("slopgate: parse config: {e}"))?;
    resolve_inner(raw, config_dir, repo_root, RuleCheck::Compile)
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
    resolve_inner(
        raw,
        config_dir.to_path_buf(),
        repo_root.to_path_buf(),
        RuleCheck::Compile,
    )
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
    fn every_built_in_rule_is_valid() {
        let ux = packs::ux_packs().into_values().flat_map(|pack| pack.regex);
        let keyed = [packs::baseline_packs(), packs::stack_packs()];
        let rules: Vec<Pattern> = keyed
            .into_iter()
            .flat_map(|packs| packs.into_values().flatten())
            .chain(ux)
            .collect();
        assert!(rules.len() > 30, "only {} rules", rules.len());
        for rule in rules {
            assert_eq!(validate_pattern(&rule), Ok(()), "{}", rule.id);
        }
    }

    #[test]
    fn a_file_scan_configuration_differs_only_in_when_rules_are_compiled() {
        assert_eq!(
            resolve_config_for_file(&cfg_path()),
            resolve_config(&cfg_path())
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "rules = [\"./rules.json\"]\n").unwrap();
        for (pattern, complete, file) in [("[z-a]", false, true), ("(", false, false)] {
            let rule = serde_json::json!({"project": [
                {"id": "r", "severity": "high", "pattern": pattern, "resolution": "fix"}
            ]});
            fs::write(dir.path().join("rules.json"), rule.to_string()).unwrap();
            let path = path.to_string_lossy();
            assert_eq!(resolve_config(&path).is_ok(), complete, "{pattern}");
            assert_eq!(resolve_config_for_file(&path).is_ok(), file, "{pattern}");
        }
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
    fn text_rules_leave_files_to_the_structural_rules_of_their_pack() {
        let pack = "baseline = [\"as-any\"]\n";
        let both = resolve_config_str(pack).unwrap();
        assert!(both.ast_rule_dirs.iter().any(|dir| dir.ends_with("as-any")));
        let text_only = resolve_config_str(&format!("astEnabled = false\n{pack}")).unwrap();
        assert_eq!(both.patterns.len(), text_only.patterns.len());
        for (rule, alone) in both.patterns.iter().zip(&text_only.patterns) {
            let excluded = |rule: &Pattern| {
                let globs = rule.exclude_globs.clone().unwrap_or_default();
                crate::glob::path_matches_globs("src/a.ts", &globs)
            };
            assert!(excluded(rule), "{}", rule.id);
            assert!(!excluded(alone), "{}", rule.id);
        }
    }

    #[test]
    fn a_structural_pack_without_the_structural_engine_errors() {
        let pack = "baseline = [\"no-console\"]\n";
        assert!(resolve_config_str(pack).is_ok());
        let error = resolve_config_str(&format!("astEnabled = false\n{pack}")).unwrap_err();
        assert!(error.contains("only structural rules"), "{error}");
    }

    #[test]
    fn a_project_rule_pack_without_a_rule_errors() {
        let dir = tempfile::tempdir().unwrap();
        write_temp_file(&dir.path().join("rules.json"), r#"{"project": []}"#);
        write_temp_file(
            &dir.path().join("config.toml"),
            "rules = [\"./rules.json\"]\n",
        );
        let path = dir.path().join("config.toml");
        let error = resolve_config(&path.to_string_lossy()).unwrap_err();
        assert!(error.contains("contains no rule"), "{error}");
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
