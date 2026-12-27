# ADR 0013: Read code as code in the shipped packs

## Decision

**Structural packs.** The packs `as-any`, `ts-suppress`, `no-stubs` and `eval-ban` matched lines of text, so "as good as any" in a sentence was a finding and `Map<string, any>` was not. They now have structural rules in `rules/packs/<pack>` for `.ts`, `.tsx`, `.mts`, `.cts` and `.astro`. The text rules of a pack leave these files to them. They still serve other files, and all files when `astEnabled = false`. Four new packs hold other usual mistakes that the syntax alone shows: `non-null-assertions` (`x!`), `swallowed-errors`, `no-console` and `unawaited-work` (`forEach` with an async callback). They have only structural rules, so enabling one with `astEnabled = false` is an error. The always active rule for an empty `catch` now also sees a `try` with several statements, a `catch` without a binding, a `finally` behind it and a body with only a comment. It no longer recommends to log the error. "for now" alone is no longer a stub in the structural rule: 16 of 19 findings in three public projects were remarks on finished work. The text rule for other files is unchanged.

ast-grep needs one rule per grammar, so a policy exists as `<id>-ts` and `<id>-tsx`. Both name the shared ID in their note, findings and `astDisable` use that ID, and a line is reported once for it. A reviewed `ruleOverrides` of an ID switches its structural rule off too. All shipped rules name the files of their language, so a scan of one file does not load the rules of the other grammar.

**What stays out.** A rule that needs types is not imitated: `any` that comes out of a library or `JSON.parse`, a promise that nobody waits for, a promise used as a condition, `x as Type`, `value || 5` and a `switch` that misses a member. An earlier state of this change guessed four of them from the syntax: the missing `await`, `x as Type`, `value || 5` and the `switch`. A review compared it with oxlint, which has the types: of 7 incomplete switches the guess found 4 and flagged complete ones, of 22 promise mistakes it found 6, and 198 assertions that claim nothing were reported. These rules were removed. They belong in a semantic checker.

**Astro.** ast-grep has no parser for `.astro`. It counted these files as scanned and applied no rule. An adapter now supplies a view: the frontmatter, the scripts and the expressions in the markup, each on its own line, as TypeScript. ast-grep reads the views in a temporary directory in one more process, and only when such files are selected. Findings show the line of the real file. The markup itself is not checked.

**Nothing to check is not clean.** A configuration without a rule, a checker or an adapter, a project rule pack without a rule, and a scan in which ast-grep loaded no rule end with exit 2. An empty project folder for `astRules` is allowed while shipped rules are active, because `init` creates it.

**Copies.** A project that copied shipped rules into `astRules` got only "Duplicate rule id" from ast-grep. An unchanged copy is now loaded once. Two different rules with one ID are still an error, which names both files and what to do.

**Work saved.** ast-grep got at most 16,000 bytes of file names per process and loaded all rules again for each. The limit is now 256 KiB, except on Windows, whose command line is short. A scan of a few files starts no more threads than it has files. ast-grep from `PATH` is no longer started once more to ask for its version, except where the version is part of a record. Text rules still run one file after another. A parallel scan was tried and taken out: it checked the limit on findings only after all files and held several sources in memory, for which PR #30 was refused. A shared counter would mend the first, not the second. Discovery resolves the path of a file only when it is not an ordinary file.

## Compatibility

Rule IDs, severities, configuration keys and exit codes are the same. Findings in the affected packs change in three ways. Sentences and strings are no longer reported. Forms of `any`, of `eval` and of an empty `catch` that were missed are now reported, so a project can see findings that are not in its baseline. The engine of a finding is `ast` instead of `regex`; accepted and suppressed findings stay accepted, because the old fingerprint is still recognised, with the same count. A comment over several lines is reported at its first line.

A project that has no rule and no checker fails now. That is the purpose of the change. A pack enabled together with `astEnabled = true` needs ast-grep, which such a configuration needed already.

Known false alarms, accepted because the pack is a choice: an error that a command-line tool rightly only logs, and `.catch(() => undefined)` of a schema library. Known gaps: an error answered with `null` or `[]`, and an `.astro` file whose frontmatter holds a line `---` inside a template string, which ends the frontmatter too early.

## Performance

Medians of 7 rounds in turns, with ast-grep 0.45.3 on a shared Linux x64 server that was busy with other work, so single rounds vary by a factor of two. Memory is the peak of all processes together. "Before" has the packs `no-stubs`, `ts-suppress`, `as-any`, `eval-ban`, `markers` and `debug`; "after" has the first five and the four new ones.

| | hono, 268 files | | excalidraw, 808 files | | astro, 4,256 files | |
|---|---|---|---|---|---|---|
| | before | after | before | after | before | after |
| one file, `--file` | 58 ms | 63 ms | 61 ms | 68 ms | 54 ms | 66 ms |
| two staged files | 113 ms | 131 ms | 858 ms | 894 ms | 498 ms | 539 ms |
| repository | 320 ms | 397 ms | 764 ms | 745 ms | 1293 ms | 1204 ms |
| peak memory, repository | 17 MB | 23 MB | 18 MB | 26 MB | 10 MB | 47 MB |

Only the new version reads the `.astro` files.

An earlier state without the parallel scan took 3.9 instead of 2.0 s on 128 files of 1 MiB, and 20 instead of 59 MB; this was not measured again. Parsing and matching in ast-grep is most of a repository scan.

## Verification

Each rule has positive and negative fixtures with exact lines in `.ts` and `.tsx`, and the Astro view in `.astro`; the self-test compares the complete result. A test holds the two rules of a policy equal. Unit tests cover the view with 20,000 generated files whose lines must keep their numbers, and the shared ID. Acceptance tests run the executable for a configuration that checks nothing, a missing and an empty folder, an installation without rules, the copies, the accepted findings and all five file types. The golden output of the canary file changed: `eval` in a comment and in a string is no longer reported, one `console` call is. The findings on the public repository were sampled by hand for each rule. The formatting, lint, architecture, workspace, acceptance, package and benchmark checks pass on Linux x64. Each promise named here was broken once on purpose, and a test failed. Of 118 planted mistakes the packs find 53, before 28; of 96 correct look-alikes they flag 3, before 24. Most of the other mistakes need types. macOS, Windows and arm64 have not been run; the required CI checks have to pass before the merge.

## Review authorization

A maintainer asked on 2026-12-27 for better rules, fast and light first and then without false alarms, and decided on 2026-12-27 to take out the rules named under "What stays out" and the parallel scan. Protected files changed: `docs/specs/universal-gate-v1.md` (SG-ARCH-002, SG-GATE-002, SG-RULE-001), `docs/architecture/traceability.json`, `crates/slopgate-core/src/rules/`, `rules/baseline/`, `rules/packs/`, `rules/ux/ast/` (file lists only) and `tests/acceptance/test_universal.py`. The repository owner has to confirm these before the merge; nothing here claims that this has happened. ADR 0004 covers review and merge after required CI passes. No CI, hosting setting, baseline or suppression of the repository is changed.
