# ADR 0014: oxlint as a checker

## Decision

**A checker for what needs types.** ADR 0013 leaves out every rule that needs types. oxlint with oxlint-tsgolint has them. The new checker `oxlint` works like the Knip checker: it runs the project's own executable, reads its JSON report and installs nothing.

The rules stand in `[checkers.oxlint.rules]` and are passed on as they are. oxlint's own configuration files are not read, so that a check cannot be weakened beside the reviewed configuration. The adapter compares what oxlint says it did with what was asked. These cases are incomplete, not clean: no executable, a version below 1.76, no rule, an unknown rule, fewer files or rules than asked, and a message without a rule, such as a syntax error. What oxlint did find is still reported beside such an error.

**Versions below 1.76 are refused.** Called with `--no-ignore` they drop every finding with types and still count these rules as run. The version is read from the package in `node_modules`, which starts no process.

**Three scopes.** An edit is read alone and without types, for the reason in the section on performance; the result says how many rules wait. A commit reads its own files with types: oxlint-tsgolint loads the project they belong to, so their types are right. A scan of the repository in the commit tier reads every JavaScript and TypeScript file below the roots that `exts` admits, with types.

A commit check of the staged files cannot see one thing: an unchanged file that a changed type breaks. Only the repository scan does, so it has to run in CI. SG-ARCH-003 did not allow the narrower check and is changed for it. The cost decided: on a project of 808 files two staged files take 0.42 s and 136 MB in oxlint with types, the whole project 3.2 s, 10.9 s of processor time and about 600 MB. Because types come from the working tree, a commit check says how many unstaged paths exist, like any check that reads the project.

**Comments do not switch it off.** `eslint-disable` is ignored through oxlint's option `respectEslintDisableDirectives`. `oxlint-disable` has no such option, so the comment itself is the finding `oxlint/disable-comment`, in every file oxlint reads. An exception belongs in the reviewed suppressions.

**Nothing twice, nothing taken back.** After a complete run a checker may withdraw a finding of the shared engines that it reports itself on the same line. Its silence withdraws nothing. No shipped rule guesses what needs types, so an edit reports nothing that the commit takes back.

**Threads.** `checkerConcurrency` limits oxlint through `--threads` and oxlint-tsgolint, which has no option, through `GOMAXPROCS`. Both can work at once, so the bound holds for each of them.

**Limits.** An oxlint-tsgolint that ends with success and prints nothing cannot be told from clean code: the count of rules in oxlint's report is taken before linting, and no other field says that a rule with types ran. `value || 5` on a plain number is not seen by any rule, because `prefer-nullish-coalescing` looks only at values that can be null or undefined. oxlint reads the scripts of `.astro` files but not the expressions in their markup, so these files stay with the packs. A `tsconfig.json` that TypeScript 7 rejects, for example with `baseUrl` or `moduleResolution: node10`, always ends incomplete.

## Compatibility

Nothing changes for a project that does not name the checker. In a project that adds it, findings move from the ID of a pack to `oxlint/<rule>`, so entries in its baseline for these lines no longer match and need a reviewed update. Fixture contracts prove the project's own rules and are run without oxlint. Existing checkers keep their tier, scope and findings.

## Performance

Measured by a reviewer on a project of 808 files, on a shared Linux server, medians of 11 rounds, memory of all processes together. The first three rows are oxlint alone, called directly. The last three are slopgate in an earlier state of this change.

| | time | memory |
|---|---|---|
| oxlint, one file without types | 174 ms | |
| oxlint, one file with types | 439 ms | |
| oxlint, two files with types | 0.42 s | 136 MB |
| slopgate, one file, packs only | 89 ms | 6 MB |
| slopgate, one file, packs and oxlint | 190 ms | 38 MB |
| slopgate, the project with types | 3.2 to 3.9 s | about 600 MB |

On a smaller project of 360 files one file with types took 834 ms and without types 127 ms. A save should not take more than a quarter of a second longer, so types wait for the commit. With `GOMAXPROCS=2` the whole project took 4.7 s, 8.5 instead of 10.9 s of processor time and 37 instead of 93 threads, with the same memory. The state recorded here has not been measured as a whole. No scan without the checker starts another process.

## Verification

The parser fixture is a report of oxlint 1.99.0. Unit tests cover the reading and refusing of reports, the versions, the comments, the configuration that is passed on, the split of long file lists and which structural findings give way. Acceptance tests run the executable with a stand-in that keeps oxlint's contract: the missing and the old tool, the files, types and threads of an edit, a commit and a project, missing types, comments and duplicates. One acceptance test uses the real oxlint and oxlint-tsgolint. `scripts/provision-test-tools.mjs` installs both at pinned versions, so this test runs in the hosted CI on Linux and macOS. The state recorded here has to pass all required CI checks before it is merged.

## Review authorization

A maintainer asked on 2026-12-27 for oxlint support, fast and light first and then without false alarms, and decided on 2026-12-27 that a commit checks its own files and the gate the whole project. Protected files changed: `docs/specs/universal-gate-v1.md` (SG-ARCH-003, SG-PERF-001), `docs/architecture/traceability.json`, `scripts/provision-test-tools.mjs`, `rules/baseline/fixtures/checker-outputs/oxlint.json` and its expected result, and `tests/acceptance/test_universal.py`. The repository owner has to confirm these before the merge; nothing here claims that this has happened. ADR 0004 covers review and merge after required CI passes. No workflow, hosting setting, baseline or suppression of the repository is changed.
