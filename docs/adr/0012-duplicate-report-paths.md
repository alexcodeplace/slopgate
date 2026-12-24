# ADR 0012: Name duplicated files from the repository root and answer more hook calls in the shell

## Decision

**Duplicate reports.** The jscpd adapter took the file names of a report as repository paths. jscpd 5 names each file relative to the scanned root it lies in, so with the roots `apps/web/src` and `packages/ui/src` a finding said `Card.tsx:39` and could mean either project. The reader had to search for the file, the report had no source line, and two files could share one name in the baseline. The adapter now asks jscpd for absolute names with `--absolute`, which jscpd 3, 4 and 5 support, and reports them relative to the repository, also when the repository is reached through a link. A file outside the repository keeps its absolute name. The other file, its lines and the length of the copy are no longer cut off at 90 characters, because a cut path cannot be opened.

**Baseline guard.** `hooks/baseline-guard.sh` started a JavaScript runtime for every tool call that contained the word `slopgate`, for example each command in a folder with that name. Every pattern of the guard also needs `baseline` or `suppressions`. A call without them is now answered in the shell, like a call without `slopgate`. A payload that writes a letter as a JSON escape still goes to the guard.

## Compatibility

The same copies are found. The file, the source line and the text of a `jscpd-clone` finding change for projects that use jscpd 5, so accepted entries of that rule no longer match and are reported again. With jscpd 3 and 4 the names were already correct; there only findings whose text was cut off change. No project can have relied on the old names to open a file.

The guard blocks the same calls with the same text and the same record.

## Performance

A tool call that mentions slopgate without naming a baseline or suppression file took a median of 236.6 ms before and 19.6 ms after (minimum 112.9 and 4.2 ms) in 15 interleaved runs on a 16-thread Linux workstation with a load average of about 85. Duplicate detection does the same work as before.

## Verification

Unit tests run the adapter with an executable that names files the way jscpd 5 does, with and without `--absolute`, for two roots, and check the file, line, source line and text. They also cover a linked repository and a file outside it. The engine built from this change was run with the real jscpd 5.2.1 on a project with two roots. The old and the new guard gave the same exit code and text for 260 generated payloads, 18 of them blocked. `hooks/test-hooks-decisions.sh` checks that a call which only mentions slopgate needs no runtime and that an escaped letter is still blocked. All required CI checks apply.

## Review authorization

On 2026-12-24 the repository owner asked to fix the duplicated code that slopgate reports in one of their projects, and whether anything is left to optimize. The wrong names were found while doing the first, the guard while measuring the second. ADR 0004 covers assistant review and merge after required CI passes. The review is the assistant's own and is not presented as an independent approval. No specification, architecture policy, workflow, dependency or rule is changed.
