# ADR 0010: A commit check does only the work the commit needs

## Decision

After ADR 0009 the commit check was the slowest check an agent waits for. Most of its time went into starting processes and preparing rules, even when the commit contained nothing to check. Four kinds of work are removed. None of them removes a check from the commit.

**Git.** The engine asked git six to ten separate questions: twice which files differ from the working tree, twice for the tree the commit would have, once for the selected files and once for renames. It now reads one `git status --porcelain=v2`, which names the current commit and every staged entry with its modes and object IDs, and says which paths differ from the working tree. All answers therefore describe the same moment. After the checks it reads the status again, and the current commit and every staged entry must be equal. This replaces the comparison of two `git write-tree` results, because a commit and its staged entries determine the proposed tree. The second reading is skipped when nothing was checked: no selected file and no check with a wider scope. Renames are looked up only when there are findings and a baseline that might already contain them.

Neither reading takes the index lock. `git write-tree` took it twice and failed when another git command held it. `git status` would hold it by default for as long as it reads files and submodules, other git commands would fail meanwhile, and a timeout would leave the lock behind. The cost is that refreshed file times are not stored: when many unchanged files have new times, each check reads them until the next `git status`, `git add --all` or `git commit` stores the times.

The status is read as bytes, because it also names deleted files and branches. Only an added or modified file needs a UTF-8 name.

**Text rules.** Every command now builds a rule's engine when a file needs it, as `--file` has since ADR 0009. Loading the configuration still compiles every rule of the project, so an invalid one stops every command except `--file`. The built-in rules are part of the executable and cannot differ between two runs. A unit test compiles all of them instead of every start.

**Structural rules.** ADR 0009 kept the complete rule set for `--staged`, so that a broken rule cannot reach a commit unnoticed. That guarantee stays, but the sentence that `--staged` loads the complete set each time is superseded. When ast-grep has loaded every rule file without any error, slopgate records that under `~/.slopgate/cache/ast-rules`. The name of the record is a digest of

- every rule file with its path in the rule directory,
- the ast-grep and slopgate executables with their paths, sizes, file numbers and times of last change, and
- the version ast-grep reports in the project being checked, because a launcher can start another release in each project.

While that record exists, a commit check passes ast-grep only the rules that can apply to at least one staged file, with the selection, the verification and the fallback of ADR 0009. After any change the complete set is loaded again. A set that does not load completely is never recorded, so every commit check that scans files reports it, not just the first one. No record is made when a rule file was written while ast-grep loaded the set. One gap is known and accepted: a rule directory that is renamed away and back during the load, with a working copy in its place, still gets a record, because the times of its files do not change. Such a record hides the broken rule only from commits it does not concern, until the rules, ast-grep or slopgate change or the record is deleted. This is the input identity SG-PERF-002 requires. The one input outside it is an ignore file that hides rule files from ast-grep, see below. Findings are never stored. An ast-grep that is a script gets no record, because a script could run anything else for a scan.

**Hook.** `hooks/commit-hook.sh` started a JavaScript runtime to read the command. It now searches the command inside the JSON text with one expression, and only after that asks git for the project. It answers when `command` is the first member of `tool_input`, is at most 64 KB long and has no escape that could stand for white space between the two words or for a letter. Otherwise `JSON.parse` decides as before.

`scan`, `baseline`, `doctor` and `--self-test` still load and validate the complete structural rule set every time.

## Compatibility

`--staged` reports the same findings with the same text, exit codes and suppression handling. The differences are:

- `--staged` needs git 2.18 or newer, released in June 2018.
- The notice `effectiveRuleCount` counts the structural rules loaded for this commit. It can be lower than before, and is replaced by a sentence when no rule can apply.
- A staged submodule below a scanned root is reported as something that cannot be checked even if `diff.ignoreSubmodules` or the submodule's `ignore` setting hides it from `git diff`. Without such a setting it was reported already.
- With `diff.ignoreSubmodules=none`, an untracked file inside a staged submodule no longer counts as a difference from the working tree.
- An unstaged change to a file whose name is not UTF-8, or a renamed one, does not stop the check.
- Two states that the previous commands misread are read correctly. A staged file that was then deleted or moved is recognized as inconsistent even if git takes the change for a rename. With `diff.autoRefreshIndex=false`, a file with a new time and unchanged content no longer counts as changed.
- A commit made elsewhere while a check runs makes the check incomplete even if the resulting tree is the same, because the proposed commit has another parent.
- When nothing was checked, a change during the check is no longer reported, and neither is a failing rename lookup when there is nothing to look up.
- A staged object that is missing from the repository no longer makes the check incomplete. `git commit` refuses such a commit itself.
- ast-grep silently skips rule files that an ignore file covers, for example the user's global git ignore file. A set with such a file is never recorded. If the entry is added after the set was recorded, a commit check still applies the rules, as `--file` does.
- On Linux, a host without Bun or Node now checks commits instead of only warning, unless only `JSON.parse` could read the command.
- A path with conflicts is counted once in the message about inconsistent paths, and errors from git name the proposed commit. An invalid baseline, invalid suppressions or a failing rename lookup used to end a check with exit code 2 and no message. They are now reported like every other error.
- Deleting `~/.slopgate/cache/ast-rules` is always safe and costs one complete load. Without a home directory, or if it cannot be written, every commit check loads the complete set as before.

