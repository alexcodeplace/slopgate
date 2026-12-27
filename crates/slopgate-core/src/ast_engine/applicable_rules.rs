//! Narrows a structural scan to the rules whose own path lists allow a scanned file.
//!
//! ast-grep prepares every configured rule before it reads a file, which costs far
//! more than scanning a few files. A rule is left out only when its `files` or
//! `ignores` list proves that ast-grep would not apply it to any target. Whatever
//! this reader does not recognize keeps the rule or gives up on narrowing, and the
//! caller loads the complete directories whenever the narrowed run is not verified.

use super::loadable_rules::last_change;
use crate::glob::StarGlob;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::str::Lines;
use walkdir::WalkDir;

/// What YAML accepts between two tokens on a line. Other white space is text.
const BLANK: [char; 2] = [' ', '\t'];

/// Every configured rule file with its unchanged text.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct RuleFiles {
    files: Vec<RuleFile>,
    /// How many files were left out because another one has the same rule.
    copies: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RuleFile {
    /// Distinct for each file. It keeps the file's own name, which ast-grep gives to a
    /// rule without an identifier.
    pub path: PathBuf,
    /// Where the file is, for messages.
    source: PathBuf,
    pub text: String,
    /// Makes two readings equal only if nothing wrote the file between them.
    last_change: String,
}

impl RuleFiles {
    /// `None` when the complete rule directories have to be loaded instead.
    pub fn read(directories: &[String]) -> Option<Self> {
        let mut rules = Vec::new();
        for (index, directory) in directories.iter().enumerate() {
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
                if !entry.file_type().is_file() || !matches!(extension, Some("yml" | "yaml")) {
                    continue;
                }
                let last_change = last_change(&entry.metadata().ok()?);
                let text = fs::read_to_string(entry.path()).ok()?;
                single_document(&text)?;
                let name = entry.path().strip_prefix(directory).ok()?;
                rules.push(RuleFile {
                    path: Path::new(&index.to_string()).join(name),
                    source: entry.path().to_path_buf(),
                    text,
                    last_change,
                });
            }
        }
        (!rules.is_empty()).then_some(Self {
            files: rules,
            copies: 0,
        })
    }

    /// ast-grep stops when two rules have one ID. A project that copied a shipped rule asks
    /// for it twice, which is the same as once. Two different rules are a decision that
    /// nobody made, so that is an error.
    pub fn without_copies(self) -> Result<Self, String> {
        let mut files: Vec<RuleFile> = Vec::with_capacity(self.files.len());
        let mut by_id: HashMap<String, usize> = HashMap::new();
        let mut copies = self.copies;
        for rule in self.files {
            if let Some(id) = rule_id(&rule.text) {
                if let Some(first) = by_id.get(id).map(|index| &files[*index]) {
                    if first.text == rule.text {
                        copies += 1;
                        continue;
                    }
                    return Err(format!(
                        "Duplicate rule id {id:?}: {} and {} are different rules. Delete one of them, or give yours an ID of its own. A shipped rule needs no copy, and astDisable = [{id:?}] switches it off",
                        first.source.display(),
                        rule.source.display()
                    ));
                }
                by_id.insert(id.to_string(), files.len());
            }
            files.push(rule);
        }
        Ok(Self { files, copies })
    }

    pub fn files(&self) -> &[RuleFile] {
        &self.files
    }

    /// Whether loading the directories themselves would find a rule twice.
    pub fn has_copies(&self) -> bool {
        self.copies > 0
    }

    /// Differs whenever a rule is added, removed, renamed or edited, but not between two
    /// checkouts of the same rules.
    pub fn digest(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        for rule in &self.files {
            for part in [
                rule.path.as_os_str().as_encoded_bytes(),
                rule.text.as_bytes(),
            ] {
                digest.update((part.len() as u64).to_le_bytes());
                digest.update(part);
            }
        }
        digest.finalize().into()
    }

    /// The rules that can apply to at least one target. `None` as for [`Self::read`].
    pub fn applicable(&self, targets: &[String]) -> Option<Vec<&RuleFile>> {
        // Only a normalized path is sure to be compared the way ast-grep compares it.
        let normalized = |target: &String| {
            !target.contains('\\')
                && !target
                    .split('/')
                    .any(|part| matches!(part, "" | "." | ".."))
        };
        targets.iter().all(normalized).then(|| {
            let can_apply = |rule: &&RuleFile| {
                single_document(&rule.text).is_none_or(|rule| may_apply(rule, targets))
            };
            self.files.iter().filter(can_apply).collect()
        })
    }
}

