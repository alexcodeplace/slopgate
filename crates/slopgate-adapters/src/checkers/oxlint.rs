//! oxlint adapter. The rules come from the configuration of the project, not from oxlint's
//! own files, so that a check cannot be weakened beside the reviewed configuration.
//!
//! An edit is read without types, because loading a project costs more than an edit may take.
//! A commit reads its files with types, unless the project leaves types to the repository. A
//! scan of the repository reads every source file below the roots with types, because a
//! changed type breaks files that did not change (ADR 0014).

use crate::checkers::index::{CheckerRunOpts, CheckerRunResult, DetectResult};
use crate::checkers::shared::{local_bin, run_tool_with_variables, source_line, truncate_chars};
use serde_json::{json, Map, Value};
use slopgate_core::config::ResolvedConfig;
use slopgate_core::enumerate::is_test_file;
use slopgate_core::process::MAX_FILE_ARGUMENT_BYTES;
use slopgate_core::report::Violation;
use slopgate_core::severity::{CRITICAL, HIGH, INFO, LOW, MEDIUM};
use slopgate_core::temp::with_temp_dir;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::Path;

/// Files that belong to JavaScript and TypeScript alone. oxlint also reads the scripts of
/// component files, but not the expressions in their markup.
const EXTENSIONS: &[&str] = &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];

/// The name under which a comment that switches oxlint off is reported.
const DISABLE_COMMENT: &str = "disable-comment";

/// Older versions drop what their rules with types found when ignore files are off, and still
/// count these rules as run.
const OLDEST_VERSION: (u64, u64) = (1, 76);

/// oxlint takes a file with one of these in its name for generated code and skips it, even
/// when it is named on the command line. It has no option to read such a file.
const MINIFIED: &[&str] = &[".min.", "-min.", "_min."];

