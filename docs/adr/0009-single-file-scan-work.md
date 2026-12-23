# ADR 0009: A single-file scan does only the work that file needs

## Decision

Checking one edited file cost far more in preparation than in scanning, and most edits are not in a slopgate project at all. Three kinds of preparation are removed. None of them removes a check from the file being scanned.

**Hooks.** `hooks/edit-hook.sh` and `hooks/commit-hook.sh` started a JavaScript runtime to read one field of the payload, and again to start the native engine. They now read the payload, find the project and start the packaged engine with shell builtins. Each builtin step either decides what the previous path decided or declines, and the hook then takes that path:

- A payload whose path is not a plain absolute first member of a top-level `tool_input` goes to `JSON.parse`.
- When no parent directory of the edited file has a slopgate configuration, there is nothing to check, because `git` would name one of those directories. The exceptions are a linked directory, a git directory, `GIT_DIR` and `GIT_WORK_TREE`, which can lead to another one. In those cases, and whenever a parent does have a configuration, `git` names the project as before.
- An engine override, a recursive call, a raised priority or an unsupported platform goes through `bin/slopgate`.

The hooks still contain no language or extension list. `bin/slopgate` now passes its environment to the engine explicitly, because Bun otherwise drops the recursion marker and the packaged ast-grep directory the launcher sets.

**Text rules.** Every command compiled each configured expression twice, once to validate the configuration and once to scan. `--file` now parses every expression while loading the configuration, and compiles a rule only when its globs cover the file and the file contains the rule's necessary literals. Globs without `?` no longer compile to regular expressions in any mode.

The literals come from fancy-regex's parser, while the `regex` crate matches most rules, and the two read a few constructs differently: inline flags such as `(?i)`, and counts such as `q{2}{3}` or `q{ 2 }`. Such an expression no longer gets a literal proof. This also corrects an existing defect: once a file's lines times the number of scanned files reached 4,096, which most full scans do, every command already relied on the proof and could silently skip a matching line.

**Structural rules.** ast-grep prepares every rule it is given before it reads a file. `--file` now copies the rule files whose `files` and `ignores` lists can include the file, unchanged and under their own names, to a temporary rule directory and passes only that one. They are not passed on the command line, because ast-grep then resolves linked paths differently and stops reporting unused suppressions. The selection reads path globs only, so the core gains no language knowledge. A list that is not read with certainty keeps its rule. A file that contains an ast-grep suppression is scanned with every rule, because which suppressions are unused depends on all of them. A narrowed scan counts only if ast-grep reports that it loaded exactly the selected rules and finished without any error; otherwise the scan is repeated with the complete rule directories.

`--staged`, `scan`, `baseline`, `doctor` and `--self-test` still load, compile and validate the complete rule set.

## Compatibility

`--file` reports the same findings with the same text, exit codes and suppression handling. The differences are:

- A rule that cannot apply to the scanned file no longer fails its scan when the rule itself is broken. This covers a structural rule that ast-grep cannot load, or whose identifier another rule also uses, when its path lists exclude the file; and a text rule that parses but does not compile, when it does not cover the file or the file lacks its necessary literals. All of them still fail `--staged`, `scan` and `--self-test`, so a broken rule cannot reach a commit unnoticed.
- Large files and full scans can report findings that the literal proof used to hide, as described above.
- An edit hook on a Linux host without Bun or Node now checks files instead of only warning. A payload that is not valid JSON but starts with a readable path is checked instead of skipped.
- An adapter that starts `slopgate` itself is stopped by the recursion guard under Bun too, as it already was under Node.

Older ast-grep releases such as 0.43.0 silently skip rule files that an ignore file in a parent directory covers, for example when the package is installed below a home directory whose `.gitignore` excludes everything. The pinned 0.45.3 does not. A single-file scan reads the selected rules itself and therefore applies them with either release. The other modes keep the present behaviour, which this change does not address.

## Performance

Median wall time of 30 interleaved runs per case on a busy 16-thread Linux workstation with a load average of about 17. "Before" is `main` at 7c2a02d, hooks and release engine; "after" is this change:

| Case | Before | After |
|---|---|---|
| Edit outside every slopgate project | 75.6 ms | 4.3 ms |
| Edit of a file outside the configured scope | 143.9 ms | 24.1 ms |
| Edit of a checked file, 7 text and 15 structural rules | 168.5 ms | 49.8 ms |
| Edit of a checked file, 16 text and 76 structural rules | 284.0 ms | 105.9 ms |
| Bash call, commit hook | 6.9 ms | 3.2 ms |
| Bash call that only mentions a commit, commit hook | 63.1 ms | 3.3 ms |
| Tool call with a 200 KB payload, baseline guard | 79.9 ms | 10.9 ms |
| `--file` with all 20 built-in text rules, engine only | 37.7 ms | 6.1 ms |

Processor time falls in the same proportion. Each edit inside a project still includes one `git` call, 15.2 ms here because `git` is a wrapper script on the measured machine and 5.4 ms without the wrapper. An earlier version answered that question in the shell and was faster, but could disagree with `git` about unusual layouts. Full and staged scans do the same work as before.

## Verification

The previous and the new engine scanned every file below the configured roots and rule fixtures of five real projects with `--file`, with all severities enabled and suppressions removed. For all 6,586 files the exit code and the complete output were identical, 341 findings included, apart from the temporary directory name and the number of loaded rules, which fell from 299,107 to 116,676.

Everything that decides what may be skipped was compared with what it stands in for on random input built to mislead it, without a difference in the final version:

- The rule reader read 679,952 path lists in 1.8 million valid documents exactly as libyaml does, and declined the rest.
- The literal proof rejected none of 851,299 matching lines from 231,022 valid expressions.
- The payload shortcut answered 11,744 of 80,000 payloads, each as a JSON parser does, and declined the rest. Project detection agreed with the previous hook in 2,002 directories of random layouts.
- Both engines agreed on 5,002 scans with random structural rules and on 56,616 evaluations of random text rules.

Deliberately weakened copies of the first two failed the same comparison thousands of times.

Unit tests compare the glob matcher with the regular-expression translation it replaces over every short glob and path, compare single-file and complete scans for every shipped text rule, check the literal proof against the matching engine, and cover rule selection, its refusals and its fallback. Acceptance tests with the real ast-grep cover each way of writing a path list, linked paths, unused suppressions, rules named after their file, and broken and duplicate rules. `hooks/test-hooks-decisions.sh` covers each hook decision on both paths, compares project detection with `git` in every directory of its test layouts, and requires the direct engine call to equal the launcher's call under Bun and under Node. The acceptance suite now runs it, so CI covers the hooks on Linux and macOS.

## Review authorization

On 2026-12-23 the repository owner asked how to improve performance and reduce resource use "without compromising intent or capability". Their standing instructions for assistant sessions direct that such work be carried through review and merge rather than parked behind another question. ADR 0004 covers assistant review and merge after required CI passes. A separate assistant reviewed three earlier versions adversarially and found fourteen ways they could lose a finding, skip a check, misname a rule or hang. All fourteen are corrected here. The review is the assistants' own; the owner has not reviewed this change, and it is not presented as an independent approval. No specification, architecture policy, workflow, dependency or rule is changed.
