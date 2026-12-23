//! Narrows a structural scan of one file to the rules whose own path lists allow it.
//!
//! ast-grep prepares every configured rule before it reads a file, which costs far
//! more than scanning one file. A rule is left out only when its `files` or
//! `ignores` list proves that ast-grep would not apply it to the target. Whatever
//! this reader does not recognize keeps the rule or gives up on narrowing, and the
//! caller loads the complete directories whenever the narrowed run is not verified.

use crate::glob::StarGlob;
use std::fs;
use walkdir::WalkDir;

/// The rules travel as one process argument: Linux allows 128 KiB for it, Windows
/// about 32 K characters for the whole command line.
const MAX_RULE_TEXT: usize = if cfg!(windows) { 8 * 1024 } else { 96 * 1024 };

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Selection {
    /// The selected rules as a stream of YAML documents.
    pub documents: String,
    pub selected: usize,
    pub configured: usize,
}

/// `None` when the complete rule directories have to be loaded instead.
pub(super) fn select(directories: &[String], target: &str) -> Option<Selection> {
    let mut selection = Selection {
        documents: String::new(),
        selected: 0,
        configured: 0,
    };
    for directory in directories {
        for entry in WalkDir::new(directory).sort_by_file_name() {
            let entry = entry.ok()?;
            if entry.depth() == 0 {
                if entry.file_type().is_dir() {
                    continue;
                }
                return None;
            }
            // ast-grep skips hidden entries and does not follow links.
            if entry.path_is_symlink() || entry.file_name().to_str()?.starts_with('.') {
                return None;
            }
            let extension = entry.path().extension().and_then(|value| value.to_str());
            if entry.file_type().is_dir() || !matches!(extension, Some("yml" | "yaml")) {
                continue;
            }
            let text = fs::read_to_string(entry.path()).ok()?;
            let rule = single_document(&text)?;
            selection.configured += 1;
            if !may_apply(rule, target) {
                continue;
            }
            selection.selected += 1;
            if selection.selected > 1 {
                selection.documents.push_str("---\n");
            }
            selection.documents.push_str(rule);
            if !rule.ends_with('\n') {
                selection.documents.push('\n');
            }
            if selection.documents.len() > MAX_RULE_TEXT {
                return None;
            }
        }
    }
    (selection.configured > 0).then_some(selection)
}

/// The file's only YAML document, without its start marker.
fn single_document(text: &str) -> Option<&str> {
    let body = text.strip_prefix("---\n").unwrap_or(text);
    let plain = !body.contains(['\0', '\u{feff}'])
        && !body.lines().any(|line| {
            line.starts_with("---") || line.starts_with("...") || line.starts_with('%')
        });
    plain.then_some(body)
}

fn may_apply(rule: &str, target: &str) -> bool {
    // ast-grep lets one star cross separators and other glob tools do not. Read it
    // the wide way to keep a rule and the narrow way to drop one, so neither
    // reading can lose a rule that would have run.
    let ignored = listed(rule, "ignores").is_some_and(|globs| {
        globs
            .iter()
            .any(|glob| is_plain(glob) && StarGlob::new(glob).is_match(target))
    });
    let included = listed(rule, "files").is_none_or(|globs| {
        globs.is_empty()
            || globs
                .iter()
                .any(|glob| !is_plain(glob) || StarGlob::crossing_separators(glob).is_match(target))
    });
    included && !ignored
}

/// Globs whose meaning does not depend on the tool: ordinary path characters,
/// single stars, and double stars that stand for whole path components.
fn is_plain(glob: &str) -> bool {
    glob.bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"_-./@+*".contains(&byte))
        && glob
            .split('/')
            .all(|component| component == "**" || !component.contains("**"))
}

/// The strings of a top-level list, or `None` when the key is absent or is written
/// in a way this reader does not recognize.
fn listed<'a>(rule: &'a str, key: &str) -> Option<Vec<&'a str>> {
    let lines: Vec<&str> = rule.lines().collect();
    // A bracket at column zero closes or opens an inline collection that spans lines,
    // and then a line that looks like a top-level key may be inside it.
    if lines
        .iter()
        .any(|line| line.starts_with(['{', '}', '[', ']']))
    {
        return None;
    }
    let mut keys = lines.iter().enumerate().filter_map(|(index, line)| {
        let value = line.strip_prefix(key)?.strip_prefix(':')?;
        Some((index, value))
    });
    let (index, value) = keys.next()?;
    if keys.next().is_some() || !(value.is_empty() || value.starts_with([' ', '\t'])) {
        return None;
    }
    if let Some(flow) = value.trim_start().strip_prefix('[') {
        let (inside, rest) = flow.split_once(']')?;
        if !ends_value(rest) {
            return None;
        }
        let inside = inside.trim();
        let inside = inside.strip_suffix(',').unwrap_or(inside);
        if inside.is_empty() {
            return Some(vec![]);
        }
        return inside.split(',').map(string).collect();
    }
    if !ends_value(value) {
        return None;
    }
    let mut strings = Vec::new();
    for line in &lines[index + 1..] {
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        if let Some(item) = text.strip_prefix("- ") {
            strings.push(string(item)?);
        } else if line.starts_with([' ', '\t', '-']) {
            return None;
        } else {
            break;
        }
    }
    Some(strings)
}

/// A one-line YAML string without escapes.
fn string(text: &str) -> Option<&str> {
    let text = text.trim();
    for quote in ['\'', '"'] {
        if let Some(quoted) = text.strip_prefix(quote) {
            let (value, rest) = quoted.split_once(quote)?;
            return (ends_value(rest) && !value.contains('\\')).then_some(value);
        }
    }
    let end = text.find([' ', '\t']).unwrap_or(text.len());
    let (value, rest) = text.split_at(end);
    // An unquoted value that starts with a star or another indicator is not a string.
    let starts_plainly = value
        .bytes()
        .next()
        .is_some_and(|byte| byte.is_ascii_alphanumeric() || b"_./".contains(&byte));
    (starts_plainly && ends_value(rest)).then_some(value)
}