/// Shipped structural rules that say the same as a rule of oxlint. Only a finding on the same
/// line is a duplicate. No structural rule guesses what needs types, so the silence of oxlint
/// withdraws nothing, and an edit reports nothing that the commit takes back.
const SAME: &[(&str, &[&str])] = &[
    (
        "no-explicit-any",
        &[
            "as-any-cast",
            "array-any-generic",
            "promise-any-generic",
            "record-string-any-generic",
            "explicit-any-annotation",
        ],
    ),
    ("ban-ts-comment", &["ts-suppress-added"]),
    ("no-non-null-assertion", &["non-null-assertion"]),
    ("no-unsafe-type-assertion", &["as-any-cast"]),
    ("no-misused-promises", &["for-each-async"]),
    ("no-console", &["console-call"]),
    ("no-eval", &["eval-dynamic-code"]),
    ("no-new-func", &["eval-dynamic-code"]),
    ("no-implied-eval", &["eval-dynamic-code"]),
    (
        "no-empty",
        &["empty-catch-block-ts", "empty-catch-block-tsx"],
    ),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OxlintFinding {
    /// The name without its plugin. Reports and configurations spell the plugin differently.
    pub rule: String,
    pub severity: String,
    pub file: String,
    pub line: u32,
    pub message: String,
}

/// Reads one report: what the rules found, and what kept oxlint from checking everything.
/// A message without a rule, such as a syntax error, is of the second kind.
pub fn parse_oxlint_output(report: &Value) -> (Vec<OxlintFinding>, Vec<String>) {
    let Some(diagnostics) = report.get("diagnostics").and_then(Value::as_array) else {
        return (vec![], vec!["the report has no diagnostics".into()]);
    };
    let mut findings = Vec::new();
    let mut errors = Vec::new();
    for diagnostic in diagnostics {
        match parse_diagnostic(diagnostic) {
            Ok(finding) => findings.push(finding),
            Err(error) => errors.push(error),
        }
    }
    (findings, errors)
}

fn parse_diagnostic(diagnostic: &Value) -> Result<OxlintFinding, String> {
    let text = |key: &str| diagnostic.get(key).and_then(Value::as_str);
    let message = text("message").ok_or("a diagnostic has no message")?;
    let file = text("filename")
        .filter(|file| !file.is_empty())
        .ok_or_else(|| format!("a diagnostic names no file: {message}"))?
        .replace('\\', "/");
    let line = diagnostic
        .pointer("/labels/0/span/line")
        .and_then(Value::as_u64)
        .and_then(|line| u32::try_from(line).ok())
        .filter(|line| *line > 0)
        .ok_or_else(|| format!("a diagnostic names no line in {file}: {message}"))?;
    let rule = text("code")
        .and_then(|code| code.split_once('(')?.1.strip_suffix(')'))
        .ok_or_else(|| format!("cannot check {file}:{line}: {message}"))?;
    let severity = match text("severity") {
        Some("error") => "high",
        Some("warning" | "advice") => "medium",
        other => return Err(format!("unknown severity {other:?} in {file}:{line}")),
    };
    let message = match text("help") {
        Some(help) => format!("{message} {help}"),
        None => message.to_string(),
    };
    Ok(OxlintFinding {
        rule: rule.to_string(),
        severity: severity.to_string(),
        file,
        line,
        message,
    })
}

fn bare_name(rule: &str) -> &str {
    rule.rsplit('/').next().unwrap_or(rule)
}

fn is_on(setting: &Value) -> bool {
    let level = setting.get(0).unwrap_or(setting);
    level != "off" && level != "allow" && level != 0
}

/// The configured rules that are on, by their name without the plugin.
fn enabled_rules(cfg: &Value) -> Result<HashMap<&str, &str>, String> {
    let rules = cfg
        .get("rules")
        .and_then(Value::as_object)
        .ok_or("oxlint needs its rules in [checkers.oxlint.rules]")?;
    let mut enabled = HashMap::new();
    for (rule, _) in rules.iter().filter(|(_, setting)| is_on(setting)) {
        if let Some(other) = enabled.insert(bare_name(rule), rule.as_str()) {
            return Err(format!("the rules {other:?} and {rule:?} have one name"));
        }
    }
    if enabled.is_empty() {
        return Err("[checkers.oxlint.rules] switches no rule on".into());
    }
    Ok(enabled)
}

/// Whether a commit leaves types to the scan of the repository.
fn commit_waits(cfg: &Value) -> Result<bool, String> {
    match cfg.get("types").map(Value::as_str) {
        None | Some(Some("commit")) => Ok(false),
        Some(Some("repository")) => Ok(true),
        _ => Err("types in [checkers.oxlint] is \"commit\" or \"repository\"".into()),
    }
}

fn tool_configuration(cfg: &Value) -> Value {
    let rules = cfg.get("rules").cloned().unwrap_or(Value::Null);
    let plugins: BTreeSet<&str> = rules
        .as_object()
        .into_iter()
        .flat_map(Map::keys)
        .filter_map(|rule| rule.rsplit_once('/'))
        .map(|(plugin, _)| plugin)
        .filter(|plugin| *plugin != "eslint")
        .collect();
    json!({
        "plugins": plugins,
        "categories": { "correctness": "off" },
        "options": { "respectEslintDisableDirectives": false },
        "rules": rules,
    })
}

/// The version of the installed package. Asking oxlint itself would start Node once more.
fn installed_version(repo: &Path) -> Option<(u64, u64)> {
    let package = fs::read_to_string(repo.join("node_modules/oxlint/package.json")).ok()?;
    let package: Value = serde_json::from_str(&package).ok()?;
    let mut parts = package.get("version")?.as_str()?.split('.');
    Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
}

/// The lines whose comment switches oxlint off. An option keeps it from obeying
/// `eslint-disable`. For `oxlint-disable` there is none, so the comment is a finding.
fn disabled_at(source: &str) -> Vec<u32> {
    source
        .match_indices("oxlint-disable")
        .map(|(at, _)| &source[..at])
        .filter(|before| {
            let before = before.trim_end();
            before.ends_with("//") || before.ends_with("/*")
        })
        .map(|before| before.matches('\n').count() as u32 + 1)
        .collect()
}

pub fn detect(config: &ResolvedConfig, cfg: &Value) -> DetectResult {
    let repo = Path::new(&config.repo_root);
    let reason = if local_bin(repo, "oxlint").is_none() {
        Some("no local oxlint binary; add oxlint to the project".to_string())
    } else if installed_version(repo) < Some(OLDEST_VERSION) {
        Some("needs oxlint 1.76 or newer; older versions can be silent about what they found with types".to_string())
    } else {
        enabled_rules(cfg).and(commit_waits(cfg)).err()
    };
    DetectResult {
        available: reason.is_none(),
        reason,
    }
}

fn reads(file: &str) -> bool {
    EXTENSIONS.iter().any(|extension| file.ends_with(extension)) && !is_test_file(file)
}

fn is_minified(file: &str) -> bool {
    let name = file.rsplit('/').next().unwrap_or(file);
    MINIFIED.iter().any(|part| name.contains(part))
}

pub fn run(config: &ResolvedConfig, cfg: &Value, opts: CheckerRunOpts<'_>) -> CheckerRunResult {
    check(config, cfg, opts).unwrap_or_else(|error| CheckerRunResult {
        errors: vec![error],
        ..Default::default()
    })
}

fn check(
    config: &ResolvedConfig,
    cfg: &Value,
    opts: CheckerRunOpts<'_>,
) -> Result<CheckerRunResult, String> {
    let repo = Path::new(&config.repo_root);
    let binary = local_bin(repo, "oxlint")
        .ok_or("configured checker executable disappeared before execution")?;
    let enabled = enabled_rules(cfg)?;
    let commit_waits = commit_waits(cfg)?;
    let types_wait = opts.fast || (commit_waits && opts.mode != "full");
    let with_types = !types_wait && local_bin(repo, "tsgolint").is_some();
    let mut files = opts.files.unwrap_or_default().to_vec();
    files.retain(|file| reads(file));
    let named = files.len();
    files.retain(|file| !is_minified(file));
    let mut warnings = Vec::new();
    if files.len() < named {
        warnings.push(format!(
            "{} file(s) not checked, because oxlint skips names with .min., -min. or _min.",
            named - files.len()
        ));
    }
    if files.is_empty() {
        warnings.push("no file for oxlint among the sources".into());
        return Ok(CheckerRunResult {
            warnings,
            ..Default::default()
        });
    }
    let default_timeout = if opts.fast { 10 } else { 90 };
    let timeout = cfg
        .get("timeout")
        .and_then(Value::as_u64)
        .unwrap_or(default_timeout)
        .saturating_mul(1000);
    let reports = with_temp_dir("slopgate-oxlint-", |directory| {
        let path = directory.join("oxlintrc.json");
        fs::write(&path, tool_configuration(cfg).to_string()).map_err(|e| e.to_string())?;
        let path = path.to_str().ok_or("temporary path is not UTF-8")?;
        batches(&files)
            .into_iter()
            .map(|batch| {
                let limit = config.checker_concurrency.to_string();
                let threads = format!("--threads={limit}");
                let mut args = vec!["-c", path, "--format=json", &threads];
                args.extend(["--no-ignore", "--disable-nested-config"]);
                if with_types {
                    args.push("--type-aware");
                }
                args.push("--");
                args.extend(batch.iter().map(String::as_str));
                // oxlint-tsgolint has no option for its threads, but it is a Go program.
                let variables = [("GOMAXPROCS", limit.as_str())];
                let output =
                    run_tool_with_variables(&binary, &args, Some(repo), Some(timeout), &variables);
                if !output.ok {
                    let error = output.error.unwrap_or_else(|| "did not start".into());
                    return Err(if error.contains("output exceeds") {
                        format!("{error}; oxlint has more to report than fits, so nothing it found is shown; read it in parts, with fewer rules or fewer roots at a time")
                    } else {
                        error
                    });
                }
                // oxlint explains a wrong configuration or a missing tool in plain text.
                let report: Value = serde_json::from_str(&output.stdout).map_err(|_| {
                    let said = format!("{} {}", output.stdout.trim(), output.stderr.trim());
                    format!("no report: {}", truncate_chars(said.trim(), 600))
                })?;
                let count = |key: &str| report.get(key).and_then(Value::as_u64);
                if !matches!(output.status, Some(0 | 1)) {
                    return Err(format!("unexpected exit {:?}", output.status));
                }
                if count("number_of_files") != Some(batch.len() as u64) {
                    return Err(format!(
                        "read {:?} of {} files",
                        count("number_of_files"),
                        batch.len()
                    ));
                }
                let rules = count("number_of_rules").ok_or("the report counts no rules")?;
                Ok((parse_oxlint_output(&report), rules as usize))
            })
            .collect::<Result<Vec<_>, String>>()
    })
    .map_err(|error| format!("temporary workspace: {error}"))??;

    // What oxlint did find stays valid when it could not check everything.
    let mut result = CheckerRunResult {
        warnings,
        ..Default::default()
    };
    // A rule that needs types is left out without a word when there are none.
    let ran = reports.iter().map(|(_, rules)| *rules).min().unwrap_or(0);
    if ran < enabled.len() {
        let missing = enabled.len() - ran;
        if types_wait {
            let scan = if commit_waits {
                "repository scan of the commit tier"
            } else {
                "commit tier"
            };
            result.warnings.push(format!(
                "{missing} of {} rules need types and run in the {scan}",
                enabled.len()
            ));
        } else {
            result.errors.push(format!(
                "{missing} of {} rules did not run; rules that need types need oxlint-tsgolint in the project",
                enabled.len()
            ));
        }
    }
    let known: HashSet<&str> = files.iter().map(String::as_str).collect();
    let mut seen = HashSet::new();
    let mut findings = Vec::new();
    for ((found, errors), _) in reports {
        findings.extend(found);
        result.errors.extend(errors);
    }
    for finding in findings {
        let place = format!("{}:{}", finding.file, finding.line);
        let Some(rule) = enabled.get(finding.rule.as_str()) else {
            let error = format!("cannot check {place}: {}", finding.message);
            result.errors.push(error);
            continue;
        };
        if !known.contains(finding.file.as_str()) {
            let error = format!("reported {place}, which it was not given");
            result.errors.push(error);
            continue;
        }
        // Like a structural rule, a rule is reported once for a line.
        if !seen.insert((place, finding.rule.clone())) {
            continue;
        }
        result.violations.push(violation(repo, rule, finding));
    }
    for file in &files {
        let source = match fs::read_to_string(repo.join(file)) {
            Ok(source) => source,
            Err(error) => {
                result.errors.push(format!("cannot read {file}: {error}"));
                continue;
            }
        };
        for line in disabled_at(&source) {
            let finding = OxlintFinding {
                rule: DISABLE_COMMENT.into(),
                severity: "high".into(),
                file: file.clone(),
                line,
                message: "Remove the comment and fix what it hides.".into(),
            };
            result
                .violations
                .push(violation(repo, DISABLE_COMMENT, finding));
        }
    }
    Ok(result)
}

fn violation(repo: &Path, rule: &str, finding: OxlintFinding) -> Violation {
    let line = source_line(repo, &finding.file, finding.line);
    Violation {
        id: format!("oxlint/{rule}"),
        severity: finding.severity,
        category: "convention".into(),
        text: truncate_chars(line.trim(), 90),
        full_line: line,
        file: finding.file,
        line: finding.line,
        resolution: finding.message,
        engine: "checker:oxlint".into(),
    }
}

fn batches(files: &[String]) -> Vec<&[String]> {
    let mut batches = Vec::new();
    let mut start = 0;
    let mut bytes = 0;
    for (index, file) in files.iter().enumerate() {
        if index > start && bytes + file.len() + 1 > MAX_FILE_ARGUMENT_BYTES {
            batches.push(&files[start..index]);
            start = index;
            bytes = 0;
        }
        bytes += file.len() + 1;
    }
    batches.push(&files[start..]);
    batches
}

/// A smaller number is more severe.
fn rank(severity: &str) -> usize {
    [CRITICAL, HIGH, MEDIUM, LOW, INFO]
        .iter()
        .position(|known| *known == severity)
        .unwrap_or(usize::MAX)
}

/// Leaves out the structural findings that oxlint reports as well. One that is more severe
/// stays, because the gate may block for it and not for the finding of oxlint.
pub fn keep_shared(own: &[Violation], mut shared: Vec<Violation>) -> Vec<Violation> {
    let reported: HashMap<(&str, u32, &str), usize> = own
        .iter()
        .map(|finding| {
            let place = (&*finding.file, finding.line, bare_name(&finding.id));
            (place, rank(&finding.severity))
        })
        .collect();
    shared.retain(|finding| {
        !SAME
            .iter()
            .filter(|(_, ids)| ids.contains(&finding.id.as_str()))
            .filter_map(|(rule, _)| reported.get(&(finding.file.as_str(), finding.line, *rule)))
            .any(|own| *own <= rank(&finding.severity))
    });
    shared
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::checkers::shared::run_tool;

    #[test]
    fn a_report_names_what_was_found_and_what_was_not_checked() {
        let diagnostic = |change: &str, value: Value| {
            let mut diagnostic = json!({
                "message": "No.", "code": "typescript(no-explicit-any)", "severity": "error",
                "filename": "src\\a.x", "labels": [{ "span": { "line": 3 } }]
            });
            diagnostic[change] = value;
            parse_oxlint_output(&json!({ "diagnostics": [diagnostic] }))
        };
        let (found, errors) = diagnostic("help", json!("Do this."));
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            found,
            [OxlintFinding {
                rule: "no-explicit-any".into(),
                severity: "high".into(),
                file: "src/a.x".into(),
                line: 3,
                message: "No. Do this.".into(),
            }]
        );
        let (warning, _) = diagnostic("severity", json!("warning"));
        assert_eq!(warning[0].severity, "medium");
        for (key, value) in [
            ("code", Value::Null),
            ("filename", json!("")),
            ("labels", json!([])),
            ("severity", json!("fatal")),
            ("message", Value::Null),
        ] {
            let (found, errors) = diagnostic(key, value);
            assert_eq!((found.len(), errors.len()), (0, 1), "{key}");
        }
        assert_eq!(parse_oxlint_output(&json!({})).1.len(), 1);
        let (found, errors) = parse_oxlint_output(&json!({ "diagnostics": [
            { "message": "Unexpected token", "severity": "error", "filename": "a.x",
              "labels": [{ "span": { "line": 1 } }] },
            { "message": "No.", "code": "eslint(no-console)", "severity": "error",
              "filename": "b.x", "labels": [{ "span": { "line": 2 } }] },
        ]}));
        assert_eq!((found.len(), found[0].line), (1, 2));
        assert_eq!(errors, ["cannot check a.x:1: Unexpected token"]);
    }

    #[test]
    fn the_configuration_of_the_project_is_the_whole_configuration() {
        let cfg = json!({ "rules": {
            "no-console": "error",
            "eslint/no-eval": ["error", {}],
            "typescript/no-explicit-any": "warn",
            "import/no-cycle": "off",
        }});
        let enabled = enabled_rules(&cfg).unwrap();
        assert_eq!(enabled.len(), 3);
        assert_eq!(enabled["no-eval"], "eslint/no-eval");
        let written = tool_configuration(&cfg);
        assert_eq!(written["plugins"], json!(["import", "typescript"]));
        assert_eq!(written["categories"], json!({ "correctness": "off" }));
        assert_eq!(
            written["options"],
            json!({ "respectEslintDisableDirectives": false })
        );
        assert_eq!(written["rules"], cfg["rules"]);
        for wrong in [
            json!({}),
            json!({ "rules": {} }),
            json!({ "rules": { "a": "off", "b": 0, "c": ["off"] } }),
            json!({ "rules": { "a/x": "error", "b/x": "error" } }),
        ] {
            assert!(enabled_rules(&wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn files_are_split_only_when_their_names_do_not_fit() {
        let files: Vec<String> = (0..10).map(|n| format!("{n}.ts")).collect();
        assert_eq!(batches(&files).len(), 1);
        let long: Vec<String> = (0..5)
            .map(|_| "x".repeat(MAX_FILE_ARGUMENT_BYTES / 2 - 1))
            .collect();
        let split = batches(&long);
        assert_eq!(
            split.iter().map(|batch| batch.len()).collect::<Vec<_>>(),
            [2, 2, 1]
        );
    }

    #[test]
    fn a_comment_that_switches_oxlint_off_is_found_and_a_mention_is_not() {
        for (source, lines) in [
            ("a();\n// oxlint-disable-next-line no-console\n", vec![2]),
            ("/* oxlint-disable */", vec![1]),
            ("a(); /*\n   oxlint-disable no-console */\n", vec![2]),
            (
                "a(); // oxlint-disable-line\n//oxlint-disable\n",
                vec![1, 2],
            ),
            ("// never write oxlint-disable here", vec![]),
            ("const text = \"oxlint-disable\";", vec![]),
            ("/* eslint-disable */", vec![]),
        ] {
            assert_eq!(disabled_at(source), lines, "{source:?}");
        }
    }

    /// Checks one file with a stand-in for oxlint that writes down its arguments and then
    /// answers with `report`, and returns the result beside whether types were asked for.
    #[cfg(unix)]
    fn answer(types: &str, mode: &str, fast: bool, report: &str) -> (CheckerRunResult, bool) {
        let dir = tempfile::TempDir::new().unwrap();
        let repo = dir.path();
        let bin = repo.join("node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("tsgolint"), "").unwrap();
        fs::write(repo.join("a.ts"), "let a: any;\n").unwrap();
        // A file that this process wrote is busy while another test starts a process.
        let script = format!("#!/bin/sh\necho \"$*\" >arguments\n{report}\n");
        let install = "printf %s \"$1\" >oxlint && chmod +x oxlint";
        let written = run_tool(
            Path::new("sh"),
            &["-c", install, "sh", &script],
            Some(&bin),
            None,
        );
        assert_eq!(written.status, Some(0), "{written:?}");
        let text = format!(
            "roots = []\n[checkers.oxlint]\n{types}\n[checkers.oxlint.rules]\n\
             \"typescript/no-explicit-any\" = \"error\"\n\
             \"typescript/no-floating-promises\" = \"error\"\n"
        );
        let config =
            slopgate_core::config::resolve_config_text_at(&text, &repo.join(".slopgate"), repo)
                .unwrap();
        let opts = CheckerRunOpts {
            files: Some(&["a.ts".into()]),
            mode,
            fast,
        };
        let result = run(&config, &config.checkers["oxlint"], opts);
        let arguments = fs::read_to_string(repo.join("arguments")).unwrap_or_default();
        (result, arguments.contains("--type-aware"))
    }

    #[cfg(unix)]
    #[test]
    fn a_project_chooses_whether_a_commit_reads_types() {
        let report = r#"case "$*" in *--type-aware*) rules=2 ;; *) rules=1 ;; esac
echo "{\"diagnostics\":[],\"number_of_files\":1,\"number_of_rules\":$rules}""#;
        let commit = "1 of 2 rules need types and run in the commit tier";
        let repository =
            "1 of 2 rules need types and run in the repository scan of the commit tier";
        for (types, mode, fast, waiting) in [
            ("", "file", true, Some(commit)),
            ("", "staged", false, None),
            ("types = \"commit\"", "staged", false, None),
            ("types = \"repository\"", "file", true, Some(repository)),
            ("types = \"repository\"", "file", false, Some(repository)),
            ("types = \"repository\"", "staged", false, Some(repository)),
            ("types = \"repository\"", "full", false, None),
        ] {
            let (result, typed) = answer(types, mode, fast, report);
            assert_eq!(result.errors, [""; 0], "{types} {mode}");
            assert_eq!(result.warnings, Vec::from_iter(waiting), "{types} {mode}");
            assert_eq!(typed, waiting.is_none(), "{types} {mode}");
        }
        for wrong in ["types = \"never\"", "types = false"] {
            let (result, _) = answer(wrong, "staged", false, report);
            assert!(result.errors[0].contains("\"repository\""), "{result:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_report_that_does_not_fit_says_how_to_read_it() {
        let report = "head -c 9000000 /dev/zero | tr '\\0' ' '";
        let (result, _) = answer("", "full", false, report);
        assert!(result.violations.is_empty(), "{result:?}");
        let [error] = result.errors.as_slice() else {
            panic!("{:?}", result.errors);
        };
        for said in ["output exceeds", "nothing it found is shown", "fewer rules"] {
            assert!(error.contains(said), "{error}");
        }
    }

    #[test]
    fn a_structural_finding_gives_way_only_to_the_same_finding() {
        let finding = |id: &str, line: u32| Violation {
            id: id.into(),
            severity: "high".into(),
            category: "convention".into(),
            file: "a.ts".into(),
            line,
            full_line: String::new(),
            text: String::new(),
            resolution: String::new(),
            engine: "ast".into(),
        };
        let own = [
            finding("oxlint/typescript/no-explicit-any", 2),
            finding("oxlint/typescript/no-misused-promises", 4),
        ];
        let shared = vec![
            finding("as-any-cast", 2),
            finding("as-any-cast", 3),
            finding("console-call", 2),
            finding("for-each-async", 4),
            finding("for-each-async", 5),
        ];
        let kept: Vec<(String, u32)> = keep_shared(&own, shared)
            .into_iter()
            .map(|finding| (finding.id, finding.line))
            .collect();
        let place = |id: &str, line: u32| (id.to_string(), line);
        assert_eq!(
            kept,
            [
                place("as-any-cast", 3),
                place("console-call", 2),
                place("for-each-async", 5),
            ]
        );
    }

    #[test]
    fn a_more_severe_structural_finding_stays() {
        let finding = |id: &str, severity: &str| Violation {
            id: id.into(),
            severity: severity.into(),
            category: "convention".into(),
            file: "a.ts".into(),
            line: 1,
            full_line: String::new(),
            text: String::new(),
            resolution: String::new(),
            engine: "ast".into(),
        };
        for (own, shared, stays) in [
            ("medium", "high", true),
            ("high", "critical", true),
            ("high", "high", false),
            ("high", "medium", false),
        ] {
            let own = [finding("oxlint/no-eval", own)];
            let kept = keep_shared(&own, vec![finding("eval-dynamic-code", shared)]);
            assert_eq!(!kept.is_empty(), stays, "{own:?} {shared}");
        }
    }

    #[test]
    fn names_that_oxlint_skips_are_known() {
        for file in ["a/x.min.js", "x-min.ts", "x_min.mjs", "a.min.b.ts"] {
            assert!(is_minified(file), "{file}");
        }
        for file in [
            "min.ts",
            "admin.ts",
            "x-min-y.ts",
            "X.MIN.js",
            "a.min.d/x.ts",
        ] {
            assert!(!is_minified(file), "{file}");
        }
    }
}