/// The ID a rule gives itself. ast-grep names a rule without one after its file.
fn rule_id(rule: &str) -> Option<&str> {
    let value = rule.lines().find_map(|line| line.strip_prefix("id:"))?;
    value.starts_with(BLANK).then(|| string(value))?
}

/// The file's only YAML document, without its start marker.
fn single_document(text: &str) -> Option<&str> {
    let body = text.strip_prefix("---\n").unwrap_or(text);
    // YAML also ends a line at some characters that `lines` keeps inside one.
    let plain = !body.contains(['\0', '\u{feff}', '\u{85}', '\u{2028}', '\u{2029}'])
        && !body.replace("\r\n", "\n").contains('\r')
        && !body.lines().any(|line| {
            line.starts_with("---") || line.starts_with("...") || line.starts_with('%')
        });
    plain.then_some(body)
}

fn may_apply(rule: &str, targets: &[String]) -> bool {
    // ast-grep lets one star cross separators and other glob tools do not. Read it
    // the wide way to keep a rule and the narrow way to drop one, so neither
    // reading can lose a rule that would have run.
    let lists = path_lists(rule);
    let ignores: Vec<StarGlob> = lists
        .ignores
        .into_iter()
        .flatten()
        .filter(|glob| is_plain(glob))
        .map(StarGlob::new)
        .collect();
    let files: Option<Vec<StarGlob>> = lists
        .files
        .filter(|globs| !globs.is_empty() && globs.iter().all(|glob| is_plain(glob)))
        .map(|globs| {
            globs
                .into_iter()
                .map(StarGlob::crossing_separators)
                .collect()
        });
    targets.iter().any(|target| {
        let included = files
            .as_ref()
            .is_none_or(|globs| globs.iter().any(|glob| glob.is_match(target)));
        included && !ignores.iter().any(|glob| glob.is_match(target))
    })
}

/// Globs whose meaning does not depend on the tool: ordinary path components, single
/// stars, and double stars that stand for whole components.
fn is_plain(glob: &str) -> bool {
    glob.split('/').all(|component| match component {
        "" | "." | ".." => false,
        "**" => true,
        _ => {
            !component.contains("**")
                && component
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_-.@+*".contains(&byte))
        }
    })
}

/// A rule's top-level path lists. `None` means absent, or not certain.
#[derive(Debug, Default, PartialEq, Eq)]
struct PathLists<'a> {
    files: Option<Vec<&'a str>>,
    ignores: Option<Vec<&'a str>>,
}

/// Text at column zero is a top-level key unless a quote or a bracket from an earlier
/// line is still open, so reading ends at the first line that might leave one open.
fn path_lists(rule: &str) -> PathLists<'_> {
    let mut lists = PathLists::default();
    let mut lines = rule.lines().peekable();
    while let Some(line) = lines.next() {
        let certain = match line.split_once(':') {
            Some(("files", value)) => {
                list(value, &mut lines).map(|globs| lists.files = Some(globs))
            }
            Some(("ignores", value)) => {
                list(value, &mut lines).map(|globs| lists.ignores = Some(globs))
            }
            _ => closed_line(line, &mut lines),
        };
        if certain.is_none() {
            break;
        }
    }
    lists
}

