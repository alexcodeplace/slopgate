# ADR 0011: Release without hosted artifacts

## Decision

`release.yml` moved each platform binary from its build job to the publish job with `actions/upload-artifact` and `actions/download-artifact`. The repository's Actions policy does not allow the upload action, and GitHub refuses to start a workflow that names a disallowed action. ADR 0007 recorded this rework as still to do. The policy stays as it is.

Each build leg now computes the sha256 of its staged binary, exposes it as a job output named after its platform, and saves `vendor/<platform>` with `actions/cache/save`. The key holds the run ID, the platform and the checksum, so a leg that is run again cannot be confused with its earlier attempt. The publish job restores the five entries with `actions/cache/restore`, without `restore-keys`, and stops when one is missing. `scripts/build-npm-packages.mjs --verify` then requires exactly the five expected files in `vendor/`, each with the checksum its build leg reported. The two cache actions are pinned to a full commit ID.

The workflow can also be started by hand as a rehearsal. It does everything a release does up to and including `npm publish --dry-run`. The real publish step runs only for a pushed `v*` tag. A release does the same dry run first, so it does not take a path that a rehearsal skips.

The publish job keeps using the repository secret `NPM_TOKEN`. npm rejected the previous token with 401 on 2026-12-24, so it was replaced that day by a granular access token that expires on 2027-03-24. A dry run does not notice an expired token, so the job runs `npm whoami` first and stops when npm rejects the token.

npm trusted publishing, which needs no stored token, was prepared and dropped: npm registers a trusted publisher only for an account with two-factor authentication. The repository owner wrote on 2026-12-24: "i dont want 2fa".

## Compatibility

The published package has the same layout, launcher, platforms and provenance attestation. The five build targets and their runners are unchanged. No engine code, rule, hook, required check or hosting setting changes.

Cache entries are temporary: GitHub removes entries that have not been used for seven days, and may remove them earlier when the repository exceeds its cache limit. When only the publish job is run again after that, it stops at the missing entry and all jobs have to be run again. A failed save is only a warning in the build leg; the publish job then stops at the missing entry. No outcome of the transfer can publish an incomplete or different set of binaries.

The stored token has to be replaced before it expires; npm allows at most 90 days. npm has also announced that tokens which bypass two-factor authentication lose direct publishing, with January 2027 as the target. From then on a release needs trusted publishing or an approval by hand, and both need two-factor authentication. The dry run refuses a version that is already published, so a rehearsal needs a new version in `package.json`.

## Performance

The scanner, its benchmarks and its budgets are unchanged. Each release adds five small cache entries, which GitHub removes when they are no longer used. The checksum and the comparison read about 20 MB in total. The dry run packs the package once more.

## Verification

A manual start is only possible once the file is on the default branch, so the rehearsal used a temporary push trigger for the working branch. It has been removed again. Rehearsal run 51508063414 at commit e1da838 shows, on 2026-12-24:

- All five platforms built and passed their smoke test. For hours GitHub had no `macos-15` machine for the darwin-arm64 build, so that build needed several attempts. The binaries saved by earlier attempts of the same run stayed usable.
- The publish job restored all five binaries on Linux, including the Windows one, and every checksum matched. It ran Node 24.24.0 with npm 11.21.3.
- That run still used trusted publishing, and stopped before publishing because npm refused it. The dry run of the package itself passed.

The new token was checked against npm on 2026-12-24: `npm whoami` answers with the package owner. The token has not been used by this workflow yet; the first release shows that.

The `--verify` command was run against a complete set, an additional file, a changed file, a missing file and missing checksums. Only the complete set passed. The release test in `crates/slopgate-rs/tests/workflow_contract.rs` named the upload action; it now requires the smoke test to come before `actions/cache/save` and `actions/upload-artifact` to be absent. A second test requires the token check and the dry run before the publish. All required CI checks apply unchanged.

## Review authorization

On 2026-12-24 the repository owner asked for the release this workflow performs: "i also want you to release all the fixes to a new slopgate version on npm not only on github, send a subagent to do it opus high". The release cannot start without this change. ADR 0004 covers assistant review and merge after required CI passes. This record does not authorize a change to the Actions policy or any other hosting setting.
