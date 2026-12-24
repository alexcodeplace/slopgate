# ADR 0011: Release without hosted artifacts or a stored npm token

## Decision

`release.yml` moved each platform binary from its build job to the publish job with `actions/upload-artifact` and `actions/download-artifact`. The repository's Actions policy does not allow the upload action, and GitHub refuses to start a workflow that names a disallowed action. ADR 0007 recorded this rework as still to do. The policy stays as it is.

Each build leg now computes the sha256 of its staged binary, exposes it as a job output named after its platform, and saves `vendor/<platform>` with `actions/cache/save`. The key holds the run ID, the platform and the checksum, so a leg that is run again cannot be confused with its earlier attempt. The publish job restores the five entries with `actions/cache/restore`, without `restore-keys`, and stops when one is missing. `scripts/build-npm-packages.mjs --verify` then requires exactly the five expected files in `vendor/`, each with the checksum its build leg reported. The two cache actions are pinned to a full commit ID.

The workflow can also be started by hand as a rehearsal. It does everything a release does up to and including `npm publish --dry-run`. The real publish step runs only for a pushed `v*` tag. A release does the same dry run first, so it does not take a path that a rehearsal skips.

The publish job no longer uses the repository secret `NPM_TOKEN`. npm rejected the stored token with 401 on 2026-12-24, and npm write tokens expire after at most 90 days, so a stored token would fail again. The job uses npm trusted publishing instead: npm verifies the identity GitHub issues to this workflow and answers with a short-lived token for this one package. This needs npm 11.5.1 or later, so the publish job runs on Node 24 and stops on an older npm.

npm makes this exchange during a dry run too, but it only logs a refusal and carries on. The job therefore requires npm's message that the exchange succeeded, and stops without it.

## Compatibility

The published package has the same layout, launcher, platforms and provenance attestation. The five build targets and their runners are unchanged. No engine code, rule, hook, required check or hosting setting changes.

Cache entries are temporary: GitHub removes entries that have not been used for seven days, and may remove them earlier when the repository exceeds its cache limit. When only the publish job is run again after that, it stops at the missing entry and all jobs have to be run again. A failed save is only a warning in the build leg; the publish job then stops at the missing entry. No outcome of the transfer can publish an incomplete or different set of binaries.

The package owner has to register this repository and `release.yml` as trusted publisher on npmjs.com, without an environment. Until then, and after the workflow file is renamed, both a rehearsal and a release stop before publishing. npm trusts the workflow file, not a branch or tag: as with the stored token, whoever can push a changed `release.yml` to this repository can publish. The dry run also refuses a version that is already published, so a rehearsal needs a new version in `package.json`.

## Performance

The scanner, its benchmarks and its budgets are unchanged. Each release adds five small cache entries, which GitHub removes when they are no longer used. The checksum and the comparison read about 20 MB in total. The dry run packs the package once more.

## Verification

A manual start is only possible once the file is on the default branch, so the rehearsal used a temporary push trigger for the working branch. It has been removed again. Rehearsal run 51508063414 at commit e1da838 shows, on 2026-12-24:

- All five platforms built and passed their smoke test. For hours GitHub had no `macos-15` machine for the darwin-arm64 build, so that build needed several attempts. The binaries saved by earlier attempts of the same run stayed usable.
- The publish job restored all five binaries on Linux, including the Windows one, and every checksum matched. It ran Node 24.24.0 with npm 11.21.3.
- npm refused the identity exchange with "OIDC token exchange error - package not found", because the trusted publisher was not registered yet. The dry run itself still ended with exit code 0, and the job stopped as intended because npm's success message was missing.

A successful identity exchange has not been shown yet. The publish job of that run has to be repeated after the registration, and must pass before a release tag is pushed. That the publish step is skipped by its own condition when everything before it succeeds can also only be seen then.

The `--verify` command was run against a complete set, an additional file, a changed file, a missing file and missing checksums. Only the complete set passed. The release test in `crates/slopgate-rs/tests/workflow_contract.rs` named the upload action; it now requires the smoke test to come before `actions/cache/save` and `actions/upload-artifact` to be absent. A second test requires the identity check before the publish and no use of a repository secret. All required CI checks apply unchanged.

## Review authorization

On 2026-12-24 the repository owner asked for the release this workflow performs: "i also want you to release all the fixes to a new slopgate version on npm not only on github, send a subagent to do it opus high". The release cannot start without this change. ADR 0004 covers assistant review and merge after required CI passes. This record does not authorize a change to the Actions policy or any other hosting setting.