/// The strings of the list that starts behind a top-level key.
fn list<'a>(value: &'a str, lines: &mut Peekable<Lines<'a>>) -> Option<Vec<&'a str>> {
    if let Some(flow) = value.trim_start_matches(BLANK).strip_prefix('[') {
        let (inside, rest) = flow.split_once(']')?;
        // A comment inside the list would hide that the list goes on.
        if !value.starts_with(BLANK) || !ends_value(rest) || inside.contains('#') {
            return None;
        }
        let inside = inside.trim_matches(BLANK);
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
    let mut indentation = None;
    while let Some(line) = lines.peek() {
        let text = line.trim_start_matches(' ');
        if let Some(item) = text.strip_prefix("- ") {
            // A deeper dash continues the string above it instead of adding an item.
            let column = line.len() - text.len();
            if *indentation.get_or_insert(column) != column {
                return None;
            }
            strings.push(string(item)?);
        } else if !text.is_empty() && !text.starts_with('#') {
            // Only an unindented key ends the list.
            if line.starts_with([' ', '\t', '-']) {
                return None;
            }
            break;
        }
        lines.next();
    }
    // Without items, the next line may be the value of this key.
    (!strings.is_empty()).then_some(strings)
}

/// Steps over a line that does not start a path list. `None` when a quote or a bracket
/// on it may still be open where the line ends.
fn closed_line(line: &str, lines: &mut Peekable<Lines<'_>>) -> Option<()> {
    let mut value = line.trim_start_matches(' ');
    let mut parent = line.len() - value.len();
    while let Some(item) = value.strip_prefix("- ") {
        parent = line.len() - value.len();
        value = item.trim_start_matches(' ');
    }
    if let Some((key, text)) = value.split_once(':') {
        let is_word = |byte: u8| byte.is_ascii_alphanumeric() || b"_-".contains(&byte);
        if key.bytes().all(is_word) && (text.is_empty() || text.starts_with(BLANK)) {
            parent = line.len() - value.len();
            value = text.trim_start_matches(BLANK);
        }
    }
    let closed = match value.chars().next() {
        None | Some('#') => true,
        Some('"' | '\'') => ends_value(quoted(value)?.1),
        // The text of a block string is indented deeper than what holds the string.
        Some('|' | '>') => {
            let is_text = |line: &&str| {
                let text = line.trim_start_matches(' ');
                text.is_empty() || line.len() - text.len() > parent
            };
            while lines.next_if(is_text).is_some() {}
            true
        }
        // In an unquoted string, quotes and brackets are ordinary characters.
        Some(first) => {
            let nested_key = value.contains(": ") || value.contains(":\t") || value.ends_with(':');
            !"-?:,[]{}&*!%@`\t".contains(first) && !nested_key
        }
    };
    closed.then_some(())
}

/// A one-line YAML string without escapes.
fn string(text: &str) -> Option<&str> {
    let text = text.trim_matches(BLANK);
    if text.starts_with(['"', '\'']) {
        let (value, rest) = quoted(text)?;
        return (ends_value(rest) && !value.contains(['\\', '\''])).then_some(value);
    }
    let (value, rest) = text.split_at(text.find(BLANK).unwrap_or(text.len()));
    // An unquoted value that starts with a star or another indicator is not a string.
    let starts_plainly = value.starts_with(|first: char| {
        first.is_ascii_alphanumeric() || matches!(first, '_' | '.' | '/')
    });
    (starts_plainly && !value.ends_with(':') && ends_value(rest)).then_some(value)
}

/// Splits a quoted string that closes on this line from the text behind it.
fn quoted(text: &str) -> Option<(&str, &str)> {
    let quote = text.chars().next()?;
    let body = &text[quote.len_utf8()..];
    let mut characters = body.char_indices().peekable();
    while let Some((at, character)) = characters.next() {
        if quote == '"' && character == '\\' {
            characters.next();
        } else if character == quote {
            // Two single quotes stand for one inside the string.
            let doubled = quote == '\'' && characters.next_if(|(_, next)| *next == quote).is_some();
            if !doubled {
                return Some((&body[..at], &body[at + 1..]));
            }
        }
    }
    None
}

/// Nothing but an optional comment follows a complete value.
fn ends_value(rest: &str) -> bool {
    let text = rest.trim_start_matches(BLANK);
    text.is_empty() || (text.starts_with('#') && rest.starts_with(BLANK))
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
            ("files:['a']", None),
            ("files: 'a'", None),
            ("files: *shared", None),
            ("files: ['a',\n  'b']", None),
            ("files: ['a' # see [1]\n  , 'b']", None),
            ("files: ['a[1]']", None),
            ("files:\n  - **/*.x", None),
            ("files:\n  - glob: 'a'\n    caseInsensitive: true", None),
            ("files:\n  - 'it''s'", None),
            ("files:\n  - \"a\\x2a\"", None),
            ("files:\n  - 'a\n    b'", None),
            ("files:\n  - a\n    b", None),
            ("files:\n  - a\n    - b", None),
            ("files:\n- 'a'\n-\n  'b'", None),
            ("files:\n  - a:\n  - b", None),
            ("files:\nid: r", None),
            ("files:\n|\n  - a\n", None),
            ("{ id: r, files: ['a'] }", None),
        ] {
            assert_eq!(path_lists(rule).files, expected, "{rule:?}");
        }
    }

    #[test]
    fn finds_path_lists_behind_other_keys_only_when_nothing_is_left_open() {
        for (before, found) in [
            ("id: r # one\nseverity: error\n\n# note\n", true),
            ("message: Don't use [this] {here}\n", true),
            ("message: 'It''s: \"open'\nnote: \"a \\\" b\" # c\n", true),
            ("message: spans\n  two lines\n", true),
            ("note: |\n  {\"text\": [\n\n  'open\nmessage: m\n", true),
            (
                "rule:\n  any:\n    - pattern: 'a {'\n    - pattern: >-\n        \"b\n      kind: c\n",
                true,
            ),
            ("rule:\n  pattern: |\n    a\n  regex: 'open\n", false),
            ("rule:\n  - - pattern: |\n        a\n    - 'open\n", false),
            ("message: \"Scope it:\n", false),
            ("message: 'It''s\n", false),
            ("message: \"a\\\"\n", false),
            ("metadata: { why: x,\n", false),
            ("metadata: [\n", false),
            ("other key: 'open\n", false),
            ("? 'open\n", false),
            ("message: !tag 'open\n", false),
            ("message: &anchor 'open\n", false),
            ("rule:\n\t'open\n", false),
            ("'id': 'open\n", false),
        ] {
            let rule = format!("{before}files: ['lib/**']\n");
            let expected = found.then(|| vec!["lib/**"]);
            assert_eq!(path_lists(&rule).files, expected, "{rule:?}");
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
            // ast-grep may normalize these before it compares them.
            ("files: ['**/']", "src/a.x", true),
            ("files: ['./lib/**']", "src/a.x", true),
            ("files: ['lib//**']", "src/a.x", true),
            ("ignores: ['src/**']", "src/a.x", false),
            ("ignores: ['src/*.x']", "src/a.x", false),
            // A tool whose star stops at separators would still scan this file.
            ("ignores: ['src/*.x']", "src/deep/a.x", true),
            ("ignores: ['src/{a,b}.x']", "src/a.x", true),
            ("ignores: ['src/a**/b.x']", "src/ab/b.x", true),
            ("ignores: *shared", "src/a.x", true),
            ("ignores:\n  - src/**\u{a0}\n", "src/a.x", true),
            (
                "files: ['src/**']\nrule:\n  pattern: 'a'\nignores: ['**/*.test.*']",
                "src/a.test.x",
                false,
            ),
            (
                "files: ['src/**']\nignores: ['**/*.test.*']",
                "src/a.x",
                true,
            ),
        ] {
            let targets = [target.to_string()];
            assert_eq!(may_apply(rule, &targets), expected, "{rule:?} {target}");
        }
    }

    #[test]
    fn a_rule_stays_when_any_target_needs_it() {
        for (rule, targets, expected) in [
            ("files: ['src/**']", ["lib/a.x", "src/a.x"], true),
            ("files: ['src/**']", ["lib/a.x", "lib/b.x"], false),
            ("ignores: ['src/**']", ["lib/a.x", "src/a.x"], true),
            ("ignores: ['src/**']", ["src/a.x", "src/b.x"], false),
            // No single target is both included and not ignored.
            (
                "files: ['src/**']\nignores: ['src/a.x']",
                ["src/a.x", "lib/a.x"],
                false,
            ),
        ] {
            let targets = targets.map(String::from);
            assert_eq!(may_apply(rule, &targets), expected, "{rule:?} {targets:?}");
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
    fn keeps_every_rule_file_unchanged_and_selects_by_target() {
        let (_keep, mut directories) = rules(&[
            ("b.yml", "---\nid: b\nfiles: ['src/**']\n"),
            ("nested/c.yaml", "id: c\r\nregex: |\r\n  c"),
            ("a.yml", "id: a\nfiles: ['lib/**']\n"),
            ("README.md", "not a rule"),
        ]);
        let (_keep, more) = rules(&[("b.yml", "severity: error\n")]);
        directories.extend(more);
        let read = RuleFiles::read(&directories).unwrap();
        let expected = [
            ("0/a.yml", "id: a\nfiles: ['lib/**']\n"),
            ("0/b.yml", "---\nid: b\nfiles: ['src/**']\n"),
            ("0/nested/c.yaml", "id: c\r\nregex: |\r\n  c"),
            ("1/b.yml", "severity: error\n"),
        ];
        let content = |rule: &RuleFile| (rule.path.clone(), rule.text.clone());
        let found: Vec<_> = read.files().iter().map(content).collect();
        assert_eq!(
            found,
            expected.map(|(path, text)| (PathBuf::from(path), text.to_string()))
        );
        let selected = |targets: &[&str]| -> Option<Vec<PathBuf>> {
            let targets: Vec<String> = targets.iter().map(|target| target.to_string()).collect();
            let rules = read.applicable(&targets)?;
            Some(rules.iter().map(|rule| rule.path.clone()).collect())
        };
        let paths = |indexes: &[usize]| -> Option<Vec<PathBuf>> {
            let paths = indexes.iter().map(|index| found[*index].0.clone());
            Some(paths.collect())
        };
        assert_eq!(selected(&["src/a.x"]), paths(&[1, 2, 3]));
        assert_eq!(selected(&["src/a.x", "lib/a.x"]), paths(&[0, 1, 2, 3]));
        for target in ["/src/a.x", "./src/a.x", "src/../src/a.x", "src\\a.x"] {
            assert_eq!(selected(&["src/a.x", target]), None, "{target}");
        }
        assert_eq!(RuleFiles::read(&["missing-directory".into()]), None);
        let (_keep, empty) = rules(&[("README.md", "not a rule")]);
        assert_eq!(RuleFiles::read(&empty), None);
    }

    #[test]
    fn a_copy_of_a_rule_is_the_same_rule_and_another_rule_with_its_id_is_an_error() {
        let read = |first: &str, second: &str| {
            let (_keep, mut directories) = rules(&[("a.yml", first)]);
            let (_keep, more) = rules(&[("b.yml", second), ("c.yml", "id: c\n")]);
            directories.extend(more);
            RuleFiles::read(&directories).unwrap().without_copies()
        };
        let copied = read("id: a # x\nrule: 1\n", "id: a # x\nrule: 1\n").unwrap();
        assert!(copied.has_copies());
        assert_eq!(copied.files().len(), 2);
        let error = read("id: 'a'\nrule: 1\n", "id: a\nrule: 2\n").unwrap_err();
        for part in ["Duplicate rule id \"a\"", "a.yml", "b.yml", "astDisable"] {
            assert!(error.contains(part), "{error}");
        }
        // Without an ID ast-grep uses the file name, which it can judge itself.
        let unnamed = read("rule: 1\n", "rule: 1\n").unwrap();
        assert!(!unnamed.has_copies());
    }

    /// A rule could be broken, repaired while ast-grep loads it, and broken again.
    #[cfg(unix)]
    #[test]
    fn a_rewritten_rule_file_is_noticed_although_its_text_is_the_same() {
        let (keep, directories) = rules(&[("a.yml", "id: a\n")]);
        let before = RuleFiles::read(&directories).unwrap();
        assert_eq!(RuleFiles::read(&directories).unwrap(), before);
        // The file system may round the time of a change to a clock tick.
        std::thread::sleep(std::time::Duration::from_millis(30));
        fs::write(keep.path().join("a.yml"), "id: a\n").unwrap();
        let after = RuleFiles::read(&directories).unwrap();
        assert_ne!(after, before);
        assert_eq!(after.digest(), before.digest());
    }

    #[test]
    fn gives_up_on_rule_files_it_cannot_judge() {
        for (name, text) in [
            ("two.yml", "id: a\n---\nid: b\n"),
            ("directive.yml", "%YAML 1.2\n---\nid: a\n"),
            (".hidden.yml", "id: a\n"),
            ("return.yml", "id: a\rfiles: ['lib/**']\n"),
            ("separator.yml", "id: a\u{2028}files: ['lib/**']\n"),
        ] {
            let (_keep, directories) = rules(&[(name, text)]);
            assert_eq!(RuleFiles::read(&directories), None, "{name}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn does_not_wait_for_a_pipe_named_like_a_rule() {
        let (keep, directories) = rules(&[("a.yml", "id: a\n")]);
        let pipe = std::process::Command::new("mkfifo")
            .arg(keep.path().join("b.yml"))
            .status();
        assert!(pipe.unwrap().success());
        assert_eq!(RuleFiles::read(&directories).unwrap().files().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn gives_up_on_linked_rule_files() {
        let (keep, directories) = rules(&[("a.yml", "id: a\n")]);
        std::os::unix::fs::symlink(keep.path().join("a.yml"), keep.path().join("b.yml")).unwrap();
        assert_eq!(RuleFiles::read(&directories), None);
    }
}
