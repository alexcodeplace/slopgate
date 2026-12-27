//! Self-test orchestrator — port of `src/selftest.mjs` (`runSelfTest`).

use crate::checkers::actionlint::{parse_actionlint_json, ActionlintFinding};
use crate::checkers::depcruise::parse_depcruise_output;
use crate::checkers::depcruise::DepcruiseParsed;
use crate::checkers::jscpd::parse_jscpd_report;
use crate::checkers::jscpd::JscpdClone;
use crate::checkers::knip::parse_knip_output;
use crate::checkers::knip::KnipFinding;
use crate::checkers::oxlint::parse_oxlint_output;
use crate::checkers::shellcheck::{parse_shellcheck_output, ShellcheckFinding};
use crate::checkers::tsc::{parse_tsc_output, TscError};
use crate::checkers::type_coverage::{parse_type_coverage_output, TypeCoverageEntry};
use crate::checkers::typos::{parse_typos_json_lines, TyposFinding};
use serde_json::{json, Value};
use slopgate_core::ast_engine::{run_ast_grep_scan, AstGrepScanOpts};
use slopgate_core::config::ResolvedConfig;
use slopgate_core::regex_engine::evaluate_text_pattern;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

fn eprint(msg: &str) {
    let _ = writeln!(io::stderr(), "{msg}");
}

fn regex_test(pattern: &str, flags: &str, text: &str) -> Result<bool, String> {
    evaluate_text_pattern(pattern, flags, text)
}

fn baseline_ast_dir() -> String {
    crate::init::run::engine_root()
        .join("rules/baseline/ast")
        .to_string_lossy()
        .into_owned()
}

fn checker_fixtures_dir(config: &ResolvedConfig) -> PathBuf {
    config
        .fixtures_dirs
        .first()
        .map(|dir| Path::new(dir).join("checker-outputs"))
        .unwrap_or_else(|| Path::new(&config.config_dir).join("fixtures/checker-outputs"))
}

