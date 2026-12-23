//! Behavioral oracles for performance-only changes; no weaker scan policies.
use super::*;

#[test]
fn literal_prefilters_equal_the_original_regex_search() {
    let literals = [
        "literal",
        "[a-z]+",
        "a.b",
        "\\",
        "line\nbreak",
        "中文",
        "kelvin",
        "ß",
    ];
    let haystacks = [
        "",
        "literal",
        "a literal suffix",
        "[a-z]+",
        "a.b",
        "aXb",
        "\\",
        "line\nbreak",
        "中文",
        "KELVIN",
        "KELVIN",
        "kelvin",
        "SS",
        "ẞ",
        "ß",
    ];
    for value in literals {
        for casei in [false, true] {
            let original = regex::RegexBuilder::new(&regex::escape(value))
                .case_insensitive(casei)
                .build()
                .unwrap();
            let optimized = NecessaryClause::new(vec![(value.to_owned(), casei)]).unwrap();
            for text in haystacks {
                assert_eq!(
                    optimized.is_match(text),
                    original.is_match(text),
                    "literal={value:?}, casei={casei}, text={text:?}"
                );
            }
        }
    }
}

#[test]
fn optimized_matchers_preserve_all_shipped_canaries() {
    let mut patterns: Vec<Pattern> = crate::rules::packs::baseline_packs()
        .into_values()
        .flatten()
        .collect();
    patterns.extend(crate::rules::packs::stack_packs().into_values().flatten());
    patterns.extend(
        crate::rules::packs::ux_packs()
            .into_values()
            .flat_map(|pack| pack.regex),
    );
    for pattern in patterns {
        let flags = pattern.flags.as_deref().unwrap_or("");
        let original = compile_line_regex(&pattern.pattern, flags).unwrap();
        let optimized = compile_matcher(&pattern.pattern, flags).unwrap();
        for text in pattern
            .canary
            .iter()
            .chain(pattern.negative_canary.iter().flatten())
        {
            for line in text.split('\n') {
                assert_eq!(
                    optimized.is_match(line).unwrap(),
                    original.is_match(line).unwrap(),
                    "rule={}, line={line:?}",
                    pattern.id
                );
            }
        }
    }
}

#[test]
fn optimized_matcher_retains_backtracking_failure() {
    let matcher = compile_matcher(r"^(a+)+(?<=a)b", "").unwrap();
    let text = format!("{}!", "a".repeat(512));
    assert!(matcher.is_match(&text).unwrap_err().contains("work limit"));
}

#[test]
fn literal_proofs_preserve_scoped_flags_and_optional_branches() {
    for (pattern, flags, positive, negative) in [
        (r"kelvin(?=!)", "i", "KELVIN!", "kelvin?"),
        (r"(?i:foo)(?=BAR)", "", "FoOBAR", "FoObar"),
        (r"(?:optional)?value(?=!)", "", "value!", "value?"),
        (r"(?:foo|bar)(?=!)", "", "bar!", "baz!"),
        (r"(?<=prefix_)value", "", "prefix_value", "value"),
        (r"(foo|bar)\1", "", "barbar", "foobar"),
    ] {
        let matcher = compile_matcher(pattern, flags).unwrap();
        assert!(matcher.is_match(positive).unwrap(), "{pattern}");
        assert!(!matcher.is_match(negative).unwrap(), "{pattern}");
    }
}

#[test]
fn file_prefilter_has_no_false_negatives_for_shipped_canaries() {
    let mut patterns: Vec<Pattern> = crate::rules::packs::baseline_packs()
        .into_values()
        .flatten()
        .collect();
    patterns.extend(crate::rules::packs::stack_packs().into_values().flatten());
    patterns.extend(
        crate::rules::packs::ux_packs()
            .into_values()
            .flat_map(|pack| pack.regex),
    );
    for pattern in patterns {
        let matcher =
            compile_matcher(&pattern.pattern, pattern.flags.as_deref().unwrap_or("")).unwrap();
        for text in pattern
            .canary
            .iter()
            .chain(pattern.negative_canary.iter().flatten())
        {
            let contents = format!(
                "{}\n{text}\n{}",
                "padding\n".repeat(12),
                "padding\n".repeat(12)
            );
            if contents
                .split('\n')
                .any(|line| matcher.is_match(line).unwrap())
            {
                assert!(
                    matcher.may_match_file(&contents),
                    "rule={}, text={text:?}",
                    pattern.id
                );
            }
        }
    }
}

