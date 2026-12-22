# ADR 0007: Stop uploading the performance report as a hosted artifact

## Decision

Remove the `actions/upload-artifact` step from the `Slopgate performance` job in `.github/workflows/ci.yml`. The repository's Actions policy no longer allows that action, and GitHub rejects a whole workflow at startup when any step names a disallowed action. Every required check in `CI` was therefore unable to start. No other step, job, trigger, permission or budget changes.

## Compatibility

Required check names and their conditions are unchanged. Nothing in the repository downloads the `slopgate-performance` artifact. `release.yml` still uses artifact upload and download to move platform binaries between its jobs. It runs only on version tags, is not changed here, and cannot start under the same policy until it is reworked.

## Performance

The benchmark command, its fixtures and its enforced budgets are unchanged. `scripts/benchmark.py` already prints the complete JSON report to standard output as well as writing it to the output file, so the measurements remain readable in the job log for the log's retention period.

## Verification

The hosted `CI` run for this pull request must start and pass every required job, including `Slopgate performance` with its budgets enforced and `Slopgate workflow lint`. A run that does not start is not a pass.

## Review authorization

On 2026-12-22 the repository owner approved removing this upload step so that the pull request can be merged through the normal protected checks. ADR 0004 covers assistant review and merge after required CI passes. This record does not waive any check or authorize any other CI or hosting change.