fn stringify_tsc_output(errors: &[TscError]) -> String {
    let arr: Vec<Value> = errors
        .iter()
        .map(|e| {
            json!({
                "file": e.file,
                "line": e.line,
                "code": e.code,
                "message": e.message,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

fn stringify_knip_output(findings: &[KnipFinding]) -> String {
    let arr: Vec<Value> = findings
        .iter()
        .map(|f| {
            json!({
                "type": f.finding_type,
                "file": f.file,
                "line": f.line,
                "name": f.name,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

fn stringify_jscpd_output(clones: &[JscpdClone]) -> String {
    let arr: Vec<Value> = clones
        .iter()
        .map(|c| {
            json!({
                "firstFile": c.first_file,
                "firstStart": c.first_start,
                "firstEnd": c.first_end,
                "secondFile": c.second_file,
                "secondStart": c.second_start,
                "secondEnd": c.second_end,
                "lines": c.lines,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

fn stringify_depcruise_output(parsed: &[DepcruiseParsed]) -> String {
    let arr: Vec<Value> = parsed
        .iter()
        .map(|v| {
            json!({
                "rule": v.rule,
                "severity": v.severity,
                "from": v.from,
                "to": v.to,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

fn stringify_type_coverage_output(entries: &[TypeCoverageEntry]) -> String {
    let arr: Vec<Value> = entries
        .iter()
        .map(|e| {
            json!({
                "file": e.file,
                "line": e.line,
                "name": e.name,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

fn stringify_shellcheck_output(findings: &[ShellcheckFinding]) -> String {
    let arr: Vec<Value> = findings
        .iter()
        .map(|f| {
            json!({
                "file": f.file,
                "line": f.line,
                "code": f.code,
                "level": f.level,
                "message": f.message,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

fn stringify_actionlint_output(findings: &[ActionlintFinding]) -> String {
    let arr: Vec<Value> = findings
        .iter()
        .map(|f| {
            json!({
                "file": f.file,
                "line": f.line,
                "column": f.column,
                "kind": f.kind,
                "message": f.message,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

fn stringify_typos_output(findings: &[TyposFinding]) -> String {
    let arr: Vec<Value> = findings
        .iter()
        .map(|f| {
            json!({
                "file": f.file,
                "line": f.line,
                "typo": f.typo,
                "corrections": f.corrections,
            })
        })
        .collect();
    serde_json::to_string(&arr).unwrap_or_else(|_| "[]".into())
}

struct ParserFixture<'a> {
    id: &'a str,
    input: &'a str,
    expected: &'a str,
    parse: fn(&str) -> Result<String, String>,
}

fn parse_tsc_fixture(text: &str) -> Result<String, String> {
    Ok(stringify_tsc_output(&parse_tsc_output(text)))
}

fn parse_knip_fixture(text: &str) -> Result<String, String> {
    let j: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    Ok(stringify_knip_output(&parse_knip_output(&j)))
}

fn parse_oxlint_fixture(text: &str) -> Result<String, String> {
    let report: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let (findings, errors) = parse_oxlint_output(&report);
    if !errors.is_empty() {
        return Err(errors.join("; "));
    }
    let findings: Vec<Value> = findings
        .into_iter()
        .map(|finding| {
            json!({
                "rule": finding.rule, "severity": finding.severity,
                "file": finding.file, "line": finding.line
            })
        })
        .collect();
    serde_json::to_string(&findings).map_err(|e| e.to_string())
}

fn parse_jscpd_fixture(text: &str) -> Result<String, String> {
    let clones = parse_jscpd_report(text)?;
    Ok(stringify_jscpd_output(&clones))
}

fn parse_depcruise_fixture(text: &str) -> Result<String, String> {
    let j: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    Ok(stringify_depcruise_output(&parse_depcruise_output(&j)))
}

fn parse_type_coverage_fixture(text: &str) -> Result<String, String> {
    Ok(stringify_type_coverage_output(&parse_type_coverage_output(
        text,
        Some("/repo"),
    )))
}

fn parse_shellcheck_fixture(text: &str) -> Result<String, String> {
    let j: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    Ok(stringify_shellcheck_output(&parse_shellcheck_output(&j)))
}

fn parse_actionlint_fixture(text: &str) -> Result<String, String> {
    let j: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    Ok(stringify_actionlint_output(&parse_actionlint_json(&j)))
}

fn parse_typos_fixture(text: &str) -> Result<String, String> {
    Ok(stringify_typos_output(&parse_typos_json_lines(text)?))
}

const PARSER_FIXTURES: &[ParserFixture<'_>] = &[
    ParserFixture {
        id: "tsc",
        input: "tsc.txt",
        expected: "tsc.expected.json",
        parse: parse_tsc_fixture,
    },
    ParserFixture {
        id: "oxlint",
        input: "oxlint.json",
        expected: "oxlint.expected.json",
        parse: parse_oxlint_fixture,
    },
    ParserFixture {
        id: "knip",
        input: "knip.json",
        expected: "knip.expected.json",
        parse: parse_knip_fixture,
    },
    ParserFixture {
        id: "jscpd",
        input: "jscpd.json",
        expected: "jscpd.expected.json",
        parse: parse_jscpd_fixture,
    },
    ParserFixture {
        id: "depcruise",
        input: "depcruise.json",
        expected: "depcruise.expected.json",
        parse: parse_depcruise_fixture,
    },
    ParserFixture {
        id: "type-coverage",
        input: "type-coverage.txt",
        expected: "type-coverage.expected.json",
        parse: parse_type_coverage_fixture,
    },
    ParserFixture {
        id: "shellcheck",
        input: "shellcheck.json",
        expected: "shellcheck.expected.json",
        parse: parse_shellcheck_fixture,
    },
    ParserFixture {
        id: "actionlint",
        input: "actionlint.json",
        expected: "actionlint.expected.json",
        parse: parse_actionlint_fixture,
    },
    ParserFixture {
        id: "typos",
        input: "typos.jsonl",
        expected: "typos.expected.json",
        parse: parse_typos_fixture,
    },
];

/// The ID under which a rule's findings are reported. Rules that are the same policy for
/// several languages share one, see `parse_ast_grep_json`.
fn reported_rule_id(yml_text: &str) -> Option<String> {
    let shared = regex::Regex::new(r#"(?m)^note: '\{"id":"([^"]+)""#).ok()?;
    match shared.captures(yml_text) {
        Some(captures) => Some(captures[1].to_string()),
        None => extract_ast_rule_id(yml_text),
    }
}

fn extract_ast_rule_id(yml_text: &str) -> Option<String> {
    let re = regex::Regex::new(r"(?m)^id:\s*(\S+)").ok()?;
    re.captures(yml_text).map(|c| c[1].to_string())
}

/// Run engine self-test against canaries and fixtures. Mirrors `runSelfTest`. Never panics.
pub fn run_self_test(config: &ResolvedConfig) -> i32 {
    let mut failed = 0i32;
    let mut required_project_rules: std::collections::BTreeSet<String> =
        config.project_rule_ids.iter().cloned().collect();

    for p in &config.patterns {
        let Some(canary) = &p.canary else {
            eprint(&format!(
                "WARN {}: no canary — cannot prove rule still fires",
                p.id
            ));
            if config.project_rule_ids.contains(&p.id) {
                failed += 1;
            }
            continue;
        };
        if config.project_rule_ids.contains(&p.id)
            && p.negative_canary.as_ref().is_none_or(Vec::is_empty)
        {
            eprint(&format!(
                "FAIL {}: project rule needs a negative canary",
                p.id
            ));
            failed += 1;
        }
        let flags = p.flags.as_deref().unwrap_or("");
        match regex_test(&p.pattern, flags, canary) {
            Err(e) => {
                eprint(&format!("FAIL {}: regex invalid: {e}", p.id));
                failed += 1;
                continue;
            }
            Ok(false) => {
                eprint(&format!("FAIL {}: canary not matched: {canary}", p.id));
                failed += 1;
            }
            Ok(true) => eprint(&format!("OK {}", p.id)),
        }
        for neg in p.negative_canary.as_deref().unwrap_or(&[]) {
            match regex_test(&p.pattern, flags, neg) {
                Err(e) => {
                    eprint(&format!("FAIL {}: regex invalid: {e}", p.id));
                    failed += 1;
                }
                Ok(true) => {
                    eprint(&format!("FAIL {}: negative canary matched: {neg}", p.id));
                    failed += 1;
                }
                Ok(false) => eprint(&format!("OK {} (negative)", p.id)),
            }
        }
    }

    for r in &config.roots {
        if !Path::new(r).exists() {
            eprint(&format!("FAIL config: root missing: {r}"));
            failed += 1;
        }
    }

    let mut fixtures_dirs = Vec::new();
    for d in &config.fixtures_dirs {
        if !Path::new(d).exists() {
            eprint(&format!("FAIL config: fixtures dir missing: {d}"));
            failed += 1;
        } else {
            fixtures_dirs.push(d.clone());
        }
    }

    let ast = run_ast_grep_scan(
        config,
        Some(&fixtures_dirs),
        &AstGrepScanOpts {
            raw_targets: true,
            ..Default::default()
        },
    );

    if config.ast_enabled && (!ast.available || !ast.errors.is_empty()) {
        eprint(&format!(
            "FAIL required AST self-test incomplete: {}",
            ast.errors.join("; ")
        ));
        failed += 1;
    } else if config.ast_enabled
        && !ast.violations.iter().any(|v| v.id == "slopgate-canary")
        && config.project_rule_ids.is_empty()
        && config
            .fixtures_dirs
            .iter()
            .all(|path| path.contains("rules/baseline/fixtures"))
    {
        for e in &ast.errors {
            eprint(&format!("FAIL ast: {e}"));
        }
        eprint("FAIL ast-grep canary: slopgate-canary did not fire on fixtures");
        failed += 1;
    } else {
        eprint(&format!(
            "OK ast-grep canary ({} fixture violations)",
            ast.violations.len()
        ));
    }

    let baseline_ast = baseline_ast_dir();
    // The rules of a pack are proven by the shipped fixtures, not by those of a project.
    let packs = crate::init::run::engine_root().join("rules/packs");
    let uses_shipped_fixtures = config
        .fixtures_dirs
        .iter()
        .all(|path| path.contains("rules/baseline/fixtures"));
    let project_ast_dirs: Vec<&str> = config
        .ast_rule_dirs
        .iter()
        .filter(|d| **d != baseline_ast && Path::new(d).exists())
        .filter(|d| uses_shipped_fixtures || !Path::new(d).starts_with(&packs))
        .map(String::as_str)
        .collect();

    if !ast.available {
        if !project_ast_dirs.is_empty() {
            eprint("WARN ast-grep unavailable — project ast rules not verified");
        }
    } else {
        for dir in project_ast_dirs {
            let entries = match fs::read_dir(dir) {
                Ok(e) => e,
                Err(e) => {
                    eprint(&format!("FAIL ast {dir}: read dir: {e}"));
                    failed += 1;
                    continue;
                }
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".yml") && !name.ends_with(".yaml") {
                    continue;
                }
                let path = entry.path();
                let text = match fs::read_to_string(&path) {
                    Ok(t) => t,
                    Err(e) => {
                        eprint(&format!("FAIL ast {name}: read: {e}"));
                        failed += 1;
                        continue;
                    }
                };
                let id = reported_rule_id(&text);
                let Some(id) = id else {
                    eprint(&format!("FAIL ast {name}: no \"id:\" line"));
                    failed += 1;
                    continue;
                };

                if config.ast_disable.contains(&id) {
                    eprint(&format!("SKIP ast {id} (astDisable)"));
                    continue;
                }
                if config
                    .project_ast_dirs
                    .iter()
                    .any(|directory| Path::new(directory) == Path::new(dir))
                {
                    required_project_rules.insert(id.clone());
                }
                if !ast.violations.iter().any(|v| v.id == id) {
                    eprint(&format!(
                        "FAIL ast {id}: did not fire on fixtures — add a trigger to the project fixtures dir"
                    ));
                    failed += 1;
                } else {
                    eprint(&format!("OK ast {id}"));
                }
            }
        }
    }

    let has_contract = config
        .fixtures_dirs
        .iter()
        .any(|directory| Path::new(directory).join("expectations.json").is_file());
    if has_contract || !required_project_rules.is_empty() {
        let contracts: Vec<_> = config
            .fixtures_dirs
            .iter()
            .map(|directory| Path::new(directory).join("expectations.json"))
            .filter(|path| path.is_file())
            .collect();
        if contracts.len() != 1 {
            eprint("FAIL project policy requires exactly one expectations.json fixture contract");
            failed += 1;
        } else {
            match slopgate_core::fixture_contract::verify(
                config,
                &contracts[0],
                &required_project_rules,
                crate::checkers::index::CHECKERS,
            ) {
                Ok(count) => eprint(&format!("OK {count} exact project fixture cases")),
                Err(errors) => {
                    failed += 1;
                    for error in errors {
                        eprint(&format!("FAIL {error}"));
                    }
                }
            }
        }
    }
    // Parser conformance belongs to shipped checker implementations, not files
    // a consumer project must copy into its own fixture directory.
    let mut engine_fixture_config = config.clone();
    engine_fixture_config.fixtures_dirs = vec![crate::init::run::engine_root()
        .join("rules/baseline/fixtures")
        .to_string_lossy()
        .into_owned()];
    let fix_dir = checker_fixtures_dir(&engine_fixture_config);
    for f in PARSER_FIXTURES {
        let in_path = fix_dir.join(f.input);
        let exp_path = fix_dir.join(f.expected);
        if !in_path.exists() || !exp_path.exists() {
            eprint(&format!("FAIL parser {}: fixture missing", f.id));
            failed += 1;
            continue;
        }
        let input = match fs::read_to_string(&in_path) {
            Ok(t) => t,
            Err(e) => {
                eprint(&format!("FAIL parser {}: {e}", f.id));
                failed += 1;
                continue;
            }
        };
        let expected_raw = match fs::read_to_string(&exp_path) {
            Ok(t) => t,
            Err(e) => {
                eprint(&format!("FAIL parser {}: {e}", f.id));
                failed += 1;
                continue;
            }
        };
        let want = match serde_json::from_str::<Value>(&expected_raw) {
            Ok(v) => serde_json::to_string(&v).unwrap_or_else(|_| expected_raw.clone()),
            Err(_) => expected_raw.clone(),
        };
        match (f.parse)(&input) {
            Ok(got) if got == want => eprint(&format!("OK parser {}", f.id)),
            Ok(_) => {
                eprint(&format!("FAIL parser {}: parsed output != expected", f.id));
                failed += 1;
            }
            Err(e) => {
                eprint(&format!("FAIL parser {}: {e}", f.id));
                failed += 1;
            }
        }
    }

    if failed > 0 {
        1
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::init::run::engine_root;
    use indexmap::IndexMap;
    use slopgate_core::config::GateAllow;
    use slopgate_core::rules::packs::{baseline_packs, ux_packs, Pattern};
    use std::collections::{BTreeMap, HashSet};
    use std::process::Command;

    fn slopgate_repo_with_fixtures() -> PathBuf {
        let engine = engine_root();
        if engine.join("rules/baseline/fixtures").is_dir() {
            return engine;
        }
        let main = engine.join("../../..");
        if main.join("rules/baseline/fixtures").is_dir() {
            return main.canonicalize().unwrap_or(main);
        }
        engine
    }

    fn copy_dir_all(src: &Path, dst: &Path) {
        if !dst.exists() {
            let _ = fs::create_dir_all(dst);
        }
        let Ok(entries) = fs::read_dir(src) else {
            return;
        };
        for entry in entries.flatten() {
            let ty = entry.file_type().ok();
            let dest = dst.join(entry.file_name());
            if ty.as_ref().is_some_and(|t| t.is_dir()) {
                copy_dir_all(&entry.path(), &dest);
            } else if ty.as_ref().is_some_and(|t| t.is_file()) {
                let _ = fs::copy(entry.path(), dest);
            }
        }
    }

    /// Build the selftest.config.mjs equivalent without resolver regex validation
    /// (lookahead patterns compile via fancy-regex at self-test time).
    fn build_selftest_config(repo: &Path) -> ResolvedConfig {
        const BASELINE: &[&str] = &[
            "no-stubs",
            "ts-suppress",
            "as-any",
            "no-narration-comments",
            "raw-hex",
            "kv-ban",
            "live-secrets",
            "eval-ban",
            "pii-logs",
            "weak-hash",
            "sql-safety",
        ];
        const UX: &[(&str, &str)] = &[
            ("a11y", "high"),
            ("cls", "high"),
            ("feedback", "high"),
            ("taste", "advisory"),
            ("advisory", "advisory"),
        ];

        let baseline = baseline_packs();
        let structural = slopgate_core::rules::packs::structural_packs();
        let ux = ux_packs();
        let mut patterns: Vec<Pattern> = Vec::new();
        for name in BASELINE {
            for mut rule in baseline.get(*name).cloned().unwrap_or_default() {
                if let Some(files) = structural.get(*name) {
                    let excluded = rule.exclude_globs.get_or_insert_default();
                    excluded.extend(files.iter().cloned());
                }
                patterns.push(rule);
            }
        }
        let mut ux_ast_severity: BTreeMap<String, String> = BTreeMap::new();
        for (key, sev) in UX {
            let Some(pack) = ux.get(*key) else {
                continue;
            };
            for p in &pack.regex {
                let mut overridden = p.clone();
                overridden.severity = (*sev).to_string();
                patterns.push(overridden);
            }
            for id in &pack.ast_ids {
                ux_ast_severity.insert(id.clone(), (*sev).to_string());
            }
        }
        let mut by_id: IndexMap<String, Pattern> = IndexMap::new();
        for p in patterns {
            by_id.insert(p.id.clone(), p);
        }
        let patterns: Vec<Pattern> = by_id.into_values().collect();

        let roots_rel = vec!["rules/baseline/fixtures/src".to_string()];
        let roots: Vec<String> = roots_rel
            .iter()
            .map(|r| repo.join(r).to_string_lossy().into_owned())
            .collect();
        let mut ast_rule_dirs = vec![repo
            .join("rules/baseline/ast")
            .to_string_lossy()
            .into_owned()];
        if repo.join("rules/ux/ast").is_dir() {
            ast_rule_dirs.push(repo.join("rules/ux/ast").to_string_lossy().into_owned());
        }
        for name in structural.keys() {
            let pack = repo.join("rules/packs").join(name);
            ast_rule_dirs.push(pack.to_string_lossy().into_owned());
        }

        ResolvedConfig {
            repo_root: repo.to_string_lossy().into_owned(),
            config_dir: repo.to_string_lossy().into_owned(),
            roots,
            roots_rel,
            exts: [".ts", ".tsx", ".astro"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            skip_dirs: ["node_modules"].iter().map(|s| s.to_string()).collect(),
            patterns,
            ast_rule_dirs,
            checkers: BTreeMap::new(),
            external_adapters: Default::default(),
            ast_enabled: true,
            ast_binary: None,
            project_rule_ids: Default::default(),
            project_ast_dirs: Default::default(),
            ast_disable: HashSet::new(),
            baseline_path: repo
                .join(".slopgate/baseline.json")
                .to_string_lossy()
                .into_owned(),
            suppressions_path: repo
                .join("rules/baseline/fixtures/suppressions.json")
                .to_string_lossy()
                .into_owned(),
            fixtures_dirs: vec![repo
                .join("rules/baseline/fixtures")
                .to_string_lossy()
                .into_owned()],
            checker_concurrency: 3,
            gate: GateAllow {
                file: ["critical", "high"].iter().map(|s| s.to_string()).collect(),
                staged: ["critical", "high"].iter().map(|s| s.to_string()).collect(),
            },
            ux_ast_severity,
            ux_ast_all: ux_packs()
                .values()
                .flat_map(|p| p.ast_ids.iter().cloned())
                .collect(),
            source_views: crate::source_views::SOURCE_VIEWS.to_vec(),
        }
    }

    fn sync_repo_tree(dst: &Path) {
        let src = slopgate_repo_with_fixtures();
        let pairs = [
            ("rules/baseline/fixtures", "rules/baseline/fixtures"),
            ("rules/baseline/ast", "rules/baseline/ast"),
            ("rules/ux/ast", "rules/ux/ast"),
            ("rules/packs", "rules/packs"),
        ];
        for (from, to) in pairs {
            let from_path = src.join(from);
            if from_path.is_dir() {
                copy_dir_all(&from_path, &dst.join(to));
            }
        }
    }

    fn ast_grep_available() -> bool {
        Command::new("ast-grep")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
            || slopgate_repo_with_fixtures()
                .join("node_modules/.bin/ast-grep")
                .exists()
    }

    /// ast-grep has a grammar of its own for files with markup, so most rules exist twice.
    #[test]
    fn a_policy_is_the_same_rule_in_both_grammars() {
        let packs = slopgate_repo_with_fixtures().join("rules/packs");
        let folders: Vec<String> = fs::read_dir(&packs)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let structural = slopgate_core::rules::packs::structural_packs();
        assert_eq!(folders.len(), structural.len());
        for pack in structural.keys() {
            for entry in fs::read_dir(packs.join(pack)).unwrap() {
                let path = entry.unwrap().path();
                let text = fs::read_to_string(&path).unwrap();
                let name = path.file_stem().unwrap().to_str().unwrap();
                assert_eq!(extract_ast_rule_id(&text).as_deref(), Some(name));
                let Some(policy) = name.strip_suffix("-tsx") else {
                    assert!(name.ends_with("-ts"), "{name}");
                    continue;
                };
                assert_eq!(reported_rule_id(&text).as_deref(), Some(policy));
                let twin = fs::read_to_string(path.with_file_name(format!("{policy}-ts.yml")));
                let twin = twin.unwrap_or_else(|error| panic!("{policy}-ts: {error}"));
                // `<T>value` is an assertion in one grammar and an element in the other.
                if ["as-any-cast", "explicit-any-annotation"].contains(&policy) {
                    continue;
                }
                let policy_of = |text: &str| -> String {
                    let start = text.find("ignores:").unwrap();
                    text[start..].to_string()
                };
                assert_eq!(policy_of(&text), policy_of(&twin), "{policy}");
            }
        }
    }

    #[test]
    fn self_test_passes_on_real_config() {
        if !ast_grep_available() {
            eprintln!("SKIP self_test_passes_on_real_config: ast-grep not available");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        sync_repo_tree(tmp.path());
        let config = build_selftest_config(tmp.path());
        assert_eq!(run_self_test(&config), 0, "self-test should pass");
    }

    fn write_temp_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    #[test]
    fn checker_fixtures_resolve_from_isolated_project_config() {
        use slopgate_core::config::resolve_config;

        let repo = tempfile::tempdir().unwrap();
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(repo.path())
            .status()
            .unwrap()
            .success());

        let config_dir = repo.path().join(".slopgate");
        let checker_dir = config_dir.join("fixtures/checker-outputs");
        fs::create_dir_all(&checker_dir).unwrap();
        write_temp_file(
            &config_dir.join("config.toml"),
            "roots = []\nfixtures = \"./fixtures\"\n",
        );

        let config = resolve_config(&config_dir.join("config.toml").to_string_lossy()).unwrap();
        assert_eq!(checker_fixtures_dir(&config), checker_dir);
        assert!(!repo.path().join("rules").exists());
    }

    /// Resolve a project pack via `config.toml`, then isolate the self-test surface:
    /// only resolved project pattern(s), no scan roots, and copied engine fixture paths so
    /// unrelated self-test phases (ast/parser) stay green while canary pass/fail is
    /// attributable to the project rule.
    fn build_project_pack_selftest_config(dir: &Path, proj_json: &str) -> ResolvedConfig {
        use slopgate_core::config::resolve_config;

        sync_repo_tree(dir);
        write_temp_file(&dir.join("rules/proj.json"), proj_json);
        write_temp_file(&dir.join("config.toml"), r#"rules = ["./rules/proj.json"]"#);
        let resolved = resolve_config(&dir.join("config.toml").to_string_lossy()).unwrap();

        let fixtures = dir.join("rules/baseline/fixtures");
        let ast_dir = dir.join("rules/baseline/ast");
        write_temp_file(
            &fixtures.join("src/project-invalid.data"),
            "FORBIDDEN_TOKEN\n",
        );
        write_temp_file(&fixtures.join("src/project-valid.data"), "clean\n");
        write_temp_file(&fixtures.join("expectations.json"), &serde_json::json!({
            "version":1,
            "cases":{
                "invalid":{"file":"rules/baseline/fixtures/src/project-invalid.data","expected":[{"id":"proj-selftest","engine":"regex","line":1}]},
                "valid":{"file":"rules/baseline/fixtures/src/project-valid.data","expected":[]}
            },
            "rules":{"proj-selftest":{"positive":"invalid","negative":"valid"}}
        }).to_string());

        ResolvedConfig {
            external_adapters: Default::default(),
            ast_enabled: true,
            ast_binary: None,
            project_rule_ids: resolved.project_rule_ids,
            project_ast_dirs: Default::default(),
            repo_root: dir.to_string_lossy().into_owned(),
            config_dir: resolved.config_dir,
            roots: vec![],
            roots_rel: vec![],
            exts: resolved.exts,
            skip_dirs: resolved.skip_dirs,
            patterns: resolved.patterns,
            ast_rule_dirs: vec![ast_dir.to_string_lossy().into_owned()],
            checkers: resolved.checkers,
            ast_disable: resolved.ast_disable,
            baseline_path: resolved.baseline_path,
            suppressions_path: resolved.suppressions_path,
            fixtures_dirs: vec![fixtures.to_string_lossy().into_owned()],
            checker_concurrency: resolved.checker_concurrency,
            gate: resolved.gate,
            ux_ast_severity: resolved.ux_ast_severity,
            ux_ast_all: resolved.ux_ast_all,
            source_views: vec![],
        }
    }

    const PROJ_SELFTEST_JSON: &str = r#"{"proj":[{"id":"proj-selftest","severity":"high","pattern":"FORBIDDEN_TOKEN","resolution":"remove it","canary":"contains FORBIDDEN_TOKEN here","negativeCanary":["clean"]}]}"#;

    #[test]
    fn project_pack_canary_exercised_by_self_test() {
        if !ast_grep_available() {
            eprintln!("SKIP project_pack_canary_exercised_by_self_test: ast-grep not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let config = build_project_pack_selftest_config(dir.path(), PROJ_SELFTEST_JSON);
        assert!(
            config.patterns.iter().any(|p| p.id == "proj-selftest"),
            "project pattern must flow through resolve into config.patterns"
        );
        assert_eq!(
            run_self_test(&config),
            0,
            "matching project canary must pass self-test"
        );
    }

    #[test]
    fn project_pack_broken_canary_fails_self_test() {
        if !ast_grep_available() {
            eprintln!("SKIP project_pack_broken_canary_fails_self_test: ast-grep not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let proj_json = r#"{"proj":[{"id":"proj-selftest","severity":"high","pattern":"FORBIDDEN_TOKEN","resolution":"remove it","canary":"this is clean text","negativeCanary":["clean"]}]}"#;
        let config = build_project_pack_selftest_config(dir.path(), proj_json);
        assert!(
            config.patterns.iter().any(|p| p.id == "proj-selftest"),
            "project pattern must flow through resolve into config.patterns"
        );
        assert_eq!(
            run_self_test(&config),
            1,
            "only the project canary should fail; ancillary phases stay green"
        );
    }

    #[test]
    fn broken_canary_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_string_lossy().into_owned();
        fs::create_dir_all(tmp.path()).unwrap();
        let config = ResolvedConfig {
            repo_root: root.clone(),
            config_dir: root.clone(),
            roots: vec![root.clone()],
            roots_rel: vec![".".to_string()],
            exts: HashSet::new(),
            skip_dirs: HashSet::new(),
            patterns: vec![Pattern {
                id: "broken-canary".into(),
                severity: "high".into(),
                pattern: r"definitely-wont-match-anything-xyz".into(),
                resolution: "fix".into(),
                title: None,
                description: None,
                category: None,
                flags: None,
                canary: Some("this-should-match-but-wont".into()),
                negative_canary: None,
                include_globs: None,
                exclude_globs: None,
                min_files: None,
                scan_test_files: None,
            }],
            ast_rule_dirs: vec![],
            checkers: BTreeMap::new(),
            external_adapters: Default::default(),
            ast_enabled: true,
            ast_binary: None,
            project_rule_ids: Default::default(),
            project_ast_dirs: Default::default(),
            ast_disable: HashSet::new(),
            baseline_path: String::new(),
            suppressions_path: String::new(),
            fixtures_dirs: vec![root],
            checker_concurrency: 3,
            gate: GateAllow {
                file: HashSet::new(),
                staged: HashSet::new(),
            },
            ux_ast_severity: BTreeMap::new(),
            ux_ast_all: HashSet::new(),
            source_views: vec![],
        };
        let code = run_self_test(&config);
        assert_eq!(code, 1, "broken canary must fail self-test");
    }
}