fn scan_bytes(pattern: &str, contents: &[u8]) -> Result<Vec<Violation>, Vec<String>> {
    let dir = tempfile::TempDir::new().unwrap();
    std::fs::write(dir.path().join("input.ts"), contents).unwrap();
    let mut config = crate::config::resolve_config_str("astEnabled=false").unwrap();
    config.repo_root = dir.path().to_string_lossy().into_owned();
    config.patterns.push(
        serde_json::from_value(serde_json::json!({
            "id": "probe", "severity": "high", "resolution": "fixture", "pattern": pattern
        }))
        .unwrap(),
    );
    scan_regex_checked(&config, &["input.ts".into()], false)
}

#[test]
fn file_prefilter_cannot_skip_input_validation() {
    let pattern = r"needle(?=!)";
    assert!(scan_bytes(pattern, &[0xff])
        .unwrap_err()
        .iter()
        .any(|error| error.contains("utf-8")));
    let long_line = "x".repeat(MAX_LINE_BYTES + 1);
    assert!(scan_bytes(pattern, long_line.as_bytes())
        .unwrap_err()
        .iter()
        .any(|error| error.contains("line exceeds")));
    let long_file = "x\n".repeat(MAX_SOURCE_BYTES as usize / 2 + 1);
    assert!(scan_bytes(pattern, long_file.as_bytes())
        .unwrap_err()
        .iter()
        .any(|error| error.contains("source exceeds")));
}

#[test]
fn file_prefilter_preserves_line_scoping_and_error_propagation() {
    let padding = "padding\n".repeat(12);
    let split = format!("{padding}needle\n!\n");
    assert!(scan_bytes(r"needle(?=!)", split.as_bytes())
        .unwrap()
        .is_empty());
    let joined = format!("{padding}needle!\n");
    let findings = scan_bytes(r"needle(?=!)", joined.as_bytes()).unwrap();
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].line, 13);
    assert_eq!(findings[0].full_line, "needle!");
    let failing = format!("{padding}BEGIN{}!\n", "a".repeat(512));
    assert!(scan_bytes(r"BEGIN(a+)+(?<=a)b", failing.as_bytes())
        .unwrap_err()
        .iter()
        .any(|error| error.contains("work limit")));
}

#[test]
fn linear_file_prefilter_preserves_anchors_flags_and_optional_literals() {
    let expressions = [
        r"^needle$",
        r"\Aneedle\z",
        r"(?i:needle)",
        r"(?:foo|needle)",
        r"(?:needle)?",
        r"(?:needle){0,2}",
        r"(?:needle){1,2}",
        r"^$",
        r"(?i:foo)(?-i:BAR)",
        r"(?x)needle # ignored comment",
        r"\bneedle\b",
        r"n[eE]edle",
        r"\x6e\u{65}edle",
        r"\p{L}+",
        r"line\nbreak",
    ];
    let contents = [
        "padding\nneedle\npadding\n",
        "padding\nnEEdLe\n",
        "padding\nFOOBAR\n",
        "padding\nFoobar\n",
        "padding\nKELVIN\n",
        "padding\n中文\n",
        "padding\n",
        "line\nbreak\n",
        "padding\nneedleneedle\n",
        "",
        "nothing",
    ];
    for expression in expressions {
        for flags in ["", "i", "m", "s", "u", "im"] {
            let matcher = compile_matcher(expression, flags).unwrap();
            // V1 uses the linear engine for these patterns. fancy-regex differs
            // for global case folding combined with scoped flag removal, so it
            // is not an oracle for the original scanner's linear branch.
            let Matcher::Linear {
                regex: original, ..
            } = &matcher
            else {
                panic!("fixture must use the original linear engine: {expression}");
            };
            for text in contents {
                let matched = text.split('\n').any(|line| original.is_match(line));
                if matched {
                    assert!(
                        matcher.may_match_file(text),
                        "expression={expression}, flags={flags}, text={text:?}"
                    );
                }
            }
        }
    }
    let text = format!("{}needle\n", "padding\n".repeat(4096));
    for expression in [r"^needle$", r"\Aneedle\z"] {
        let findings = scan_bytes(expression, text.as_bytes()).unwrap();
        assert_eq!(findings.len(), 1, "{expression}");
        assert_eq!(findings[0].line, 4097);
    }
}

