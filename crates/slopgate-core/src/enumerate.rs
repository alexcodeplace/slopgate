//! Deterministic, fallible, language-neutral source discovery (SG-SCOPE-001).
use crate::process::{run_tool, run_tool_with_input};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct EnumerateCtx {
    pub repo_root: PathBuf,
    pub roots: Vec<PathBuf>,
    pub roots_rel: Vec<String>,
    /// Empty means all extensions. Discovery is not a claim of parser coverage.
    pub exts: HashSet<String>,
    pub skip_dirs: HashSet<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum EnumerateMode<'a> {
    File(&'a str),
    Staged(&'a ProposedCommit),
    Walk,
}

pub fn git_paths(repo_root: &Path, args: &[&str]) -> Result<Vec<String>, String> {
    let output = run_tool(Path::new("git"), args, Some(repo_root), Some(10_000));
    if !output.ok || output.status != Some(0) {
        return Err(format!(
            "git discovery failed: {} {}",
            output.error.unwrap_or_default(),
            output.stderr.trim()
        ));
    }
    if !output.stdout.is_empty() && !output.stdout.ends_with('\0') {
        return Err("git returned a non-NUL-terminated path list".to_string());
    }
    output
        .stdout
        .split_terminator('\0')
        .map(repository_relative)
        .collect()
}

fn repository_relative(file: &str) -> Result<String, String> {
    if file.is_empty()
        || Path::new(file).is_absolute()
        || Path::new(file).components().any(|p| {
            matches!(
                p,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(format!(
            "git returned an invalid repository-relative path: {file:?}"
        ));
    }
    Ok(file.to_string())
}

/// A proposed commit, read from one `git status` so that every part of it describes the
/// same moment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedCommit {
    /// The current commit, then every staged entry with its modes and object IDs. They
    /// identify the complete proposed tree, including configuration and deletions.
    identity: Vec<String>,
    /// Added and modified paths.
    written: Vec<String>,
    /// Tracked paths whose working-tree content is not part of the commit.
    unstaged: usize,
}

/// An entry takes about 200 bytes, so this is room for commits of several hundred
/// thousand files.
const MAX_STATUS_BYTES: usize = 64 * 1024 * 1024;

impl ProposedCommit {
    /// A staged scan reads working-tree files, so it is evidence about the proposed
    /// commit only where the two hold the same content. Paths outside the commit are
    /// not a reason to refuse it. Never stash or rewrite user files.
    pub fn read(repo_root: &Path) -> Result<Self, String> {
        let output = run_tool_with_input(
            Path::new("git"),
            &[
                // A reader must not make a concurrent git command fail on its lock.
                "--no-optional-locks",
                "-c",
                "status.relativePaths=false",
                "status",
                "--porcelain=v2",
                "--branch",
                "--no-ahead-behind",
                "--untracked-files=no",
                "--no-renames",
                "-z",
            ],
            Some(repo_root),
            Some(10_000),
            None,
            MAX_STATUS_BYTES,
        );
        if !output.ok || output.status != Some(0) {
            return Err(format!(
                "cannot identify proposed commit: {} {}",
                output.error.unwrap_or_default(),
                output.stderr.trim()
            ));
        }
        Self::parse(&output.stdout)
    }

    fn parse(status: &str) -> Result<Self, String> {
        if !status.is_empty() && !status.ends_with('\0') {
            return Err("git returned a non-NUL-terminated status".into());
        }
        let mut commit = Self {
            identity: Vec::new(),
            written: Vec::new(),
            unstaged: 0,
        };
        let mut differing = Vec::new();
        for record in status.split_terminator('\0') {
            if let Some(header) = record.strip_prefix("# ") {
                if header.starts_with("branch.oid ") {
                    commit.identity.push(record.to_string());
                }
                continue;
            }
            // "1 XY sub mH mI mW hH hI path" or, unmerged, "u XY sub m1 m2 m3 mW h1 h2 h3 path"
            let fields = if record.starts_with("u ") { 11 } else { 9 };
            let parts: Vec<&str> = record.splitn(fields, ' ').collect();
            let (staged, unstaged) = match (parts.first(), parts.get(1).map(|xy| xy.as_bytes())) {
                (Some(&"1"), Some(&[staged, unstaged])) if parts.len() == fields => {
                    (staged != b'.', unstaged != b'.')
                }
                (Some(&"u"), Some(_)) if parts.len() == fields => (true, true),
                _ => {
                    return Err(format!(
                        "git returned an unexpected status record: {record:?}"
                    ))
                }
            };
            let path = repository_relative(parts[fields - 1])?;
            commit.unstaged += usize::from(unstaged);
            if staged {
                commit.identity.push(record.to_string());
                if parts[1].starts_with(['A', 'M']) {
                    commit.written.push(path.clone());
                }
                if unstaged {
                    differing.push(path);
                }
            }
        }
        if commit
            .identity
            .first()
            .is_none_or(|first| !first.starts_with("# "))
        {
            return Err("git did not report the current commit".into());
        }
        match differing.first() {
            None => Ok(commit),
            Some(first) => Err(format!(
                "staged snapshot is inconsistent: {} path(s) in this commit differ from the working tree, including {first:?}; stage their current content or restore the staged content before checking",
                differing.len()
            )),
        }
    }

    /// Whether both describe the same change to the same commit. A difference between
    /// before and after an analysis reveals a concurrent writer that changed and staged
    /// inputs while leaving a superficially clean worktree.
    pub fn is_same_change(&self, other: &Self) -> bool {
        self.identity == other.identity
    }

    /// Count tracked changes and untracked files that a whole-project check reads
    /// although the proposed commit does not contain them.
    pub fn count_paths_outside(&self, repo_root: &Path) -> Result<usize, String> {
        let untracked = git_paths(
            repo_root,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        Ok(self.unstaged + untracked.len())
    }
}

pub fn list_source_files(
    ctx: &EnumerateCtx,
    mode: EnumerateMode<'_>,
) -> Result<Vec<String>, String> {
    let root = ctx
        .repo_root
        .canonicalize()
        .map_err(|error| format!("repository root cannot be resolved: {error}"))?;
    let mut files = match mode {
        EnumerateMode::File(file) => {
            let rel = resolve_rel(ctx, file)?;
            if !applicable(ctx, &rel) {
                return Ok(vec![]);
            }
            validate_source(&root, &rel)?;
            vec![rel]
        }
        EnumerateMode::Staged(commit) => {
            let mut selected = Vec::new();
            for file in &commit.written {
                if applicable(ctx, file) {
                    validate_source(&root, file)?;
                    selected.push(file.clone());
                }
            }
            selected
        }
        EnumerateMode::Walk => {
            let mut selected = Vec::new();
            for configured in &ctx.roots {
                let scan_root = configured
                    .canonicalize()
                    .map_err(|error| format!("source root {}: {error}", configured.display()))?;
                if !scan_root.starts_with(&root) {
                    return Err(format!(
                        "source root escapes repository: {}",
                        configured.display()
                    ));
                }
                for entry in WalkDir::new(configured).into_iter().filter_entry(|entry| {
                    !(entry.file_type().is_dir()
                        && entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| ctx.skip_dirs.contains(name)))
                }) {
                    let entry =
                        entry.map_err(|error| format!("source enumeration failed: {error}"))?;
                    if entry.file_type().is_dir() {
                        continue;
                    }
                    let rel = entry
                        .path()
                        .strip_prefix(&ctx.repo_root)
                        .map_err(|error| format!("source root mismatch: {error}"))?;
                    let rel = path_to_posix(rel)?;
                    if !applicable(ctx, &rel) {
                        continue;
                    }
                    validate_source(&root, &rel)?;
                    selected.push(rel);
                    if selected.len() > 1_000_000 {
                        return Err("source enumeration exceeds one million files".into());
                    }
                }
            }
            selected
        }
    };
    files.sort();
    files.dedup();
    Ok(files)
}

fn validate_source(root: &Path, rel: &str) -> Result<(), String> {
    let file = root.join(rel);
    let resolved = file
        .canonicalize()
        .map_err(|error| format!("source {rel:?} cannot be read: {error}"))?;
    if !resolved.starts_with(root) {
        return Err(format!(
            "source {rel:?} escapes repository through a symlink"
        ));
    }
    if !resolved.is_file() {
        return Err(format!("source {rel:?} is not a regular file"));
    }
    Ok(())
}

fn applicable(ctx: &EnumerateCtx, rel: &str) -> bool {
    let allowed_extension = ctx.exts.is_empty()
        || Path::new(rel)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ctx.exts.contains(&format!(".{ext}")));
    under_root(rel, &ctx.roots_rel)
        && allowed_extension
        && !rel
            .split('/')
            .take(rel.split('/').count().saturating_sub(1))
            .any(|part| ctx.skip_dirs.contains(part))
}

fn resolve_rel(ctx: &EnumerateCtx, file: &str) -> Result<String, String> {
    let file = Path::new(file);
    // Reject traversal before canonicalization rather than normalizing it away.
    if file
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err("source path contains traversal".into());
    }
    let relative = if file.is_absolute() {
        if let Ok(relative) = file.strip_prefix(&ctx.repo_root) {
            relative.to_path_buf()
        } else {
            // Editors usually send ordinary absolute paths. The configured root
            // may be canonical (a Windows verbatim prefix or a resolved symlink).
            // Compare filesystem identities without interpreting a different
            // platform's path syntax or permitting an outside-root target.
            let source = file
                .canonicalize()
                .map_err(|error| format!("source path cannot be resolved: {error}"))?;
            let root = ctx
                .repo_root
                .canonicalize()
                .map_err(|error| format!("repository root cannot be resolved: {error}"))?;
            source
                .strip_prefix(root)
                .map_err(|_| "source is outside repository".to_string())?
                .to_path_buf()
        }
    } else {
        if file
            .components()
            .any(|part| matches!(part, Component::RootDir | Component::Prefix(_)))
        {
            return Err("source path is not repository-relative".into());
        }
        file.to_path_buf()
    };
    let normalized: PathBuf = relative
        .components()
        .filter(|part| !matches!(part, Component::CurDir))
        .collect();
    path_to_posix(&normalized)
}

fn under_root(rel: &str, roots: &[String]) -> bool {
    roots.iter().any(|raw| {
        let root = raw.trim_end_matches('/').trim_start_matches("./");
        root.is_empty() || root == "." || rel == root || rel.starts_with(&format!("{root}/"))
    })
}

fn path_to_posix(path: &Path) -> Result<String, String> {
    let value = path.to_str().ok_or_else(|| {
        "non-UTF-8 source path is not representable in JSON diagnostics".to_string()
    })?;
    #[cfg(windows)]
    let value = value.replace('\\', "/");
    Ok(value.to_string())
}

/// A language-neutral naming convention for rule-owned test scoping. This does
/// not itself exclude tests from discovery or any checker.
pub fn is_test_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.contains(".test.")
        || name.contains(".spec.")
        || path.split('/').any(|part| part == "__tests__")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn list_source_files(ctx: &EnumerateCtx, mode: EnumerateMode<'_>) -> Vec<String> {
        super::list_source_files(ctx, mode).expect("fixture discovery")
    }
    fn staged_files(ctx: &EnumerateCtx) -> Result<Vec<String>, String> {
        let commit = ProposedCommit::read(&ctx.repo_root)?;
        super::list_source_files(ctx, EnumerateMode::Staged(&commit))
    }
    use std::fs;
    use std::process::Command as ProcCommand;

    fn fixture_ctx(dir: &Path) -> EnumerateCtx {
        let src = dir.join("src");
        EnumerateCtx {
            repo_root: dir.to_path_buf(),
            roots: vec![src.clone()],
            roots_rel: vec!["src".into()],
            exts: [".ts", ".tsx"].iter().map(|s| s.to_string()).collect(),
            skip_dirs: ["node_modules", "dist"]
                .iter()
                .map(|s| s.to_string())
                .collect(),
        }
    }

    fn write_tree(dir: &Path) {
        fs::create_dir_all(dir.join("src/a")).unwrap();
        fs::create_dir_all(dir.join("src/node_modules/pkg")).unwrap();
        fs::create_dir_all(dir.join("lib")).unwrap();
        fs::write(dir.join("src/a/foo.ts"), "// foo").unwrap();
        fs::write(dir.join("src/a/foo.test.ts"), "// test").unwrap();
        fs::write(dir.join("src/node_modules/pkg/hidden.ts"), "// hidden").unwrap();
        fs::write(dir.join("src/b.tsx"), "// b").unwrap();
        fs::write(dir.join("lib/out.ts"), "// out of root").unwrap();
    }

    #[test]
    fn walk_finds_ts_and_skips_node_modules_but_includes_test_files() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        let files = list_source_files(&ctx, EnumerateMode::Walk);

        assert_eq!(
            files,
            vec![
                "src/a/foo.test.ts".to_string(),
                "src/a/foo.ts".to_string(),
                "src/b.tsx".to_string(),
            ]
        );
    }

    #[test]
    fn file_mode_returns_rel_for_valid_in_root_file() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        let got = list_source_files(&ctx, EnumerateMode::File("src/a/foo.ts"));
        assert_eq!(got, vec!["src/a/foo.ts"]);
    }

    #[test]
    fn file_mode_empty_for_out_of_root() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        let got = list_source_files(&ctx, EnumerateMode::File("lib/out.ts"));
        assert!(got.is_empty());
    }

    #[test]
    fn file_mode_empty_for_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        assert!(super::list_source_files(&ctx, EnumerateMode::File("src/missing.ts")).is_err());
    }

    #[test]
    fn file_mode_returns_rel_for_test_file() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        let got = list_source_files(&ctx, EnumerateMode::File("src/a/foo.test.ts"));
        assert_eq!(got, vec!["src/a/foo.test.ts"]);
    }

    #[test]
    fn file_mode_resolves_absolute_path_under_repo() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());
        let abs = dir.path().join("src/a/foo.ts");

        let got = list_source_files(&ctx, EnumerateMode::File(abs.to_str().unwrap()));
        assert_eq!(got, vec!["src/a/foo.ts"]);
    }

    #[test]
    fn a_directory_outside_git_has_no_proposed_commit() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        assert!(ProposedCommit::read(dir.path()).is_err());
    }

    #[test]
    fn staged_mode_lists_cached_files() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        ProcCommand::new("git")
            .args(["init"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        ProcCommand::new("git")
            .args(["add", "src/a/foo.ts", "src/a/foo.test.ts", "lib/out.ts"])
            .current_dir(dir.path())
            .output()
            .unwrap();

        assert_eq!(
            staged_files(&ctx).unwrap(),
            vec!["src/a/foo.test.ts", "src/a/foo.ts"]
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = ProcCommand::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_init_commit(dir: &Path, add: &[&str]) {
        git(dir, &["init"]);
        git(dir, &["config", "user.email", "t@t"]);
        git(dir, &["config", "user.name", "t"]);
        let mut add_args = vec!["add"];
        add_args.extend_from_slice(add);
        git(dir, &add_args);
        git(dir, &["commit", "-m", "init"]);
    }

    #[test]
    fn staged_mode_skips_deleted_paths() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        git_init_commit(dir.path(), &["src/a/foo.ts", "src/b.tsx"]);
        git(dir.path(), &["rm", "src/b.tsx"]);

        let got = staged_files(&ctx).unwrap();
        assert!(got.is_empty(), "staged deletion leaked into scan: {got:?}");
    }

    /// The index carries content that is about to be committed, so dropping a path
    /// that is gone from the working tree would gate nothing while reporting success.
    #[test]
    fn staged_mode_refuses_added_path_removed_from_working_tree() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        git_init_commit(dir.path(), &["src/a/foo.ts"]);
        fs::write(dir.path().join("src/staged-then-gone.tsx"), "// content").unwrap();
        git(dir.path(), &["add", "src/staged-then-gone.tsx"]);
        fs::remove_file(dir.path().join("src/staged-then-gone.tsx")).unwrap();

        assert!(staged_files(&ctx).is_err());
    }

    #[test]
    fn only_paths_in_the_commit_must_match_the_working_tree() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        git_init_commit(dir.path(), &["src/a/foo.ts", "src/b.tsx"]);
        fs::write(dir.path().join("src/a/foo.ts"), "// staged").unwrap();
        git(dir.path(), &["add", "src/a/foo.ts"]);
        fs::write(dir.path().join("src/b.tsx"), "// unstaged").unwrap();

        let commit = ProposedCommit::read(dir.path()).unwrap();
        // b.tsx is modified; foo.test.ts, hidden.ts and out.ts were never added.
        assert_eq!(commit.count_paths_outside(dir.path()), Ok(4));

        fs::write(dir.path().join("src/a/foo.ts"), "// edited again").unwrap();
        let error = ProposedCommit::read(dir.path()).unwrap_err();
        assert!(error.contains("1 path(s)") && error.contains("src/a/foo.ts"));

        fs::remove_file(dir.path().join("src/a/foo.ts")).unwrap();
        assert!(ProposedCommit::read(dir.path()).is_err());
    }

    #[test]
    fn a_proposed_commit_is_the_same_only_with_equal_content_and_parent() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        git_init_commit(dir.path(), &["src/a/foo.ts", "src/b.tsx"]);
        let read = || ProposedCommit::read(dir.path()).unwrap();
        fs::write(dir.path().join("src/a/foo.ts"), "// one").unwrap();
        git(dir.path(), &["add", "src/a/foo.ts"]);
        let before = read();

        fs::write(dir.path().join("src/b.tsx"), "// not part of it").unwrap();
        assert!(read().is_same_change(&before));
        fs::write(dir.path().join("src/a/foo.ts"), "// two").unwrap();
        git(dir.path(), &["add", "src/a/foo.ts"]);
        assert!(!read().is_same_change(&before));
        fs::write(dir.path().join("src/a/foo.ts"), "// one").unwrap();
        git(dir.path(), &["add", "src/a/foo.ts"]);
        assert!(read().is_same_change(&before));
        git(dir.path(), &["rm", "--cached", "--quiet", "src/b.tsx"]);
        assert!(!read().is_same_change(&before));
        git(dir.path(), &["reset", "--quiet", "src/b.tsx"]);
        git(
            dir.path(),
            &[
                "commit",
                "--quiet",
                "--allow-empty",
                "--only",
                "-m",
                "other",
            ],
        );
        assert!(!read().is_same_change(&before));
    }

    #[test]
    fn reads_every_status_record_or_fails() {
        const OID: &str = "78981922613b2afb6025042ff6bd878ac1994e85";
        let entry =
            |xy: &str, path: &str| format!("1 {xy} N... 100644 100644 100644 {OID} {OID} {path}\0");
        let head = format!("# branch.oid {OID}\0# branch.head main\0# stash 2\0");
        let changes = [
            entry("A.", "sp ace/a"),
            entry("M.", "b"),
            entry("D.", "gone"),
            entry("T.", "link"),
            entry(".M", "edited"),
            entry(".A", "intended"),
        ];
        let commit = ProposedCommit::parse(&(head.clone() + &changes.concat())).unwrap();
        assert_eq!(commit.written, ["sp ace/a", "b"]);
        assert_eq!((commit.identity.len(), commit.unstaged), (5, 2));

        let unmerged = format!("u UU N... 1 1 1 1 {OID} {OID} {OID} conflict\0");
        for (record, message) in [
            (entry("MM", "b"), "1 path(s) in this commit differ"),
            (unmerged, "including \"conflict\""),
            (entry("M.", "../out"), "invalid repository-relative path"),
            (entry("M.", ""), "invalid repository-relative path"),
            ("1 M. N... 100644\0".into(), "unexpected status record"),
            ("2 R. rest\0".into(), "unexpected status record"),
            ("? new\0".into(), "unexpected status record"),
            (entry("M", "b"), "unexpected status record"),
            ("1 M.".into(), "non-NUL-terminated"),
        ] {
            let error = ProposedCommit::parse(&(head.clone() + &record)).unwrap_err();
            assert!(error.contains(message), "{record:?}: {error}");
        }
        for status in ["", "# branch.head main\0", &entry("M.", "b")] {
            assert!(ProposedCommit::parse(status).is_err(), "{status:?}");
        }
    }

    #[test]
    fn is_test_file_matches_dot_test_ts_and_tsx() {
        assert!(is_test_file("src/a/foo.test.ts"));
        assert!(is_test_file("src/a/foo.test.tsx"));
        assert!(!is_test_file("src/a/foo.ts"));
        assert!(!is_test_file("src/a/foo.testing.ts"));
    }
}
