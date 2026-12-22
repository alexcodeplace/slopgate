# ADR 0008: Judge a staged commit by its own files

## Decision

SG-SCOPE-001 required a completely clean working tree: any unstaged change or untracked file anywhere in the repository made `--staged` incomplete (exit 2). Narrow it to the paths in the proposed commit. The gate still refuses when one of those paths differs between the index and the working tree, or was staged and then removed, because the scan reads the working tree and would judge different content. Unstaged and untracked paths outside the commit no longer refuse it.

The gate still compares the proposed tree before and after checking, and still never stashes, resets or rewrites user files. Scanning index content through an overlay stays outside v1.

## Compatibility

Commits that previously exited 2 only because of unrelated files are now checked and exit 0 or 1. No commit that was previously accepted is now refused. File-scoped rules select staged files only, so unrelated files cannot add findings to them.

Checks with a wider scope, such as `tsc` and `jscpd`, read the working tree. An unrelated local change can therefore add a finding or hide one that the commit alone would have. Policy files such as `.slopgate/config.toml` and the baseline are also read from the working tree. The gate reports how many paths lie outside the commit whenever it runs a wider check. CI on a clean checkout remains the authoritative result.

A hook that runs before a combined `git add … && git commit …` command sees the index before the `add`. This decision does not change that.

## Performance

A staged scan runs one additional `git diff --cached` when the working tree has unstaged changes, and lists untracked files only when a check wider than the committed files will run. No scanning work is added.

## Verification

Unit tests cover the path comparison and the count. Acceptance tests cover partial staging, a staged file removed from the working tree, unrelated modified and untracked files containing a forbidden token, and the reported count for a project-wide check. All required CI checks apply unchanged.

## Review authorization

On 2026-12-22 the repository owner approved changing the commit check to look only at the files being committed, including this specification rule and its test. ADR 0004 covers assistant review and merge after required CI passes.