#[test]
fn linear_prefilters_are_lazy_and_amortized() {
    let matcher = compile_matcher("needle", "i").unwrap();
    let Matcher::Linear { necessary, .. } = &matcher else {
        panic!("fixture must use the linear engine");
    };
    assert!(necessary.get().is_none());
    assert!(!matcher.should_prefilter_file(32, 1));
    assert!(!matcher.should_prefilter_file(32, 2));
    assert!(!matcher.should_prefilter_file(7, 1000));
    assert!(matcher.should_prefilter_file(32, 128));
    assert!(matcher.should_prefilter_file(4096, 1));
    assert!(matcher.is_match("NEEDLE").unwrap());
    assert!(
        necessary.get().is_none(),
        "ordinary line matches need no auxiliary proof"
    );
    assert!(!matcher.may_match_file("ordinary text"));
    assert!(necessary.get().is_some());
    assert!(matcher.may_match_file("NEEDLE"));
    let compatibility = compile_matcher(r"needle(?=!)", "i").unwrap();
    assert!(compatibility.should_prefilter_file(8, 1));
    assert!(!compatibility.should_prefilter_file(7, 1000));
}

#[test]
fn alternation_prefilter_skips_files_without_any_branch() {
    // Shape of the shipped color rule: no single literal is mandatory, but one
    // of the branches is. Both engines must get the proof.
    for (pattern, flags, hits) in [
        (
            r"\b(?:rgba?|hsla?)\((?![^)]*var\()",
            "",
            &["rgb(1, 2, 3)", "hsla(1, 2%, 3%, 1)"][..],
        ),
        (
            r"\beval\(|\bnew Function\(",
            "",
            &["eval(x)", "new Function(x)"][..],
        ),
        (r"(?:todo|fixme)(?=!)", "i", &["TODO!", "FixMe!"][..]),
    ] {
        let matcher = compile_matcher(pattern, flags).unwrap();
        assert!(
            !matcher.may_match_file("padding\nordinary text\n"),
            "{pattern}"
        );
        for hit in hits {
            assert!(matcher.is_match(hit).unwrap(), "{pattern}: {hit}");
            assert!(
                matcher.may_match_file(&format!("padding\n{hit}\n")),
                "{pattern}: {hit}"
            );
        }
    }
}

