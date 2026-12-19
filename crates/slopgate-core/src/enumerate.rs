//! Deterministic, fallible, language-neutral source discovery (SG-SCOPE-001).
use crate::process::run_tool;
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
    Staged,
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
        .map(|file| {
            if file.is_empty()
                || Path::new(file).is_absolute()
                || Path::new(file).components().any(|p| {
                    matches!(
                        p,
                        Component::ParentDir | Component::RootDir | Component::Prefix(_)
                    )
                })
            {
                Err(format!(
                    "git returned an invalid repository-relative path: {file:?}"
                ))
            } else {
                Ok(file.to_string())
            }
        })
        .collect()
}

/// Identify the complete proposed tree, including configuration and deletions.
/// Comparing before and after analysis detects an adapter or concurrent writer
/// that changed and staged inputs while leaving a superficially clean worktree.
pub fn staged_identity(repo_root: &Path) -> Result<String, String> {
    let result = run_tool(
        Path::new("git"),
        &["write-tree"],
        Some(repo_root),
        Some(10_000),
    );
    let identity = result.stdout.trim();
    if !result.ok
        || result.status != Some(0)
        || ![40, 64].contains(&identity.len())
        || !identity.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(format!(
            "cannot identify proposed commit tree: {} {}",
            result.error.unwrap_or_default(),
            result.stderr
        ));
    }
    Ok(identity.to_string())
}

