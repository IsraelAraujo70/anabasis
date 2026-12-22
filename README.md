<img src="assets/icon.svg" width="64" height="64" alt="">

# anabasis

**Declarative, language-agnostic black-box verification, model-guided concurrency fuzzing, and TLA+ trace conformance harness for backend services.**

Given a project config (`anabasis.yaml`) and data-only YAML reproduction specs, `anabasis` drives real HTTP (sequential and concurrent), chaos fault-injection, virtual clock, SQL, Redis/BullMQ, DynamoDB/SQS, log, exec, and cryptographic scenarios against isolated local instances, verifies observed runtime states against a TLA+ specification in-process via the embedded [`anabasis-everystate`](crates/everystate) engine (no JVM, no separate checker install), and produces tamper-evident Proof-Carrying PR Bundles (`pr-proof.json` / `pr-proof.md`), redacted evidence, short verdict cards, and self-contained offline dual-track replays (`replay.html` / `replay.md`).

> **Looking for Anabasis v1?** The v1.x NestJS + Prisma static extractor (`anabasis check`, `anabasis tla`, `anabasis mutate`) is preserved at git tag [`v1.2.0`](https://github.com/IsraelAraujo70/anabasis/tree/v1.2.0) and branch [`legacy/v1`](https://github.com/IsraelAraujo70/anabasis/tree/legacy/v1).

## What v2.2 does

- **Language-agnostic declarative E2E (`run`, `suite`):** Works against any backend (Python, Go, Rust, Node, Java, etc.) using pure YAML specs (`http`, `http_concurrent`, `chaos`, `clock`, `sql`, `sql_write`, `redis`, `redis_write`, `exec`, `dynamodb`, `sqs`, `compute`, `log`, `sleep`, `wait_until`) with spec `tags`, `--tag` / `--list` filtering, strict `deny_unknown_fields` validation, and single-exit secret redaction.
- **Built-in HTTP Chaos Proxy & Virtual Clock (`chaos_providers`, `type: chaos`, `type: clock`):** Zero-script loopback HTTP/1.1 fault injection (`status`, `delay`, `timeout_after_accept`, `drop`, `duplicate`, `reorder`, loopback webhook callbacks, call inspection) and deterministic virtual clock steps (`advance`, `set`, `reset` via HTTP or file).
- **TLA+ trace conformance, `observe_defaults`, coverage & synthesis (`formal:`, `synthesize`):** Projects concrete HTTP, SQL, Redis, Exec, DynamoDB, or SQS state into TLA+ observations (`"..."` partial records/functions and reusable `formal.observe_defaults` supported), checks conformance directly in-process via `everystate::conform` (zero JVM), lets a step go unobserved only if its action is listed in `formal.hidden_actions`, aggregates **TLA+ action coverage** of the observed steps with minimal `Init -> ... -> UncoveredAction` witnesses across suites, and synthesizes runnable YAML specs from counterexamples, target actions, or `suite.json` coverage gaps.
- **Model-guided concurrency fuzzer with auto-shrinking (`explore`):** Uses the embedded TLA+ model to drive coverage-guided sequential and concurrent (`http_concurrent`) traces against a live API, and asks for actions the model forbids, which the API has to refuse without changing anything; whenever a real invariant/conformance or concrete failure occurs, automatically delta-debug shrinks it to a minimal reproducible `repro-<n>.yaml` and dual-track `repro-<n>-replay.html`.
- **Before/after regression proofs (`pair`) & Formal Mutation Score (`mutant`, `mutant-suite`):** Runs 2× before / 2× after commit pairs in isolated git worktrees, and scores directories of `*.diff` mutants by separating **concrete kills** from **formal TLA+ kills** (`KilledByBoth`, `KilledByFormalOnly`, `KilledByConcreteOnly`, `Survived`) with CI gates (`--min-formal-score`, `--min-score`).
- **Product failure or environment failure, said out loud (`run`, `suite`, `replay`, `pr-proof`):** every result that did not pass carries a machine-readable `cause` (`product`, `environment`, `spec`, `limit`) and the suite summary opens with the count per cause. `suite.json` times each spec per phase (teardown, database, startup, steps, probes, formal), transient environment errors (a port still in use, a slow service) are retried with a bounded wait, and `lifecycle.reuse_environment` keeps services up between specs that need the same environment (off by default; state that anabasis resets still goes back to clean). See `examples/warm-environment`.
- **Races in Postgres on purpose (`interleave`):** A built-in proxy decides which concurrent request moves in the database, one command at a time, searches the orders with few switches and repeats the one that failed. It says so when it could not control the order. See [`examples/pg-race`](examples/pg-race).
- **Tamper-evident Proof-Carrying PR Bundles (`pr-proof`):** Compiles `suite.json` (plus optional `--baseline-suite` formal coverage deltas and `--no-formal-regression`), `pair.json`, `mutant.json`, `mutant_suite.json`, and `explore.json` into a SHA-256 signed `pr-proof.json` + GitHub-safe `pr-proof.md`, runs an automatic secret-leak redaction audit, and independently verifies integrity with `anabasis pr-proof --verify`.
- **Native Coding-Agent Onboarding & MCP Server (`setup`, `mcp`):** Auto-detects project stacks, installs the Anabasis coding-agent `SKILL.md` into `.agents/skills/anabasis/` and/or `.claude/skills/anabasis/`, writes `.mcp.json`, and serves 12 in-process redacted `anabasis_*` tools over stdio JSON-RPC 2.0 (`anabasis mcp`).
- **Isolated containers & LocalStack/AWS (`containers`, `compose`, `aws`):** Per-run or per-suite-worker (`scope: run | suite`) loopback-bound Docker containers and isolated Compose stacks with RAII `Drop` cleanup, plus zero-dependency native AWS SigV4 DynamoDB and SQS steps/probes.
- **Two tiers in one binary:**
  - **Level 1 (Plug-and-Play):** Point `anabasis.yaml` at running loopback URLs or auto-started commands (`start` + `port` + `healthcheck`), optional Postgres/Redis/reset/personas.
  - **Level 2 (Full Isolation):** Git worktrees, `flock`-locked concurrent `slots` with deterministic port offsets, Postgres template DB cloning with an unprivileged SQL role, lifecycle hooks, `--sha`, `pair`, `mutant`, `mutant-suite`, and parallel multi-slot `suite`.

## Quickstart & Live Concurrency-Race Demo

Try it immediately on [`examples/python-wallet`](examples/python-wallet) (a zero-dependency Python 3 stdlib wallet service paired with `WalletLedger.tla`):

```sh
# 1. Validate config, specs, and WalletLedger.tla without starting any service
anabasis --config examples/python-wallet/anabasis.yaml validate examples/python-wallet/specs

# 2. Run the passing suite (concrete HTTP + TLA+ conformance + action coverage & Refund witness)
anabasis --config examples/python-wallet/anabasis.yaml suite examples/python-wallet/specs --out .anabasis/suite

# 3. Compile and independently verify a tamper-evident Proof-Carrying PR Bundle
anabasis --config examples/python-wallet/anabasis.yaml pr-proof --suite .anabasis/suite/suite.json --out .anabasis/proof
anabasis pr-proof --verify .anabasis/proof/pr-proof.json

# 4. Killer showcase: fuzz server.py --buggy-race (TOCTOU double-debit window) with TLA+ guidance.
#    In ~2 seconds, `anabasis explore` catches the concurrency violation (exit 1), auto-shrinks it
#    to a minimal 1-step `repro-1.yaml`, and writes a dual-track `repro-1-replay.html`!
anabasis --config examples/python-wallet/anabasis-buggy.yaml explore \
  --spec examples/python-wallet/WalletLedger.tla \
  --cfg examples/python-wallet/WalletLedger.cfg \
  --map examples/python-wallet/action-map.yaml \
  --seed 42 --iterations 20 --concurrency 0.6 \
  --out .anabasis/explore
```

Running the exact same `explore` command against the clean [`examples/python-wallet/anabasis.yaml`](examples/python-wallet/anabasis.yaml) reaches 100% TLA+ action coverage (`4/4`) with zero bugs found (exit `0`).

## Quick Onboarding for Projects & Coding Agents (`setup` & `mcp`)

Bootstrap any repository with auto-detected config, starter spec, coding-agent skills, and native MCP wiring in one command:

```sh
# Auto-detect stack, generate anabasis.yaml + specs/health.yaml, install SKILL.md into
# both .agents/skills/anabasis/ and .claude/skills/anabasis/, and configure .mcp.json:
anabasis setup --agents both --mcp

# Start the native stdio JSON-RPC 2.0 MCP server (12 in-process `anabasis_*` tools):
anabasis mcp

# Or create a minimal config without skills/MCP:
anabasis init                   # Level 1 anabasis.yaml + specs/health.yaml
anabasis init --level 2         # Level 2 skeleton (worktrees, slots, hooks, DB template)
```

See [`examples/moneria-api/anabasis.yaml`](examples/moneria-api/anabasis.yaml) for a full Level 2 reference configuration, and [`docs/v2-contract.md`](docs/v2-contract.md) for the complete schema, `formal:` projection & `observe_defaults` guide, `chaos`/`clock` contract, and redaction guarantees.

## Install

Prebuilt binaries are published on npm, crates.io, and [GitHub Releases](https://github.com/IsraelAraujo70/anabasis/releases). `anabasis-everystate` is compiled into the binary — no Java or external checker is required.

```sh
npm install -D anabasis                 # prebuilt binary for linux/macos/windows
cargo install anabasis --locked         # or build from source (Rust 1.98+)
```

## CLI Reference

```text
anabasis init [--dir <PATH>] [--level <1|2>] [--force]
anabasis setup [--dir <PATH>] [--agents <auto|agents|claude|both|none>] [--mcp] [--level <1|2>] [--force]
anabasis validate [TARGET] [--no-formal]
anabasis run <SPEC> [--sha <REF>] [--out <DIR>] [--no-formal]
anabasis pair <SPEC> --before <REF> --after <REF> [--source <TEXT>]
anabasis mutant <SPEC> --mutant <PATCH> [--sha <REF>]
anabasis mutant-suite <SPEC_OR_DIR> --mutants <DIR> [--sha <REF>] [--out <DIR>] [--min-formal-score <PCT>] [--min-score <PCT>] [--budget-min <M>]
anabasis suite <DIR> [--sha <REF>] [--parallel <N>] [--budget-min <M>] [--out <DIR>] [--no-formal] [--tag <TAG>]... [--list]
anabasis replay <EVIDENCE_DIR>
anabasis down [--slot <N>]
anabasis doctor
anabasis synthesize --map <ACTION_MAP> [--spec <TLA>] [--cfg <CFG>] [--mode <counterexample|action|suite-uncovered>] [--target-action <ACTION>] [--suite <SUITE_JSON>] [--out <PATH>] [--max-states <N>] [--max-depth <N>] [--concurrent]
anabasis explore --spec <TLA> --map <ACTION_MAP> [--cfg <CFG>] [--sha <REF>] [--iterations <N>] [--max-depth <N>] [--seed <N>] [--concurrency <0..1>] [--max-bugs <N>] [--shrink-budget <N>] [--interleave <N>] [--out <DIR>]
anabasis check <MODEL.tla> [--cfg <CFG>] [--deadlock] [--workers <N>] [--timeout-s <S>] [--max-states <N>] [--out <DIR>]
anabasis check --manifest <CHECKS_YAML> [--name <NAME|PATTERN>]... [--tag <TAG>]... [--exclude-tag <TAG>]... [--dir <DIR>]... [--shard <K/N>] [--jobs <N>] [--workers <N>] [--timeout-s <S>] [--max-states <N>] [--budget-min <M>] [--out <DIR>]
anabasis pr-proof [--verify <PATH>] [--suite <JSON>] [--baseline-suite <JSON>] [--pair <JSON>]... [--mutant <JSON>]... [--mutant-suite <JSON>]... [--explore <JSON>] [--sha <REF>] [--title <TEXT>] [--no-formal-regression] [--out <DIR>]
anabasis mcp
```

### Model checking (`check`)

`anabasis check` runs TLA+ models on the built-in checker (no Java, no
`anabasis.yaml`). One model must hold, and a violation prints the
counterexample step by step. A manifest lists models and what each is expected
to find, so a model written to catch a bug is held to catching it:

```yaml
version: 1
checks:
  - { name: wallet-ledger, spec: WalletLedger.tla, expect: pass }
  - name: wallet-ledger-no-guard
    spec: WalletLedgerNoGuard.tla
    expect: { violates: AvailableNeverNegative }
```

An expected violation that passes, or is violated by another invariant, fails
(exit `1`); a time or state limit exits `2` and is never a pass. See
[`examples/python-wallet/checks.yaml`](examples/python-wallet/checks.yaml) and
the manifest reference in [`docs/v2-contract.md`](docs/v2-contract.md) §6.4.

Global flags: `--config <PATH>` (`ANABASIS_CONFIG`), `--workdir <PATH>` (`ANABASIS_WORKDIR`), `--repo <PATH>` (`ANABASIS_REPO`), `--slots <N>` (`ANABASIS_SLOTS`).

### Exit Codes

| Exit Code | Meaning | `run` / `suite` | `pair` / `mutant` / `mutant-suite` | `explore` | `pr-proof` | `doctor` | `init` / `setup` / `validate` / `synthesize` / `replay` / `down` / `mcp` |
|---|---|---|---|---|---|---|---|
| `0` | Success / Proven | `Pass` / All `Pass` | `Valid` / `Kills` / Gates met | No bugs found | `verified` / valid | `healthy: true` | Valid / Completed |
| `1` | Behavior Failure | `Fail` / `Flaky` | Failed verdict / gate missed / `Flaky` | ≥1 bug discovered | `failed` / `failed_audit` / tampered | `healthy: false` | — |
| `2` | Inconclusive / Env Error | `Inconclusive` / `NotRun` | `Inconclusive` / budget expired | All inconclusive | `inconclusive` | — | — |
| `3` | Invalid Input / Config / Refused | CLI, config, or spec error | CLI, config, spec, refused patch, bad threshold | CLI, config, bad TLA+/map | CLI, missing/corrupt input, bad flags | Invalid config | CLI, existing file without `--force`, invalid config/spec/TLA+/evidence |

`check` uses the same codes: `0` every check as expected, `1` a result differs from its expectation, `2` a time/state limit stopped a check, `3` invalid manifest, spec or configuration (or a selector that matches nothing).

## GitHub Action

Use `IsraelAraujo70/anabasis@v2.2.2` in CI to validate configs/models, run suites, compile & verify Proof-Carrying PR Bundles, run `explore` / `mutant-suite` / `doctor`, write Markdown summaries to `$GITHUB_STEP_SUMMARY`, and automatically upload replays and proof artifacts:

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
      - uses: IsraelAraujo70/anabasis@v2.2.2
        with:
          command: validate
          working-directory: examples/python-wallet
          target: specs
      - id: suite
        uses: IsraelAraujo70/anabasis@v2.2.2
        with:
          command: suite
          working-directory: examples/python-wallet
          target: specs
          upload-replays: 'true'
          artifact-name: anabasis-replays
      - uses: IsraelAraujo70/anabasis@v2.2.2
        with:
          command: pr-proof
          working-directory: examples/python-wallet
          args: --suite ${{ steps.suite.outputs.out-dir }}/suite.json
          upload-replays: 'true'
          artifact-name: anabasis-pr-proof
```

Inputs: `command` (`suite` | `run` | `validate` | `pr-proof` | `explore` | `mutant-suite` | `check` | `doctor`), `target`, `config`, `args`, `working-directory`, `package`, `upload-replays`, `artifact-name`.
Outputs: `exit-code`, `outcome`, `report`, `out-dir`.

## Repository Layout

```text
crates/anabasis        v2 CLI and library (config, spec/, runner/, chaos/, lifecycle/, containers, aws, formal/, synthesize/, explore/, interleave/, pair, mutant, mutant_suite/, suite/, pr_proof/, replay, mcp, setup)
crates/everystate      vendored TLA+ model checker & trace conformance engine (`anabasis-everystate`)
examples/python-wallet runnable Level 1 Python 3 stdlib API (with opt-in --buggy-race) + WalletLedger.tla + specs + action-map.yaml
examples/moneria-api   Level 2 reference anabasis.yaml template
examples/pg-race        Node service with two Postgres races, found with `interleave`
npm/                   npm launcher package + per-platform binary packaging scripts
action.yml             GitHub Composite Action for validate / run / suite / pr-proof / explore / mutant-suite / check / doctor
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
