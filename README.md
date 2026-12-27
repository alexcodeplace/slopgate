# Slopgate

A deterministic, language-neutral code-policy gate. One Rust coordinator runs shared text/structural checks and specialized adapters, applies reviewed project policy, and returns one trustworthy result.

This tree implements the pre-1.0 **0.4.0 universal-gate contract**. Do not assume a globally installed older binary has these capabilities. Use `slopgate capabilities` to inspect the selected executable, source digest and adapter contract.

## Architecture

```text
slopgate-rs: CLI and composition root
    ├── slopgate-core: configuration, discovery, scheduling, shared scanners,
    │                  bounded processes, baselines, suppressions and reporting
    └── slopgate-adapters: concrete tools and language-aware integration
              └── depends on slopgate-core, never the reverse
```

External executable adapters use a versioned JSON protocol and can be implemented in any language. Adding a language does not require inventing a new architecture or putting its compiler into the core. File discovery is not proof of parser or semantic coverage.

The authoritative contract is [universal-gate-v1](docs/specs/universal-gate-v1.md). Dependency and source boundaries are checked by the syntax-aware architecture guard. Policy changes require an ADR and owner-authorized substantive review. ADR 0004 permits the assistant to review and merge after required CI, without a second human approver. [Hosting activation](docs/architecture/activation.md) documents how the protected checks are bootstrapped and verified on GitHub.

## Build and verify

```bash
cargo build --release --locked --workspace
./target/release/slopgate-rs capabilities
cargo test --workspace --locked
cargo run --locked -p slopgate-architecture -- --root .
```

CI uses Rust 1.95.0, provisioned TypeScript 5.9.3 and ast-grep 0.45.3 for its fixture tests. Native platform tests and real compiler acceptance are separate from mocked-output parser tests. Tool installation is an explicit setup action; a scan never downloads a missing checker.

The npm distribution uses `bin/slopgate` to select a prebuilt executable under `vendor/<platform>-<arch>`. The native executable can also run directly without Node. Node is required only for the npm launcher and adapters that use Node tools. An explicit `SLOPGATE_BIN` is authoritative: a missing or recursive override is an error, not permission to use a stale fallback binary.

## Configure a project

```toml
roots = ["src"]
exts = []
skipDirs = [".git", "node_modules", "dist", "target"]
astEnabled = false
rules = ["./rules/project.json"]
fixtures = "./fixtures"
checkerConcurrency = 3

[gate]
file = ["critical", "high"]
staged = ["critical", "high"]
```

Place this at `.slopgate/config.toml`. Scan roots are repository-relative. Rule, fixture and suppression paths are configuration-directory-relative. Empty `exts` selects all files under the roots; narrow roots/extensions or exclusions when a tree contains generated/binary assets. Tests are not globally excluded. Rule-owned `scanTestFiles`, include globs and exclude globs determine each text rule's scope.

### Packs for the usual mistakes in TypeScript

`baseline = [...]` switches on shipped packs. These need `astEnabled = true` (the default) and ast-grep, and read `.ts`, `.tsx`, `.mts`, `.cts` and `.astro`:

| Pack | Reports |
|---|---|
| `as-any` | `any` in every position: cast, annotation, generic argument, default |
| `ts-suppress` | `@ts-ignore`, `@ts-expect-error` and `@ts-nocheck` where the compiler obeys them |
| `no-stubs` | "not implemented", "TODO: implement" and similar in a comment, or in an error or response |
| `eval-ban` | `eval`, `new Function` |
| `non-null-assertions` | `x!` |
| `swallowed-errors` | `.catch(() => {})`; a caught error that is only logged |
| `no-console` | `console.*` |
| `unawaited-work` | `forEach(async …)` |

An empty `catch` is reported without a pack. Test files are left alone. The first four packs also have text rules, which still serve other file types and `astEnabled = false`; a text rule cannot tell code from a sentence. In `.astro` files the frontmatter, the scripts and the expressions in the markup are read, the markup itself is not. What needs types is not guessed: `any` that comes out of a library, a missing `await`, `x as Type`, `value || 5`, an incomplete `switch`.