A hook that runs before a combined `git add … && git commit …` command still sees the index before the `add`, as ADR 0008 describes.

## Performance

Median wall time of 30 interleaved runs of the complete hook on a busy 16-thread Linux workstation with a load average of about 17. "Before" is `main` at cc87825, hooks and release engine; "after" is this change:

| Case | Before | After |
|---|---|---|
| Commit without a file in the configured scope | 133.8 ms | 27.4 ms |
| Commit of one file, 20 structural rules, 4 can apply | 155.5 ms | 53.0 ms |
| Commit of one file, 76 structural rules, 38 can apply | 246.6 ms | 108.3 ms |
| Commit of ten files with the same 76 rules | 255.3 ms | 138.0 ms |
| Command that only mentions a commit | 55.5 ms | 2.9 ms |

Processor time falls in the same proportion. Most of the gain comes from the hook, git and the text rules. The record adds the rest, and only after the first check with the same rules: in another run of the two one-file commits, checks that load the complete set took 51.4 and 118.7 ms and checks with a record 46.0 and 90.2 ms, compared with 127.1 and 201.7 ms before. What remains is mostly ast-grep loading the rules that can apply, about 1.3 ms for each, and three `git` calls, 10 ms each here because `git` is a wrapper script on the measured machine.

## Verification

The previous and the new release engine checked the same staged state of 729 commits from the last 60 days of three real projects, without the projects' external checkers. Each state was checked with the project's configuration and again with all severities enabled and suppressions removed, and lines that break rules were first added to 364 of them. All 1,458 pairs of checks gave the same exit code and the same complete output, 2,435 findings included, apart from the temporary directory name and the number of loaded rules, which fell from 48,872 to 27,366.

Random input built to mislead the change was compared in the same way:

- In 2,259 random repository states with partial staging, renames, conflicts, submodules, links, unusual names and git settings, six results differed. Three are hidden submodules, two are `diff.autoRefreshIndex=false`, and one is a deletion that the previous commands took for a rename. All of them are described under Compatibility.
- 3,819 checks with random structural rules, 1,133 of them with a set that does not load, agreed completely, 10,232 findings included.
- The hook's expression decided 36,395 of 80,000 payloads, each as `JSON.parse` and the previous `grep` do, and declined the rest.

Unit tests cover every kind of status record and its rejection, the comparison of two readings, each part of a record's identity, rule selection for several files, sets that do not load, every built-in text rule, and the text scanner against a plain search of every line. Acceptance tests with the real git and ast-grep cover a broken rule that every commit check has to report, the number of rules loaded for one and several files, names in another encoding, a held index lock, inputs that change during a check, and policy files that cannot be read. `hooks/test-hooks-decisions.sh` covers the new decisions of the commit hook on both paths.

## Review authorization

On 2026-12-23 the repository owner asked to "optimize the slowest check left", after a report that named the commit check as that check. Their standing instructions for assistant sessions direct that such work be carried through review and merge. ADR 0004 covers assistant review and merge after required CI passes. A separate assistant reviewed two earlier versions adversarially. In the first it found that a launcher which starts another ast-grep release in each project could make a record misleading, that names in another encoding stopped a check, that a rule rewritten during the load could be recorded, and that a pipe configured as ast-grep blocked the check. In the second it found that a first correction could leave the index lock behind, that a renamed file whose name is in another encoding still stopped a check, and the gap of a renamed rule directory. That gap is documented under Structural rules and not closed; the others are corrected here. The review is the assistants' own; the owner has not reviewed this change, and it is not presented as an independent approval. No specification, architecture policy, workflow, dependency or rule is changed.
