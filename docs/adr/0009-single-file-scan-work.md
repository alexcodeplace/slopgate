# ADR 0009: A single-file scan does only the work that file needs

## Decision

Checking one edited file cost far more in preparation than in scanning, and most edits are not in a slopgate project at all. Three kinds of preparation are removed. None of them removes a check from the file being scanned.

**Hooks.** `hooks/edit-hook.sh` and `hooks/commit-hook.sh` started a JavaScript runtime to read one field of the payload, and again to start the native engine. They now read the payload, find the work tree and start the packaged engine with shell builtins. Each builtin step either decides exactly what the previous path decided or declines, and the hook then takes that path: any payload whose path is not a plain absolute first member goes to `JSON.parse`, any directory reached through a link goes to `git`, and an engine override, a recursive call, a raised priority or an unsupported platform goes through `bin/slopgate`. The hooks still contain no language or extension list. `bin/slopgate` now passes its environment to the engine explicitly, because Bun otherwise drops the recursion marker and the packaged ast-grep directory the launcher sets.

**Text rules.** Every command compiled each configured expression twice, once to validate the configuration and once to scan. `--file` now parses every expression while loading the configuration, and compiles a rule only when its globs cover the file and the file contains the rule's necessary literals. Globs without `?` no longer compile to regular expressions in any mode.

**Structural rules.** ast-grep prepares every rule it is given before it reads a file. `--file` now passes only the rules whose `files` and `ignores` lists can include the file. The selection reads path globs only, so the core gains no language knowledge. A list it does not fully understand keeps the rule. A narrowed scan counts only if ast-grep reports that it loaded exactly the selected rules and finished without any error; otherwise the scan is repeated with the complete rule directories.

`--staged`, `scan`, `baseline`, `doctor` and `--self-test` are unchanged and still load, compile and validate the complete rule set.

## Compatibility

`--file` reports the same findings with the same text, exit codes and suppression handling. Two differences are limited to rules that cannot apply to the scanned file. A structural rule file that ast-grep cannot load no longer fails the scan of a file its `files` list excludes. A text rule that parses but does not compile no longer fails the scan of a file it does not cover, or that lacks its necessary literals. Both still fail `--staged`, `scan` and `--self-test`, so a broken rule cannot reach a commit unnoticed.

ast-grep silently skips rule files that git ignores, for example when the package is installed below a home directory whose `.gitignore` excludes everything. A single-file scan reads the selected rules itself and therefore applies them there too. The other modes keep the present behaviour, which this change does not address.

An edit hook on a host without Bun or Node now checks files on Linux instead of only warning.

## Performance

Median wall time of 20 interleaved runs per case on a 16-thread Linux workstation under ordinary load. "Before" is `main` at 7c2a02d, hooks and release engine; "after" is this change:

| Case | Before | After |
|---|---|---|
| Edit outside every slopgate project | 47.8 ms | 2.7 ms |
| Edit of a file outside the configured scope | 88.5 ms | 5.4 ms |
| Edit of a checked file, 7 text and 15 structural rules | 107.5 ms | 20.4 ms |
| Edit of a checked file, 16 text and 76 structural rules | 183.9 ms | 57.0 ms |
| Bash call, commit hook | 4.1 ms | 1.9 ms |
| Bash call that only mentions a commit, commit hook | 41.8 ms | 2.2 ms |
| Tool call with a 200 KB payload, baseline guard | 50.4 ms | 7.2 ms |
| `--file` with all 20 built-in text rules, engine only | 24.2 ms | 4.0 ms |

Processor time falls in the same proportion. Full and staged scans do the same work as before.

## Verification

For every in-scope file of five real projects and their rule fixtures, 5,475 files, the findings of the new `--file` were compared with the findings the previous engine's full scan reports for that file, with all severities enabled and suppressions removed. All 298 findings matched, from 68 different rules in the largest project, and no file differed. Full scans by the two engines were identical.

Unit tests compare the glob matcher with the regular-expression translation it replaces over every short glob and path, compare single-file and complete scans for every shipped text rule, and cover rule selection, its refusals and its fallback. Acceptance tests with the real ast-grep compare `--file` with `scan` for each way of writing a path list and require a broken rule to fail every scan it can affect. `hooks/test-hooks-decisions.sh` covers each hook decision on both paths and requires the direct engine call to equal the launcher's call under Bun and under Node.

## Review authorization

On 2026-12-23 the repository owner asked how to improve performance and reduce resource use "without compromising intent or capability". Their standing instructions for assistant sessions direct that such work be carried through review and merge rather than parked behind another question. ADR 0004 covers assistant review and merge after required CI passes. The review is the assistant's own; the owner has not reviewed this change, and it is not presented as an independent approval. No specification, architecture policy, workflow, dependency or rule is changed.