Do not copy shipped rules into `astRules`. An unchanged copy is loaded once; a changed one with the same ID is an error that names both files. Use `astDisable = ["rule-id"]` to switch one off, and an ID of your own for your version.

Built-in stack policies are opt-in. Astryx projects that want Slopgate to reject imports from competing UI/design systems and styling engines can enable:

```toml
stack = ["astryx-single-system"]
```

The pack enforces the design-system boundary only. Projects with a stricter component entrypoint (for example a platform adapter around Astryx) should add a project-owned rule for that local boundary.

A project-owned JSON regex pack is supported:

```json
{
  "project": [{
    "id": "project/no-placeholder",
    "severity": "high",
    "pattern": "FORBIDDEN_PLACEHOLDER",
    "resolution": "Implement the required behavior.",
    "canary": "FORBIDDEN_PLACEHOLDER",
    "negativeCanary": ["implemented behavior"],
    "scanTestFiles": true
  }]
}
```

Regex rules are line-scoped text policies, not type checking. Compatible expressions use a linear engine; advanced expressions use a bounded compatibility engine. Evaluation/resource errors make the scan incomplete. Pattern semantics, path globs and positive/negative cases must be tested. Intentional ID collisions require a reviewed `ruleOverrides = ["rule-id"]` declaration; accidental overrides fail configuration.

For structural rules, provision ast-grep and set `astEnabled = true` plus `astRules = "./rules/ast"`. The same selected files reach the structural engine regardless of language extension. A rule is written for one language; for `.astro` files that language is `typescript`. Its inspection details show what was actually scanned; discovered files are not automatically analyzed by every rule. A configured missing rule directory is an error, and so is a configuration that enables no rule and no checker.

## Specialized checks

Built-ins include `tsc`, `cargo-check`, Knip, oxlint, dependency-cruiser, jscpd, type-coverage, leakscan, ShellCheck, actionlint, typos and diff-shape. The exact configured IDs/scopes are listed by `capabilities` and `doctor`.

```toml
[checkers.tsc]
tsconfig = ["packages/api/tsconfig.json", "packages/ui/tsconfig.json"]
incremental = true
required = true
timeout = 120

[checkers.cargo-check]
required = true
timeout = 120
```

TypeScript resolves project scope through the selected compiler and checks its configured projects, not just changed files. Empty or unresolved scope cannot silently pass. Reference-containing projects require explicit `build = true`, selecting TypeScript reference/build semantics; build output and build-info topology remain TypeScript-owned in that mode. Cargo checks the configured workspace offline and locked; provision dependencies first. Required checks default to required. An explicit optional check (`required = false`) may fail without blocking, but that outcome remains visible.

oxlint adds what needs types. Install `oxlint` and `oxlint-tsgolint` in the project and name every rule here; oxlint's own configuration files are not read:

```toml
[checkers.oxlint.rules]
"typescript/no-explicit-any" = "error"
"typescript/no-non-null-assertion" = "error"
"typescript/no-unsafe-type-assertion" = "error"
"typescript/no-unsafe-assignment" = "error"
"typescript/no-unsafe-member-access" = "error"
"typescript/no-floating-promises" = "error"
"typescript/no-misused-promises" = "error"
"typescript/prefer-nullish-coalescing" = "error"
"typescript/switch-exhaustiveness-check" = "error"
```

`error` is reported as `high`, `warn` as `medium`. An edit (`--file`) is read alone and without types. A commit (`--staged`) reads its own files with types. `scan --scope repo` reads every JavaScript and TypeScript file below the roots that `exts` admits, with types; run it in CI, because only it sees that a changed type breaks a file that did not change. In a large project the types of one commit can take seconds and more than 1 GB; `types = "repository"` in `[checkers.oxlint]` leaves them to that scan, and the commit says how many rules wait. The default is `types = "commit"`.