#[test]
fn alternation_prefilter_never_rejects_a_matching_line() {
    let expressions = [
        r"(?:foo|bar)",
        r"(?:foo|bar|)x",
        r"(?:foo|b)ar",
        r"(?:foo|bar)?baz",
        r"(?:foo|bar){0,2}baz",
        r"(?:foo|bar)+",
        r"(?:foo|(?:bar|baz)qux)",
        r"(?:foo.*bar|baz)",
        r"(?:foo|[a-z]+)!",
        r"(?i:foo|bar)|BAZ",
        r"^(?:foo|bar)$",
        r"(?:kelvin|ß)",
        r"foo|bar|\d{2}",
        r"(?:foo|bar)(?:baz|qux)",
    ];
    let words = [
        "",
        "foo",
        "bar",
        "baz",
        "qux",
        "FOO",
        "Bar",
        "BAZ",
        "x",
        "!",
        "12",
        "b",
        "ar",
        "KELVIN",
        "\u{212A}elvin",
        "ß",
        "ẞ",
        " ",
    ];
    for expression in expressions {
        for suffix in ["", r"(?=.*)", r"(?!nope)"] {
            for flags in ["", "i"] {
                let pattern = format!("(?:{expression}){suffix}");
                let matcher = compile_matcher(&pattern, flags).unwrap();
                let original = compile_line_regex(&pattern, flags).unwrap();
                for a in words {
                    for b in words {
                        for c in words {
                            let line = format!("{a}{b}{c}");
                            let expected = match &matcher {
                                Matcher::Linear { regex, .. } => regex.is_match(&line),
                                Matcher::Compatibility { .. } => original.is_match(&line).unwrap(),
                            };
                            assert_eq!(
                                matcher.is_match(&line).unwrap(),
                                expected,
                                "{pattern} {flags} {line:?}"
                            );
                            assert!(
                                !expected || matcher.may_match_file(&line),
                                "{pattern} {flags} {line:?}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// The proof comes from another parser than the matching engine, so every combination
/// of constructs that the two could read differently has to keep its matches.
#[test]
fn a_proof_never_contradicts_the_engine_that_matches() {
    let parts = [
        "foo", "(bar", "(?:foo", ")", "|", "+", "?", "{2}", "{0,1}", "{ 2 }", "(?i)", "(?-i)",
        "(?x) ", "\\{", "[{]",
    ];
    let texts = [
        "",
        "foo",
        "bar",
        "FOO",
        "fooBAR",
        "foobar",
        "foofoo",
        "foobarfoo",
        "barbarbar",
        "BARfoo",
        "foo foo",
        "fo",
        "ba",
        "{",
        "foo{",
    ];
    let mut proven = 0;
    let mut check = |pattern: &str| {
        let Ok(matcher) = compile_matcher(pattern, "") else {
            return;
        };
        proven += usize::from(!matcher.may_match_file("unrelated"));
        for text in texts {
            if let Ok(true) = matcher.is_match(text) {
                assert!(matcher.may_match_file(text), "{pattern} rejects {text:?}");
            }
        }
    };
    for a in parts {
        for b in parts {
            for c in parts {
                check(&format!("{a}{b}{c}"));
                check(&format!("{a}{b}{c})foo"));
            }
        }
    }
    for pattern in [
        "(?i)(foo(?-i)Bar)foo",
        "((?x) f o o )bar",
        "(?:foo){2}{0}",
        "(?:(?:foobar){1}{0}x|baz)",
        "[]{]foo{2}{3}",
    ] {
        check(pattern);
        assert!(!parsers_agree(pattern), "{pattern}");
    }
    assert!(proven > 100, "only {proven} expressions carried a proof");
    let shipped = every_shipped_pattern();
    let read_alike = shipped
        .iter()
        .filter(|rule| parsers_agree(&normalized_pattern(&rule.pattern, "").unwrap()));
    assert_eq!(read_alike.count(), shipped.len());
}

#[test]
fn overwide_or_partly_unproven_alternations_carry_no_proof() {
    let wide: Vec<String> = (0..=MAX_CLAUSE_ALTERNATIVES)
        .map(|index| format!("word{index:03}"))
        .collect();
    for pattern in [wide.join("|"), "foo|[a-z]+".into(), "foo|".into()] {
        let matcher = compile_matcher(&pattern, "").unwrap();
        assert!(matcher.may_match_file("ordinary text"), "{pattern}");
    }
}

fn every_shipped_pattern() -> Vec<Pattern> {
    let mut patterns: Vec<Pattern> = crate::rules::packs::baseline_packs()
        .into_values()
        .flatten()
        .collect();
    patterns.extend(crate::rules::packs::stack_packs().into_values().flatten());
    patterns.extend(
        crate::rules::packs::ux_packs()
            .into_values()
            .flat_map(|pack| pack.regex),
    );
    patterns.retain(|pattern| pattern.min_files.unwrap_or(1) == 1);
    patterns
}

/// Building engines on demand must not change what a scan reports. The oracle builds the
/// engine first, uses no proof and searches every line of every covered file.
#[test]
fn scans_equal_a_plain_line_search_for_shipped_rules() {
    let directory = tempfile::TempDir::new().unwrap();
    let mut config = crate::config::resolve_config_str("").unwrap();
    config.repo_root = directory.path().to_string_lossy().into_owned();
    // The proof rejects Plain.tsx before another file needs the same rule.
    let files = [
        "src/a.test.ts",
        "src/components/Plain.tsx",
        "src/components/View.tsx",
        "tokens/colors.css",
    ]
    .map(String::from);
    for file in &files {
        std::fs::create_dir_all(directory.path().join(file).parent().unwrap()).unwrap();
    }
    std::fs::write(directory.path().join(&files[1]), "1\n").unwrap();
    let patterns = every_shipped_pattern();
    let (total, mut matched) = (patterns.len(), 0);
    for pattern in patterns {
        let canaries = pattern.canary.iter();
        let text: Vec<String> = canaries
            .chain(pattern.negative_canary.iter().flatten())
            .cloned()
            .collect();
        let text = text.join("\n");
        let engine =
            compile_matcher(&pattern.pattern, pattern.flags.as_deref().unwrap_or("")).unwrap();
        let globs = |globs: &Option<Vec<String>>| {
            CompiledGlobs::new(globs.as_deref().unwrap_or(&[])).unwrap()
        };
        let (include, exclude) = (globs(&pattern.include_globs), globs(&pattern.exclude_globs));
        let mut expected = Vec::new();
        for (index, file) in files.iter().enumerate() {
            let contents = if index == 1 { "1\n" } else { text.as_str() };
            std::fs::write(directory.path().join(file), contents).unwrap();
            let covered = (index != 0 || pattern.scan_test_files.unwrap_or(false))
                && (include.is_empty() || include.is_match(file))
                && !exclude.is_match(file);
            for (line, content) in contents.split('\n').enumerate() {
                if covered && engine.is_match(content).unwrap() {
                    expected.push((file.clone(), line as u32 + 1));
                }
            }
        }
        let id = pattern.id.clone();
        config.patterns = vec![pattern];
        let found = |files: &[String], file_mode| -> Vec<(String, u32)> {
            let findings = scan_regex_checked(&config, files, file_mode).unwrap();
            findings
                .into_iter()
                .map(|found| (found.file, found.line))
                .collect()
        };
        assert_eq!(found(&files, false), expected, "rule {id}");
        let single: Vec<_> = files
            .iter()
            .flat_map(|file| found(std::slice::from_ref(file), true))
            .collect();
        assert_eq!(single, expected, "rule {id}");
        matched += usize::from(!expected.is_empty());
    }
    assert!(
        matched * 2 > total,
        "only {matched} of {total} rules matched"
    );
}

/// `[z-a]` parses but does not build. A scan reports it when the rule covers a file.
/// Loading the configuration reports it regardless, except before a single-file scan.
#[test]
fn scans_report_unbuildable_rules_that_cover_a_file() {
    let directory = tempfile::TempDir::new().unwrap();
    std::fs::write(directory.path().join("input.data"), "text\n").unwrap();
    let mut config = crate::config::resolve_config_str("").unwrap();
    config.repo_root = directory.path().to_string_lossy().into_owned();
    let mut rule = every_shipped_pattern().remove(0);
    rule.id = "project/broken".into();
    rule.pattern = "[z-a]".into();
    rule.exclude_globs = None;
    assert!(check_syntax(&rule.pattern, "").is_ok());
    for (include, fails) in [
        (None, true),
        (Some("*.data"), true),
        (Some("lib/**"), false),
    ] {
        rule.include_globs = include.map(|glob| vec![glob.to_string()]);
        config.patterns = vec![rule.clone()];
        let files = ["input.data".to_string()];
        for file_mode in [true, false] {
            let result = scan_regex_checked(&config, &files, file_mode);
            assert_eq!(result.is_err(), fails, "{include:?}: {result:?}");
            if let Err(errors) = result {
                assert!(errors[0].starts_with("rule project/broken: "), "{errors:?}");
            }
            assert!(scan_regex_checked(&config, &[], file_mode).is_ok());
        }
    }
}
