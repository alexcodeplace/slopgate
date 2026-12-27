# ADR 0014: oxlint as a checker

## Decision

**A checker for what needs types.** ADR 0013 leaves out every rule that needs types. oxlint with oxlint-tsgolint has them. The new checker `oxlint` works like the Knip checker: it runs the project's own executable, reads its JSON report and installs nothing.

The rules stand in `[checkers.oxlint.rules]` and are passed on as they are. oxlint's own configuration files are not read, so that a check cannot be weakened beside the reviewed configuration. The adapter compares what oxlint says it did with what was asked. These cases are incomplete, not clean: no executable, a version below 1.76, no rule, an unknown rule, fewer files or rules than asked, and a message without a rule, such as a syntax error. What oxlint did find is still reported beside such an error.

A report above the output limit of 8 MB, some 20,000 findings, is incomplete too. A cut report is not shown as if it were whole; the error says to read it in parts, with fewer rules or roots. oxlint's `github` format is less than half as long and keeps the counts that the adapter compares, but it leaves out the help text, needs a parser of its own and only moves the limit.

**Versions below 1.76 are refused.** Called with `--no-ignore` they drop every finding with types and still count these rules as run. The version is read from the package in `node_modules`, which starts no process.

**Three scopes.** An edit is read alone and without types, for the reason in the section on performance; the result says how many rules wait. A commit reads its own files with types: oxlint-tsgolint loads the project they belong to, so their types are right. A scan of the repository in the commit tier reads every JavaScript and TypeScript file below the roots that `exts` admits, with types.

A commit check of the staged files cannot see one thing: an unchanged file that a changed type breaks. Only the repository scan does, so it has to run in CI. SG-ARCH-003 did not allow the narrower check and is changed for it. The cost decided: on a project of 808 files two staged files take 0.5 s and 88 MB in oxlint with types, the whole project 3.1 s, 7.2 s of processor time and 595 MB. Because types come from the working tree, a commit check says how many unstaged paths exist, like any check that reads the project.

**Types at a commit are a choice.** oxlint-tsgolint loads the whole program around a staged file, which in a large project can take seconds and more than 1 GB. With `types = "repository"` in `[checkers.oxlint]` a commit is read like an edit, without types, and says how many rules wait for the repository scan. The default `"commit"` changes nothing; any other value is incomplete.

**Comments do not switch it off.** `eslint-disable` is ignored through oxlint's option `respectEslintDisableDirectives`. `oxlint-disable` has no such option, so the comment itself is the finding `oxlint/disable-comment`, in every file oxlint reads. An exception belongs in the reviewed suppressions.

**Nothing twice, nothing taken back.** After a complete run a checker may withdraw a finding of the shared engines that it reports itself on the same line, at least as severely. A more severe one stays, so a rule set to `warn` does not weaken the gate. Its silence withdraws nothing. No shipped rule guesses what needs types, so an edit reports nothing that the commit takes back.

**Threads.** `checkerConcurrency` limits oxlint through `--threads` and oxlint-tsgolint, which has no option, through `GOMAXPROCS`. Both can work at once, so the bound holds for each of them.

**Limits.** oxlint skips files with `.min.`, `-min.` or `_min.` in their name, also when they are named to it, and has no option against it. They are not passed on, and the result says how many were not checked. An oxlint-tsgolint that ends with success and prints nothing cannot be told from clean code: the count of rules in oxlint's report is taken before linting, and no other field says that a rule with types ran. `value || 5` on a plain number is not seen by any rule, because `prefer-nullish-coalescing` looks only at values that can be null or undefined. oxlint reads the scripts of `.astro` files but not the expressions in their markup, so these files stay with the packs. A `tsconfig.json` that TypeScript 7 rejects, for example with `baseUrl` or `moduleResolution: node10`, always ends incomplete.

## Compatibility

Nothing changes for a project that does not name the checker. In a project that adds it, findings move from the ID of a pack to `oxlint/<rule>`, so entries in its baseline for these lines no longer match and need a reviewed update. Fixture contracts prove the project's own rules and are run without oxlint. Existing checkers keep their tier, scope and findings.

## Performance

Medians of 7 rounds in turns, with oxlint 1.99.0 and oxlint-tsgolint 7.1.2000, on a shared Linux x64 server that was busy with other work, so single rounds vary by a factor of two. Memory is the peak of all processes together. "oxlint" is oxlint alone with the same rules.

| | hono, 268 files | | excalidraw, 808 files | | astro, 4,256 files | |
|---|---|---|---|---|---|---|
| | slopgate | oxlint | slopgate | oxlint | slopgate | oxlint |
| one file, without types | 208 ms | 385 ms | 282 ms | 250 ms | 230 ms | 309 ms |
| one file, with types | | 420 ms | | 475 ms | | 747 ms |
| two staged files, with types | 635 ms | 633 ms | 1351 ms | 505 ms | 1333 ms | 819 ms |
| the same without the checker | 131 ms | | 894 ms | | 539 ms | |
| repository, with types | 1.1 s | 0.9 s | 4.2 s | 3.1 s | 8.1 s | 6.9 s |
| peak memory, repository | 185 MB | 196 MB | 541 MB | 595 MB | 821 MB | 847 MB |

An edit may take a quarter of a second longer than oxlint alone, not more; it takes 32 ms longer at most. Types would cost an edit up to 0.4 s more, so they wait for the commit. No scan without the checker starts another process.

## Verification

The parser fixture is a report of oxlint 1.99.0. Unit tests cover the reading and refusing of reports, the versions, the comments, the configuration that is passed on, the split of long file lists and which structural findings give way. With a stand-in they also cover where types are read and a report that does not fit. Acceptance tests run the executable with a stand-in that keeps oxlint's contract: the missing and the old tool, the files, types and threads of an edit, a commit and a project, missing types, comments and duplicates. One acceptance test uses the real oxlint and oxlint-tsgolint. The formatting, lint, architecture, workspace, acceptance, package and benchmark checks pass on Linux x64. oxlint 1.70 and 1.75 were tried and are refused; 1.76 and 1.99.0 report every planted mistake. Of 118 planted mistakes an edit finds 55 and a commit 106; of 96 correct look-alikes they flag 3 and 8. macOS, Windows and arm64 have not been run. `scripts/provision-test-tools.mjs` installs both at pinned versions, so this test runs in the hosted CI on Linux and macOS. The required CI checks have to pass before the merge.

## Review authorization

A maintainer asked on 2026-12-27 for oxlint support, fast and light first and then without false alarms, and decided on 2026-12-27 that a commit checks its own files and the gate the whole project. Protected files changed: `docs/specs/universal-gate-v1.md` (SG-ARCH-003, SG-PERF-001), `docs/architecture/traceability.json`, `scripts/provision-test-tools.mjs`, `rules/baseline/fixtures/checker-outputs/oxlint.json` and its expected result, and `tests/acceptance/test_universal.py`. The repository owner has to confirm the protected files before the merge; nothing here claims that this has happened. ADR 0004 covers review and merge after required CI passes. No workflow, hosting setting, baseline or suppression of the repository is changed.
