<img src="assets/icon.svg" width="64" height="64" alt="">

# anabasis

**Declarative, language-agnostic black-box verification and TLA+ trace conformance harness for backend services.**

Given a project config (`anabasis.yaml`) and data-only YAML reproduction specs, `anabasis` drives real HTTP (sequential and concurrent), SQL, Redis/BullMQ, log, and cryptographic scenarios against isolated local instances, optionally verifies observed runtime states against a TLA+ specification in-process via the embedded [`anabasis-everystate`](crates/everystate) engine (no JVM, no separate checker install), and produces redacted evidence, short verdict cards, and self-contained offline dual-track replays (`replay.html` / `replay.md`).

> **Looking for Anabasis v1?** The v1.x NestJS + Prisma static extractor (`anabasis check`, `anabasis tla`, `anabasis mutate`) is preserved at git tag [`v1.2.0`](https://github.com/IsraelAraujo70/anabasis/tree/v1.2.0) and branch [`legacy/v1`](https://github.com/IsraelAraujo70/anabasis/tree/legacy/v1).

## What v2 does

- **Language-agnostic declarative E2E (`run`, `suite`):** Works against any backend (Python, Go, Rust, Node, Java, etc.) using pure YAML specs (`http`, `http_concurrent`, `sql`, `sql_write`, `redis`, `redis_write`, `exec`, `dynamodb`, `sqs`, `compute`, `log`, `sleep`, `wait_until`) with spec `tags`, `--tag` / `--list` filtering, strict `deny_unknown_fields` validation, and single-exit secret redaction.
- **Isolated containers & LocalStack/AWS (`containers`, `compose`, `aws`):** Per-run or per-suite-worker (`scope: run | suite`) loopback-bound Docker containers and isolated Compose stacks with RAII `Drop` cleanup, plus zero-dependency native AWS SigV4 DynamoDB and SQS steps/probes.
- **TLA+ trace validation, model coverage & synthesis (`formal:`, `synthesize`):** Projects concrete HTTP, SQL, Redis, Exec, DynamoDB, or SQS state into TLA+ observations (`"..."` partial records/functions supported), checks conformance directly in-process via `everystate::conform` (zero JVM), aggregates **TLA+ action coverage** with minimal `Init -> ... -> UncoveredAction` witnesses across suites, and synthesizes runnable YAML specs from counterexamples, target actions, or `suite.json` coverage gaps.
- **Before/after regression proofs (`pair`):** Runs a spec 2× on `--before` and 2× on `--after` in isolated git worktrees to prove a bug fails before and passes after (`Valid`).
- **Mutation testing with formal kills (`mutant`):** Validates a unified diff against strict `mutant` policies and runs 2× clean + 2× mutated — killing a mutant if it breaks **either** a concrete assertion **or** TLA+ conformance.
- **Dual-track offline replay (`replay.html`, `replay.md`):** Generates a single CSP-locked HTML file showing synchronized concrete steps and formal TLA+ transitions (including inferred hidden steps and mismatch/invariant diagnostics), plus GitHub-safe Markdown (`<= 60,000` chars).
- **Two tiers in one binary:**
  - **Level 1 (Plug-and-Play):** Point `anabasis.yaml` at running loopback URLs or auto-started commands (`start` + `port` + `healthcheck`), optional Postgres/Redis/reset/personas.
  - **Level 2 (Full Isolation):** Git worktrees, `flock`-locked concurrent `slots` with deterministic port offsets, Postgres template DB cloning with an unprivileged SQL role, lifecycle hooks, `--sha`, `pair`, `mutant`, and parallel multi-slot `suite`.

## Quickstart

Try it immediately on [`examples/python-wallet`](examples/python-wallet) (a zero-dependency Python 3 stdlib wallet service paired with `WalletLedger.tla`):

```sh
# 1. Validate config, specs, and TLA+ model without starting any service
anabasis --config examples/python-wallet/anabasis.yaml validate examples/python-wallet/specs

# 2. Run the full suite (starts server.py, checks concrete HTTP + WalletLedger.tla, computes coverage)
anabasis --config examples/python-wallet/anabasis.yaml suite examples/python-wallet/specs --out .anabasis/out
```

To bootstrap a new project:

```sh
anabasis init                   # creates Level 1 anabasis.yaml + specs/health.yaml
anabasis init --level 2         # creates Level 2 skeleton (worktrees, slots, hooks, DB template)
anabasis validate specs/        # offline check of config, specs, and referenced .tla/.cfg models
```

See [`examples/moneria-api/anabasis.yaml`](examples/moneria-api/anabasis.yaml) for a full Level 2 reference configuration, and [`docs/v2-contract.md`](docs/v2-contract.md) for the complete schema, `formal:` projection guide, and redaction contract.

## Install

Prebuilt binaries are published on npm, crates.io, and [GitHub Releases](https://github.com/IsraelAraujo70/anabasis/releases). `anabasis-everystate` is compiled into the binary — no Java or external checker is required.

```sh
npm install -D anabasis                 # prebuilt binary for linux/macos/windows
cargo install anabasis --locked         # or build from source (Rust 1.98+)
```

## CLI Reference

```text
anabasis init [--dir <PATH>] [--level <1|2>] [--force]
anabasis validate [TARGET] [--no-formal]
anabasis run <SPEC> [--sha <REF>] [--out <DIR>] [--no-formal]
anabasis pair <SPEC> --before <REF> --after <REF> [--source <TEXT>]
anabasis mutant <SPEC> --mutant <PATCH> [--sha <REF>]
anabasis suite <DIR> [--sha <REF>] [--parallel <N>] [--budget-min <M>] [--out <DIR>] [--no-formal] [--tag <TAG>]... [--list]
anabasis replay <EVIDENCE_DIR>
anabasis down [--slot <N>]
anabasis doctor
anabasis synthesize --map <ACTION_MAP> [--spec <TLA>] [--cfg <CFG>] [--mode <counterexample|action|suite-uncovered>] [--target-action <ACTION>] [--suite <SUITE_JSON>] [--out <PATH>] [--max-states <N>] [--max-depth <N>] [--concurrent]
```

Global flags: `--config <PATH>` (`ANABASIS_CONFIG`), `--workdir <PATH>` (`ANABASIS_WORKDIR`), `--repo <PATH>` (`ANABASIS_REPO`), `--slots <N>` (`ANABASIS_SLOTS`).

### Exit Codes

| Exit Code | Meaning | `run` | `pair` | `mutant` | `suite` | `init` / `validate` / `replay` / `down` |
|---|---|---|---|---|---|---|
| `0` | Success / Proven | `Pass` | `Valid` | `Kills` | All `Pass` | Valid / Completed |
| `1` | Behavior Failure | `Fail` | `DoesNotFailBefore`, `DoesNotPassAfter`, `Flaky` | `Survives`, `DoesNotPassClean`, `Flaky` | Any `Fail` or `Flaky` | — |
| `2` | Inconclusive / Env Error | `Inconclusive` | `Inconclusive` | `Inconclusive` | `Inconclusive` or `NotRun` | — |
| `3` | Invalid Input / Config / Refused | CLI, config, or spec error | CLI, config, or spec error | CLI, config, spec, or refused patch | CLI, config, or invalid spec in dir | CLI, existing file without `--force`, invalid config/spec/TLA+, or invalid evidence dir |

## GitHub Action

Use `IsraelAraujo70/anabasis@v2.1.0` in CI to validate configs/models or run suites and automatically upload `replay.html` artifacts on failure:

```yaml
on: [pull_request, push]
jobs:
  verify:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v7
      - uses: actions/setup-node@v7
        with:
          node-version: 24
      - uses: IsraelAraujo70/anabasis@v2.1.0
        with:
          command: validate
          working-directory: examples/python-wallet
          target: specs
      - uses: IsraelAraujo70/anabasis@v2.1.0
        with:
          command: suite
          working-directory: examples/python-wallet
          target: specs
          upload-replays: 'true'
          artifact-name: anabasis-replays
```

Inputs: `command` (`suite` | `run` | `validate`), `target`, `config`, `args`, `working-directory`, `package`, `upload-replays`, `artifact-name`.
Outputs: `exit-code`, `outcome`, `report`, `out-dir`.

## Repository Layout

```text
crates/anabasis        v2 CLI and library (config, spec, runner, lifecycle, containers, aws, formal, synthesize, pair, mutant, suite, replay)
crates/everystate      vendored TLA+ model checker & trace conformance engine (`anabasis-everystate`)
examples/python-wallet runnable Level 1 Python 3 stdlib API + WalletLedger.tla + specs
examples/moneria-api   Level 2 reference anabasis.yaml template
npm/                   npm launcher package + per-platform binary packaging scripts
action.yml             GitHub Composite Action for validate / run / suite
docs/v2-contract.md    single source of truth for the Anabasis v2 contract
CHANGELOG.md           release history
```

## Development

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
node npm/scripts/versions.mjs
```

To run the live Postgres + Redis integration suite (`crates/anabasis/tests/live_pg_redis.rs`) against local containers:

```sh
ANABASIS_TEST_PG_ADMIN_URL="host=127.0.0.1 port=5432 user=postgres password=postgres dbname=postgres connect_timeout=5" \
ANABASIS_TEST_REDIS_PORT=6379 \
cargo test --locked --test live_pg_redis -- --nocapture
```

## License

MIT. `anabasis` includes a vendored copy of [everystate](https://github.com/mattzcarey/everystate) by Matt Carey (MIT license, copyright (c) 2026 Matt Carey; see [`crates/everystate/UPSTREAM.md`](crates/everystate/UPSTREAM.md) and [`NOTICE`](NOTICE)).