/// Conservative v1 snapshot policy. Checking an internally inconsistent
/// worktree is not evidence about the index. Never stash or rewrite user files.
pub fn require_consistent_staged_tree(repo_root: &Path) -> Result<(), String> {
    let dirty = git_paths(repo_root, &["diff", "--name-only", "-z", "--no-ext-diff"])?;
    if !dirty.is_empty() {
        return Err(format!("staged snapshot is inconsistent: {} tracked path(s) have unstaged changes; stage or separately commit them before checking", dirty.len()));
    }
    let untracked = git_paths(
        repo_root,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )?;
    if !untracked.is_empty() {
        return Err(format!("staged snapshot contains {} untracked analysis input(s); stage them or explicitly exclude generated files", untracked.len()));
    }
    Ok(())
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
        EnumerateMode::Staged => {
            let files = git_paths(
                &root,
                &[
                    "diff",
                    "--cached",
                    "--name-only",
                    "--diff-filter=ACMR",
                    "--no-ext-diff",
                    "-z",
                ],
            )?;
            let mut candidates = Vec::new();
            for file in files {
                if applicable(ctx, &file) {
                    candidates.push(file);
                }
            }
            let mut selected = Vec::new();
            validate_chunked(&root, &candidates, &mut selected, None)?;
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
                // The walk itself stays sequential (deterministic entry order
                // and in-order IO diagnostics). Only the per-entry filesystem
                // validation is distributed, in chunks, so the first failing
                // entry in walk order is still the reported one; the
                // one-million-file bound is enforced per entry inside chunk
                // validation, in the same order as the sequential loop.
                // (WALK_CHUNK lives at module scope so tests observe it.)
                let mut chunk: Vec<String> = Vec::with_capacity(WALK_CHUNK);
                let mut walk_error: Option<String> = None;
                for entry in WalkDir::new(configured).into_iter().filter_entry(|entry| {
                    !(entry.file_type().is_dir()
                        && entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| ctx.skip_dirs.contains(name)))
                }) {
                    // Per-entry processing, isolated so an in-walk failure
                    // (enumeration error, root mismatch, non-UTF-8 path) can
                    // flush the pending chunk before propagating: chunk
                    // entries precede this one in walk order, so their
                    // diagnostics must win, exactly like the sequential
                    // per-entry loop in the reference implementation.
                    let outcome = (|| -> Result<(), String> {
                        let entry =
                            entry.map_err(|error| format!("source enumeration failed: {error}"))?;
                        if entry.file_type().is_dir() {
                            return Ok(());
                        }
                        let rel = entry
                            .path()
                            .strip_prefix(&ctx.repo_root)
                            .map_err(|error| format!("source root mismatch: {error}"))?;
                        let rel = path_to_posix(rel)?;
                        if !applicable(ctx, &rel) {
                            return Ok(());
                        }
                        chunk.push(rel);
                        if chunk.len() >= WALK_CHUNK {
                            // Clear the chunk BEFORE propagating a flush
                            // failure. The error handler below re-validates
                            // the pending chunk so earlier diagnostics win;
                            // a flushed chunk left pending would have its
                            // passing entries validated and pushed into
                            // `selected` a second time, and near the bound
                            // that re-push could cross the limit and swap
                            // the flush's own (earliest) validation error
                            // for the bound error. The sequential reference
                            // loop never re-validates flushed entries.
                            let flush = validate_chunked(
                                &root,
                                &chunk,
                                &mut selected,
                                Some(MAX_SOURCE_FILES),
                            );
                            chunk.clear();
                            flush?;
                            if selected.len() > MAX_SOURCE_FILES {
                                return Err(MAX_SOURCE_FILES_ERROR.into());
                            }
                        }
                        Ok(())
                    })();
                    if let Err(error) = outcome {
                        // Report the earliest diagnostic in walk order:
                        // validate pending (earlier) entries first; if they
                        // are clean, the in-walk error itself is earliest.
                        match validate_chunked(&root, &chunk, &mut selected, Some(MAX_SOURCE_FILES))
                        {
                            Err(chunk_error) => walk_error = Some(chunk_error),
                            Ok(()) if selected.len() > MAX_SOURCE_FILES => {
                                walk_error = Some(MAX_SOURCE_FILES_ERROR.into());
                            }
                            Ok(()) => walk_error = Some(error),
                        }
                        break;
                    }
                }
                if let Some(error) = walk_error {
                    return Err(error);
                }
                if !chunk.is_empty() {
                    validate_chunked(&root, &chunk, &mut selected, Some(MAX_SOURCE_FILES))?;
                }
                if selected.len() > MAX_SOURCE_FILES {
                    return Err(MAX_SOURCE_FILES_ERROR.into());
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

/// The discovery bound is part of the walk-mode contract; the message is
/// fixed and callers/tests match it exactly.
///
/// The bound and the walk chunk shrink under `cfg(test)` so their
/// interaction is reachable with fixture-sized directories (a
/// one-million-file fixture is not viable in unit tests). The override
/// applies only to this crate's own test build — dependent crates and
/// integration tests compile the lib without `cfg(test)`, so the
/// production values are unchanged. Ordinary walk-mode fixtures in
/// this crate's tests must stay below `MAX_SOURCE_FILES` applicable
/// files; the R5 flush-restructure fixture below deliberately
/// EXCEEDS the bound (104 applicable files vs 100) — that is the
/// interaction under test, not an oversight. The exact-boundary
/// walk test likewise sits at exactly 100 (must succeed) and then
/// 101 (must fail) deliberately.
#[cfg(not(test))]
const MAX_SOURCE_FILES: usize = 1_000_000;
#[cfg(not(test))]
const WALK_CHUNK: usize = 4096;
#[cfg(test)]
const MAX_SOURCE_FILES: usize = 100;
#[cfg(test)]
const WALK_CHUNK: usize = 8;
const MAX_SOURCE_FILES_ERROR: &str = "source enumeration exceeds one million files";

/// Validate discovered paths in bounded parallel chunks. Results are merged in
/// input order, so the first failing path in walk order is the one reported and
/// passing paths extend `selected` in order — identical observable behavior to
/// the sequential per-entry loop, minus serialized canonicalize syscalls.
/// Small selections stay sequential to avoid thread-spawn overhead.
///
/// `limit` reproduces the reference loop's per-entry bound check: after each
/// push, crossing `limit` returns the bound error immediately, so a crossing
/// at entry k outranks validation failures at later entries, while an earlier
/// entry's validation failure still outranks the crossing. Walk mode passes
/// Some(MAX_SOURCE_FILES); staged mode has no bound in the reference and
/// passes None.
fn validate_chunked(
    root: &Path,
    candidates: &[String],
    selected: &mut Vec<String>,
    limit: Option<usize>,
) -> Result<(), String> {
    const PARALLEL_THRESHOLD: usize = 32;
    if candidates.len() < PARALLEL_THRESHOLD {
        for rel in candidates {
            validate_source(root, rel)?;
            selected.push(rel.clone());
            if limit.is_some_and(|max| selected.len() > max) {
                return Err(MAX_SOURCE_FILES_ERROR.into());
            }
        }
        return Ok(());
    }
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(candidates.len());
    let results =
        crate::checkers::shared::map_limit(candidates, workers, |rel| validate_source(root, rel));
    for (rel, result) in candidates.iter().zip(results) {
        result?;
        selected.push(rel.clone());
        if limit.is_some_and(|max| selected.len() > max) {
            return Err(MAX_SOURCE_FILES_ERROR.into());
        }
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
    fn staged_mode_empty_in_non_git_dir() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        assert!(super::list_source_files(&ctx, EnumerateMode::Staged).is_err());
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

        let mut got = list_source_files(&ctx, EnumerateMode::Staged);
        got.sort();
        assert_eq!(got, vec!["src/a/foo.test.ts", "src/a/foo.ts"]);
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

        let got = list_source_files(&ctx, EnumerateMode::Staged);
        assert!(got.is_empty(), "staged deletion leaked into scan: {got:?}");
    }

    /// A path staged with content but removed from the working tree is still
    /// listed: the index carries content that is about to be committed, so
    /// dropping it here would gate nothing while reporting success.
    #[test]
    fn staged_mode_lists_added_path_removed_from_working_tree() {
        let dir = tempfile::tempdir().unwrap();
        write_tree(dir.path());
        let ctx = fixture_ctx(dir.path());

        git_init_commit(dir.path(), &["src/a/foo.ts"]);
        fs::write(dir.path().join("src/staged-then-gone.tsx"), "// content").unwrap();
        git(dir.path(), &["add", "src/staged-then-gone.tsx"]);
        fs::remove_file(dir.path().join("src/staged-then-gone.tsx")).unwrap();

        assert!(super::list_source_files(&ctx, EnumerateMode::Staged).is_err());
    }

    #[test]
    fn is_test_file_matches_dot_test_ts_and_tsx() {
        assert!(is_test_file("src/a/foo.test.ts"));
        assert!(is_test_file("src/a/foo.test.tsx"));
        assert!(!is_test_file("src/a/foo.ts"));
        assert!(!is_test_file("src/a/foo.testing.ts"));
    }

    /// Maintainer review issue 4 (diagnostic order): a dangling symlink
    /// pending chunk validation plus a non-UTF-8 filename later in the walk
    /// must report whichever entry the filesystem hands over first — the
    /// earliest failure in walk order, matching the sequential reference
    /// loop. Pre-fix, the in-walk error preempted the pending chunk.
    #[cfg(unix)]
    #[test]
    fn walk_reports_earliest_failure_in_walk_order() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        std::os::unix::fs::symlink(dir.path().join("missing.ts"), src.join("dangling.ts")).unwrap();
        let bad = OsStr::from_bytes(b"bad\xff.ts");
        fs::write(src.join(bad), "const x = 1;\n").unwrap();
        let ctx = fixture_ctx(dir.path());

        // readdir order is filesystem-dependent: determine which of the two
        // entries the walk visits first, then require the matching error.
        let mut dangling_first = false;
        for entry in WalkDir::new(&src) {
            let name = entry.unwrap().file_name().to_owned();
            if name == OsStr::new("dangling.ts") {
                dangling_first = true;
                break;
            }
            if name.as_bytes() == b"bad\xff.ts" {
                break;
            }
        }

        let message =
            super::list_source_files(&ctx, EnumerateMode::Walk).expect_err("walk must fail");
        if dangling_first {
            assert!(
                message.contains("cannot be read"),
                "earlier dangling-symlink error must win: {message}"
            );
        } else {
            assert!(
                message.contains("non-UTF-8 source path"),
                "first-walked entry's error must be reported: {message}"
            );
        }
    }

    /// Review finding R5: a chunk flush failure must report the flush's own
    /// (earliest) diagnostic, not a bound error manufactured by re-validating
    /// the already-flushed chunk. Pre-fix, `validate_chunked(...)?`
    /// propagated before `chunk.clear()`, so the walk's error handler
    /// re-validated the flushed chunk: its passing entries were pushed into
    /// `selected` a second time and, near the bound, that re-push crossed
    /// the limit and swapped the failing entry's validation error for the
    /// bound error. The sequential reference loop never re-validates.
    ///
    /// The crate's `cfg(test)` constants shrink the bound to 100 and the
    /// walk chunk to 8 so the interaction is fixture-sized. readdir order
    /// is filesystem-dependent (measured on this dev box's tmpfs: entries
    /// come back in REVERSE creation order — a symlink created at rank 3
    /// of 104 surfaces at walk position q = 103 − rank, empirically
    /// q=100), so the failing entry's walk position q is detected first
    /// and the assertion mirrors the sequential reference contract on the
    /// actual order: q <= bound ⇒ the entry's own validation error is
    /// earliest; q > bound ⇒ the bound error. On this box the fixture
    /// (symlink inserted at creation rank 3) deterministically lands q=100,
    /// inside the divergence window (i=4, S=96: 96+4 ≤ 100 < 96+8), which
    /// is what makes the test red pre-fix here; on other filesystems the
    /// oracle still holds and the window may or may not be exercised.
    #[cfg(unix)]
    #[test]
    fn walk_flush_failure_reports_earliest_entry_not_bound() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        // A real directory inside the repo root but outside the walked source
        // root: the symlink fails validate_source with "is not a regular
        // file" (canonicalize follows the link; the target is a directory).
        let lib = dir.path().join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("marker.txt"), "x").unwrap();
        // 103 valid files + the symlink = 104 applicable entries, so the
        // failing entry's chunk is full mid-walk (the re-validation bug
        // needs a mid-walk flush; a final partial chunk propagates cleanly).
        for i in 0..103 {
            if i == 3 {
                symlink(lib.as_path(), src.join("bad.ts")).unwrap();
            }
            fs::write(src.join(format!("f{i:03}.ts")), "// x").unwrap();
        }
        let ctx = fixture_ctx(dir.path());

        // Mirror the production walk (same raw WalkDir order, same filters)
        // to locate the failing entry among applicable files.
        let mut position = 0usize;
        let mut found = false;
        for entry in WalkDir::new(&src) {
            let entry = entry.unwrap();
            if entry.file_type().is_dir() {
                continue;
            }
            let rel = entry.path().strip_prefix(dir.path()).unwrap();
            let rel = path_to_posix(rel).unwrap();
            if !applicable(&ctx, &rel) {
                continue;
            }
            if rel == "src/bad.ts" {
                found = true;
                break;
            }
            position += 1;
        }
        assert!(found, "bad.ts must appear in walk order");
        let (bound, chunk_size) = (MAX_SOURCE_FILES, WALK_CHUNK);
        eprintln!(
            "R5 fixture: bad.ts at walk position {position} (bound={bound}, chunk={chunk_size})"
        );

        let message = super::list_source_files(&ctx, EnumerateMode::Walk)
            .expect_err("the walk must fail at bad.ts");
        if position <= bound {
            // Every entry before bad.ts is valid and within the bound, so
            // bad.ts's own validation error is the earliest diagnostic.
            assert!(
                message.contains("src/bad.ts") && message.contains("is not a regular file"),
                "bad.ts's own validation error must win, got: {message}"
            );
        } else {
            // Valid entries crossed the bound before bad.ts was reached.
            assert_eq!(message, MAX_SOURCE_FILES_ERROR);
        }
    }

    fn bound_fixture(dir: &Path) {
        let src = dir.join("src");
        fs::create_dir_all(&src).unwrap();
        for i in 0..40 {
            if i == 35 {
                // A directory named like a source file fails validate_source
                // ("is not a regular file") on every platform — no symlink
                // needed, so the bound-ordering tests are portable.
                fs::create_dir(src.join("f35.ts")).unwrap();
                fs::write(src.join("f35.ts").join("inner.txt"), "x").unwrap();
            } else {
                fs::write(src.join(format!("f{i:02}.ts")), "// x").unwrap();
            }
        }
    }

    /// Discovery-bound contract: the reference loop checks the one-million
    /// bound after every push, so a crossing at entry k outranks validation
    /// failures at later entries, while an earlier entry's failure still
    /// wins. Pre-fix, chunk validation only checked the bound between
    /// 4096-entry chunks and could report a later entry's validation error
    /// instead of the bound.
    #[test]
    fn validate_chunked_sequential_enforces_bound_per_entry() {
        let dir = tempfile::tempdir().unwrap();
        bound_fixture(dir.path());
        let root = dir.path().canonicalize().unwrap();
        let rel = |name: &str| format!("src/{name}");

        let candidates = vec![rel("f00.ts"), rel("f01.ts"), rel("f02.ts")];
        let mut selected = Vec::new();
        let err = super::validate_chunked(&root, &candidates, &mut selected, Some(2))
            .expect_err("bound must fire");
        assert_eq!(err, MAX_SOURCE_FILES_ERROR);
        assert_eq!(selected.len(), 3, "bound fires at the crossing push");

        // A validation failure before the crossing entry outranks the bound.
        let candidates = vec![rel("f00.ts"), rel("f35.ts"), rel("f01.ts")];
        let mut selected = Vec::new();
        let err = super::validate_chunked(&root, &candidates, &mut selected, Some(5))
            .expect_err("directory-as-file must fail validation");
        assert!(err.contains("is not a regular file"), "{err}");
        assert_eq!(selected.len(), 1);
    }

    #[test]
    fn validate_chunked_parallel_reports_bound_at_crossing_entry() {
        let dir = tempfile::tempdir().unwrap();
        bound_fixture(dir.path());
        let root = dir.path().canonicalize().unwrap();
        let candidates: Vec<String> = (0..40).map(|i| format!("src/f{i:02}.ts")).collect();

        // Limit 32: the f32 push crosses; f35 (a directory) fails validation
        // but must NOT preempt the bound — the reference order returns it at
        // the crossing push.
        let mut selected = Vec::new();
        let err = super::validate_chunked(&root, &candidates, &mut selected, Some(32))
            .expect_err("bound must fire at the crossing entry");
        assert_eq!(err, MAX_SOURCE_FILES_ERROR);
        assert_eq!(selected.len(), 33);

        // Limit 40: no crossing is possible, so f35's failure surfaces.
        let mut selected = Vec::new();
        let err = super::validate_chunked(&root, &candidates, &mut selected, Some(40))
            .expect_err("validation failure must surface when the bound is not crossed");
        assert!(err.contains("is not a regular file"), "{err}");
        assert_eq!(selected.len(), 35);
    }

    /// Boundary companion to the crossing-side pins above: both
    /// `validate_chunked` branches check with a strict `>` AFTER each push,
    /// so a selection landing EXACTLY on the bound is legal and must return
    /// Ok with the full selection — a `>=` flip would hard-error
    /// limit-adjacent trees. Sequential branch: 2 candidates, limit 2 (the
    /// mirror of the 3-candidates/limit-2 crossing pin). Parallel branch
    /// (≥32 candidates): bound_fixture's 39 valid files (f35 is the
    /// directory) with limit 39 — no crossing is possible.
    #[test]
    fn validate_chunked_allows_exact_bound() {
        let dir = tempfile::tempdir().unwrap();
        bound_fixture(dir.path());
        let root = dir.path().canonicalize().unwrap();
        let rel = |name: &str| format!("src/{name}");

        let candidates = vec![rel("f00.ts"), rel("f01.ts")];
        let mut selected = Vec::new();
        super::validate_chunked(&root, &candidates, &mut selected, Some(2))
            .expect("a selection at exactly the bound is legal");
        assert_eq!(selected.len(), 2);

        let mut candidates: Vec<String> = Vec::new();
        for i in 0..40 {
            if i == 35 {
                continue;
            }
            candidates.push(format!("src/f{i:02}.ts"));
        }
        assert_eq!(candidates.len(), 39);
        let mut selected = Vec::new();
        super::validate_chunked(&root, &candidates, &mut selected, Some(39))
            .expect("a parallel selection at exactly the bound is legal");
        assert_eq!(selected.len(), 39);
    }

    /// Walk-mode boundary contract at the cfg(test) bound
    /// (MAX_SOURCE_FILES = 100, WALK_CHUNK = 8): exactly 100 applicable
    /// files must discover clean (every bound site — the per-push checks
    /// inside `validate_chunked` and the outer flush/tail re-checks — is a
    /// strict `>`), and the 101st file must produce the fixed bound error.
    /// All fixture files are valid regular files, so the crossing case has
    /// no competing validation diagnostic and the error is deterministic
    /// in any readdir order.
    #[test]
    fn walk_selection_at_exact_bound_is_clean_and_crossing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let ctx = fixture_ctx(dir.path());
        for i in 0..100 {
            fs::write(src.join(format!("f{i:03}.ts")), "// x").unwrap();
        }
        let files = super::list_source_files(&ctx, EnumerateMode::Walk)
            .expect("discovery at exactly the bound must succeed");
        assert_eq!(files.len(), 100);
        assert!(files.iter().any(|f| f == "src/f099.ts"));

        fs::write(src.join("f100.ts"), "// x").unwrap();
        let err = super::list_source_files(&ctx, EnumerateMode::Walk)
            .expect_err("the 101st applicable file must cross the bound");
        assert_eq!(err, MAX_SOURCE_FILES_ERROR);
    }

    /// Exempt-side companion to the walk pins above: the `validate_chunked`
    /// doc states "Walk mode passes Some(MAX_SOURCE_FILES); staged mode has
    /// no bound in the reference and passes None" — so the cfg(test) bound
    /// (100 applicable files) must NOT apply to staged discovery. 101 staged
    /// applicable files (>= PARALLEL_THRESHOLD, so the parallel branch runs
    /// with limit None) must discover clean, and the SAME tree in Walk mode
    /// must still cross the bound: the contrast proves the exemption is
    /// mode-specific rather than a tree that happens to fit under the
    /// limit. A `Some(MAX_SOURCE_FILES)` flip at the staged call site would
    /// hard-error limit-adjacent staged trees (production bound: 1 000 000
    /// files) with no test noticing.
    #[test]
    fn staged_mode_ignores_the_source_file_bound() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        fs::create_dir_all(&src).unwrap();
        let ctx = fixture_ctx(dir.path());
        for i in 0..101 {
            fs::write(src.join(format!("f{i:03}.ts")), "// x").unwrap();
        }
        git(dir.path(), &["init"]);
        git(dir.path(), &["add", "src"]);

        let mut got = super::list_source_files(&ctx, EnumerateMode::Staged)
            .expect("staged mode has no bound: 101 applicable files must discover clean");
        got.sort();
        assert_eq!(got.len(), 101);
        assert!(got.iter().any(|f| f == "src/f100.ts"));

        // Same tree, Walk mode: the bound still fires. All fixtures are
        // valid regular files, so the crossing error is deterministic in
        // any readdir order (same argument as the walk pin above).
        let err = super::list_source_files(&ctx, EnumerateMode::Walk)
            .expect_err("walk mode must still enforce the bound on the same tree");
        assert_eq!(err, MAX_SOURCE_FILES_ERROR);
    }
}