/// Nothing but an optional comment follows a complete value.
fn ends_value(rest: &str) -> bool {
    rest.trim().is_empty() || (rest.starts_with([' ', '\t']) && rest.trim_start().starts_with('#'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn reads_the_list_styles_rules_use_and_rejects_the_rest() {
        for (rule, expected) in [
            (
                "files:\n  - 'a/**'\n  - \"b/*.x\"\nrule: {}",
                Some(vec!["a/**", "b/*.x"]),
            ),
            (
                "files:\n- a/b.x # why\n\n# note\n- c.x\nid: r",
                Some(vec!["a/b.x", "c.x"]),
            ),
            ("files: # note\n  - 'a'\n", Some(vec!["a"])),
            ("files: ['a', \"b\",] # both\n", Some(vec!["a", "b"])),
            ("files: [ a , b ]", Some(vec!["a", "b"])),
            ("files: []", Some(vec![])),
            ("files:\r\n  - 'a'\r\nid: r\r\n", Some(vec!["a"])),
            ("id: r\nrule: {}", None),
            ("  files: ['a']", None),
            ("filesystem: ['a']", None),
            ("files: 'a'", None),
            ("files: *shared", None),
            ("files: ['a',\n  'b']", None),
            ("files: ['a[1]']", None),
            ("files:\n  - **/*.x", None),
            ("files:\n  - glob: 'a'\n    caseInsensitive: true", None),
            ("files:\n  - 'it''s'", None),
            ("files:\n  - \"a\\x2a\"", None),
            ("files:\n  - 'a\n    b'", None),
            ("files:\n  - a\n    b", None),
            ("files:\n- 'a'\n-\n  'b'", None),
            ("files: ['a']\nfiles: ['b']", None),
            ("metadata: {\nfiles: ['a']\n}", None),
            ("{ id: r, files: ['a'] }", None),
        ] {
            assert_eq!(listed(rule, "files"), expected, "{rule:?}");
        }
    }

    #[test]
    fn a_rule_is_dropped_only_with_proof() {
        for (rule, target, expected) in [
            ("id: r", "src/a.x", true),
            ("files: ['src/**']", "src/deep/a.x", true),
            ("files: ['lib/**']", "src/a.x", false),
            // ast-grep lets the star cross into nested directories.
            ("files: ['src/*Row.x']", "src/deep/TableRow.x", true),
            ("files: ['src/*Row.x']", "src/deep/Table.x", false),
            ("files: ['lib/**', 'src/[ab].x']", "src/a.x", true),
            ("files: ['lib/**', 'src/a***.x']", "src/a.x", true),
            ("files: ['lib/a b']", "src/a.x", true),
            ("files: []", "src/a.x", true),
            ("ignores: ['src/**']", "src/a.x", false),
            ("ignores: ['src/*.x']", "src/a.x", false),
            // A tool whose star stops at separators would still scan this file.
            ("ignores: ['src/*.x']", "src/deep/a.x", true),
            ("ignores: ['src/{a,b}.x']", "src/a.x", true),
            ("ignores: ['src/a**/b.x']", "src/ab/b.x", true),
            ("ignores: *shared", "src/a.x", true),
            (
                "files: ['src/**']\nignores: ['**/*.test.*']",
                "src/a.test.x",
                false,
            ),
            (
                "files: ['src/**']\nignores: ['**/*.test.*']",
                "src/a.x",
                true,
            ),
        ] {
            assert_eq!(may_apply(rule, target), expected, "{rule:?} {target}");
        }
    }

    fn rules(files: &[(&str, &str)]) -> (TempDir, Vec<String>) {
        let directory = TempDir::new().unwrap();
        for (name, text) in files {
            let path = directory.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let root = directory.path().to_string_lossy().into_owned();
        (directory, vec![root])
    }

    #[test]
    fn selects_documents_in_a_stable_order_and_counts_every_rule() {
        let (_keep, directories) = rules(&[
            ("b.yml", "---\nid: b\nfiles: ['src/**']\n"),
            ("nested/c.yaml", "id: c"),
            ("a.yml", "id: a\nfiles: ['lib/**']\n"),
            ("README.md", "not a rule"),
        ]);
        assert_eq!(
            select(&directories, "src/a.x"),
            Some(Selection {
                documents: "id: b\nfiles: ['src/**']\n---\nid: c\n".into(),
                selected: 2,
                configured: 3,
            })
        );
        assert_eq!(select(&["missing-directory".into()], "src/a.x"), None);
        let (_keep, empty) = rules(&[("README.md", "not a rule")]);
        assert_eq!(select(&empty, "src/a.x"), None);
    }

    #[test]
    fn gives_up_on_rule_files_it_cannot_represent() {
        for (name, text) in [
            ("two.yml", "id: a\n---\nid: b\n"),
            ("directive.yml", "%YAML 1.2\n---\nid: a\n"),
            (".hidden.yml", "id: a\n"),
            ("huge.yml", &"# padding\n".repeat(MAX_RULE_TEXT / 8)),
        ] {
            let (_keep, directories) = rules(&[(name, text)]);
            assert_eq!(select(&directories, "src/a.x"), None, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn gives_up_on_linked_rule_files() {
        let (keep, directories) = rules(&[("a.yml", "id: a\n")]);
        std::os::unix::fs::symlink(keep.path().join("a.yml"), keep.path().join("b.yml")).unwrap();
        assert_eq!(select(&directories, "src/a.x"), None);
    }
}