oxlint 1.76 or newer is needed. An older or missing oxlint, a rule that did not run, an unknown rule and a file that does not parse are incomplete, not clean. So is a report above 8 MB, some 20,000 findings; read it in parts, with fewer rules or fewer `roots` at a time. Test files are left alone, and `.astro` files are left to the packs. oxlint skips files with `.min.`, `-min.` or `_min.` in their name; the result says how many. `eslint-disable` comments are ignored; an `oxlint-disable` comment is itself reported as `oxlint/disable-comment`. A finding of a pack is dropped when oxlint reports the same mistake on the same line at least as severely.

The [adapter protocol](docs/adapter-protocol.md) documents executable integrations, scopes, tiers, validation, resource limits and exact fixture contracts.

## Run the gate

```bash
# Native fast tier on one edited file.
slopgate --file src/example.py --config .slopgate/config.toml

# Commit tier, including applicable full-project checks.
slopgate --staged --config .slopgate/config.toml

# Immutable CI snapshot, human / JSON / GitHub annotation output.
slopgate scan --scope repo --tier commit --format json --config .slopgate/config.toml

# Inspect configuration, executable provenance and available checks.
slopgate doctor --config .slopgate/config.toml

# Verify rule canaries, exact project fixtures and checker parser contracts.
slopgate --self-test --config .slopgate/config.toml
```

Exit **0** means complete with no blocking findings. Exit **1** means complete with blocking policy findings. Exit **2** means configuration or required analysis was incomplete. Infrastructure failures cannot be suppressed or absorbed into a baseline. Structured output includes findings, errors and per-check coverage; an optional failure is not disguised as a completed check.

The staged gate refuses a commit when a file in it differs from the working tree, because the scan reads the working tree: partial staging, or a staged file that has since been removed. It does not stash or reset user work. Unstaged and untracked files outside the commit do not block it and are not scanned by file-scoped rules. Project-wide checks such as `tsc` still read the whole working tree, so the gate prints how many such files exist when it runs one. Config-only, lockfile-only and deletion-only changes still run applicable project checks.

## Baselines and rule proof

```bash
slopgate baseline --config .slopgate/config.toml
slopgate baseline --prune --config .slopgate/config.toml
slopgate baseline --update --config .slopgate/config.toml
```

Creation refuses an existing baseline. Pruning removes resolved allowances without absorbing new findings. Updating explicitly resnapshots current debt and requires review. Baseline occurrence counts prevent additional identical findings from inheriting an unlimited waiver. No baseline mutation may proceed from an incomplete scan. CI does not update baselines automatically.

Project rules require positive/negative canaries and an exact `expectations.json` fixture contract. Each case declares its input and complete expected finding multiset, including rule ID, engine and one-based location. Required rules have separate positive and negative witnesses. Fixture execution uses the normal file pipeline and respects the rule's own file globs. `defect record` and `harvest --check` retain the repeated-defect workflow; harvesting no longer restricts fixtures to TypeScript extensions.

## Correctness before apparent speed

The coordinator batches work, bounds concurrency, amortizes pattern/glob compilation and keeps native fast scans separate from heavy semantic checks. It needs no daemon. V1 intentionally has no external-result cache: tool-owned incremental state is safer than an unsound cache keyed only by a changed file.

```bash
python3 scripts/benchmark.py --binary target/release/slopgate-rs \
  --semantic --structural --output artifacts/performance.json
```

The benchmark records binary provenance, hardware, sample counts, medians and p95s. Native file/repository work and actual TypeScript checking are measured separately. Reviewed CI budgets fail on regressions rather than disabling checks. See [activation-complete](docs/reviews/activation-complete.md) and the [delivery evidence](docs/reviews/universal-v1-delivery.md) for executed results, live enforcement proof and measured limitations; do not treat a target latency as a universal guarantee.

## Trust boundary

Slopgate is not an adapter sandbox or proof of arbitrary behavioral correctness. Run untrusted project tools on disposable CI workers without deployment secrets. Required checks need server-side enforcement. The owner-authorized assistant may review and merge through protected PRs after CI; a second human approval is not required. Least-privileged credentials remain defense in depth, not an activation prerequisite. An agent using the administrator's identity can change the protections themselves; repository code cannot remove that authority.
