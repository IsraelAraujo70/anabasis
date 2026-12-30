# Anabasis Contract

> Single source of truth for `anabasis` v4. What changed since v2 is in
> [migrating to v3](migrating-to-v3.md). Everything in the CLI,
> `anabasis.yaml`, and reproduction YAML specs is English-only with no aliases
> and strict field validation (`deny_unknown_fields`).
>
> Anabasis v1 (TypeScript/Prisma static extractor) is archived at git tag
> `v1.2.0` and branch `origin/legacy/v1`.

---

## 1. Purpose & Execution Model

Anabasis checks a TLA+ model of a backend, and holds the running service to it.
`check` walks the states of the model. Given a project config (`anabasis.yaml`)
and an action map, `explore` walks the model against the service and writes each
difference as a reproduction spec. Given reproduction specs (`*.yaml`, data
only), `run` executes HTTP, SQL, Redis, log and other steps against isolated
local instances, compares the observed states with the model through the
embedded `anabasis-everystate` (`everystate::conform`) engine, and writes
redacted evidence (`steps.jsonl`, `formal.json`) and self-contained offline
replays (`replay.html`, `replay.md`).

**Frozen.** These keep working as described here, with no further development
planned: `chaos_providers` and `chaos` steps, the `clock` configuration and `clock` steps, and
`pr-proof`.

Two configuration levels are supported by the same binary:

- **Level 1 (Plug-and-Play):** Target already-running local services (`url`) or
  auto-started processes (`start` + `port` + `healthcheck`), optional Postgres
  or MySQL and Redis, optional `reset` command, configurable `personas`, and `env_guard`.
  Supports `check`, `explore`, `run`, `replay`, and `down`.
- **Level 2 (Full Isolation):** Adds a git `repo` clone, worktree management,
  concurrent `slots` with `flock` locking and deterministic port offsets,
  lifecycle hooks (`prepare`, `build`, `template`, `up`, `down`, `reset`,
  `teardown`), database template cloning with an unprivileged SQL role, and
  `mutant` patch policies. Unlocks `--sha`, `pair`, `mutant`, and
  `run <DIR> --parallel`.

---

## 2. Workspace & Module Architecture

Workspace members (one binary, `anabasis`; the other crates are libraries that are published with it,
at its version, and each one is pinned with `=` where the workspace names it):

- `crates/everystate` (`anabasis-everystate`, library name `everystate`) —
  vendored TLA+ model checker and trace conformance engine (`everystate::conform`),
  preserved intact.
- `crates/anabasis-core` (`anabasis-core`) — what is read and said without starting anything:
  `config`, `spec` (with the data of `chaos`, `interleave` and `stand_in` that a spec holds),
  `redact`, `cause`, `env_guard`, `json_match`, `markdown`, `rng`, the exit codes and the address
  of a MySQL database (`mysql_url`). It depends on no other crate of the workspace. It links the
  `mysql` and `postgres` drivers only to read an address and to tell a driver error apart.
- `crates/anabasis-flow` (`anabasis-flow`) — reads a flow file or a file of tests with `oxc` and
  writes its TLA+ model (`flow/`). Nothing is run. It depends on `anabasis-core`.
- `crates/anabasis-formal` (`anabasis-formal`) — `formal/` and `tla_check/`: the model checker
  runs and the trace of a service is held to a model. It depends on `anabasis-core`,
  `anabasis-flow` and `anabasis-everystate`.
- `crates/anabasis-interleave` (`anabasis-interleave`) — the loopback proxy of Postgres and MySQL
  that orders the database commands of concurrent requests (`interleave/`), and the MySQL session
  (`mysql_db`). It depends on `anabasis-core` only.
- `crates/anabasis-env` (`anabasis-env`) — the environment of a run: `lifecycle/` (slots,
  worktrees, databases, hooks), `containers`, `provider`, `stand_in`, `redis`, `aws`, `chaos/`, the
  shell and healthcheck helpers (`shell`) and the addresses of the services (`services`). It does
  not know what a run is, and depends on `anabasis-core` and `anabasis-interleave`.
- `crates/anabasis-runner` (`anabasis-runner`) — what runs in that environment: `runner/`,
  `flow_run/`, `suite/`, `explore/`, `synthesize/`, `mutant`, `mutant_suite/`, `pair`, `compare`,
  `replay`, `pr_proof/`, the search of `interleave` and `WorkbenchRun` (`Workbench::run_once`). It
  depends on `anabasis-core`, `anabasis-flow`, `anabasis-formal`, `anabasis-interleave` and
  `anabasis-env`, and never on the command line.
- `crates/anabasis` (`anabasis`) — the binary and a thin library: `main`, `cli`, `mcp`, `init` and
  `removed`, and a `lib.rs` that re-exports the modules of the crates above under the paths they
  had (`anabasis::config`, `anabasis::runner`, `anabasis::lifecycle`, `anabasis::tla_check`, ...).
  The paths that existed stay valid. One difference for a library user: `run_once` is a method of
  the trait `anabasis::WorkbenchRun`, which has to be in scope (`use anabasis::WorkbenchRun;`).

The crates form this graph, in which an arrow reads "depends on" and nothing leads back:

```text
anabasis ──► anabasis-runner ──► anabasis-env ──► anabasis-interleave ──► anabasis-core
                  │                    └──────────────────────────────────────▲
                  ├──► anabasis-formal ──► anabasis-flow ──► anabasis-core
                  └──► anabasis-flow, anabasis-interleave, anabasis-core
```

They are published in this order: `anabasis-everystate`, `anabasis-core`, `anabasis-flow`,
`anabasis-formal`, `anabasis-interleave`, `anabasis-env`, `anabasis-runner`, `anabasis`.

### Module Layout (`crates/anabasis/src/`, and the crates it re-exports)

`config`, `spec/`, `redact`, `json_match`, `env_guard`, `cause` and `markdown` are in
`crates/anabasis-core/src/`, `flow/` is `crates/anabasis-flow/src/`, `formal/` and `tla_check/` are
in `crates/anabasis-formal/src/`, `interleave` (its `lib.rs`) and `mysql_db` are in
`crates/anabasis-interleave/src/`, `lifecycle/`, `containers`, `provider`, `redis`, `aws`,
`chaos/` and `stand_in` are in `crates/anabasis-env/src/`, and `runner/`, `flow_run/`, `suite/`,
`explore/`, `synthesize/`, `mutant`, `mutant_suite/`, `pair`, `compare`, `replay` and `pr_proof/` are
in `crates/anabasis-runner/src/`. The rows below say what each one does.


| Module | Responsibility |
|---|---|
| `lib.rs` | Public module exports only |
| `main.rs` | Entrypoint calling `cli::run_from_env()` and mapping exit codes (`0`/`1`/`2`/`3`/`4`) |
| `cli.rs` | `clap` CLI definition, global flags, subcommands, dispatch |
| `config.rs` | `anabasis.yaml` schema (`services`, `containers`, `compose`, `aws`, `chaos_providers`, `clock`, `database`, `redis`, `personas`, `env_guard`, `providers`, `slots`, `lifecycle`, `mutant`, `formal`), loader, Level 1/2 validation |
| `chaos.rs` (core) | The data of the chaos faults and callbacks that a spec holds; the proxy that serves them is `chaos/` |
| `spec/` | Reproduction YAML (`mod.rs`, `conditions.rs`, `formal.rs`, `steps.rs`, `validate.rs`, `validate_steps.rs`), `formal.observe_defaults`, `chaos` & `clock` steps |
| `redact.rs` | Single-exit redaction (`<redacted>`), JWT scrubbing, runtime secret masking, truncation |
| `json_match.rs` | Dotted JSON path lookup, condition matcher, `{{var}}` interpolation, `save` extraction |
| `env_guard.rs` | Env/flag/header/forged-IP/Redis-value validation, dead-proxy checks |
| `mysql_url.rs` (core), `mysql_db.rs` (interleave) | MySQL (Section 3.3.1): its address (`mysql_url`), the session anabasis opens, and how a row becomes JSON (`mysql_db`) |
| `cause.rs` | Whose fault a run that did not pass is (`cause`), and its time per phase (Section 6.5) |
| `markdown.rs` | Text made safe for the Markdown of the reports |
| `redis.rs` | Minimal RESP client (string/hash/list/set/zset, `KEYS`, `SET`, `HSET`, `DEL`, `FLUSHALL`, BullMQ queues) |
| `provider.rs` | Fake provider process spawn (loopback-only), port readiness, teardown, leftover cleanup |
| `chaos/` | Built-in loopback HTTP chaos/mock proxy (`mod.rs`, `rules.rs`, `proxy.rs`, `callback.rs`, `controller.rs`), programmable faults (`normal`, `status`, `delay`, `timeout_after_accept`, `drop`, `duplicate`, `reorder`), webhooks & RAII cleanup |
| `runner/` | Step executor (`mod.rs`, `http.rs`, `data.rs`, `exec.rs`, `chaos_clock.rs`, `formal_capture.rs`, `level1.rs`, `template.rs`, `encoding.rs`), persona auth, `steps.jsonl` writer, formal probe capture |
| `lifecycle/` | Level 1 service startup/reset & Level 2 worktrees (`mod.rs`, `context.rs`, `database.rs`, `mysql.rs`, `process.rs`, `run.rs`, `state.rs`, `worktree.rs`, `util.rs`), `slots` flock allocator, template DB + unprivileged role, hook runner |
| `flow/` | Files of tests, experimental (`api_test.rs`, Section 6.4.3). Flow files, experimental (Section 6.4.1): the TypeScript reader (`syntax.rs`, `ast.rs`), the files that stand for providers (`providers.rs`), names and types (`resolve.rs`, `program.rs`), the steps of each flow (`steps.rs`), the local imports and `covers(...)` (`bundle.rs`, `covers.rs`), the generated model (`tla.rs`, `names.rs`), the counterexample in the lines of the file (`story.rs`), what a scenario sends (`scenes.rs`) and what the service says of the rules (`look.rs`) |
| `stand_in.rs` | Serves the files of `providers/` of a flow file (Section 6.4.2) |
| `flow_run/` | `run` of a flow file, experimental (Section 6.4.2): the steps of each scenario (`plan.rs`) and `flow-run.json` (`report.rs`) |
| `formal/` | `everystate::conform` bridge (`mod.rs`, `model.rs`, `projection.rs`, `conformance.rs`, `coverage.rs`): `.tla`/`.cfg`/inline-constants compilation, partial JSON projection (`REST_KEY = "..."`), `check_trace`, witness & action-coverage extraction |
| `compare.rs` | `anabasis compare`: the answers and the rows of two targets, from the evidence of their runs (Section 6.2.1) |
| `pair.rs` | Before/after commit comparison (2× clean runs per side), verdict matrix, `pair.json`, `card.md` |
| `mutant.rs` | Strict git-diff parser & `git apply` double-check against `MutantPolicy`, mutant worktree + slot marker, 2× clean + 2× mutant runs, `mutant.json`, `card.md` |
| `mutant_suite/` | Multi-patch Formal Mutation Score runner (`mod.rs`, `discovery.rs`, `score.rs`, `report.rs`), concrete vs formal kill classification, `--min-formal-score` / `--min-score` gates, `mutant_suite.{json,md}` |
| `suite/` | Folder runner (`mod.rs`, `discovery.rs`, `scheduler.rs`, `formal_coverage.rs`, `replays.rs`, `report.rs`), `--tag`/`--list`, retry-once policy, parallel slots, `scope: suite` containers, budget timer, `suite.{json,md}` |
| `replay.rs` | Offline single-file `replay.html` (CSP-locked, dual-track concrete + formal, side-by-side diff), `replay.md` (≤ 60,000 chars), `replay.json`, `anabasis replay <dir>` |
| `containers.rs` | Isolated per-run / per-suite-worker Docker containers (`anabasis.managed=true`, `127.0.0.1` ports, `scope: run \| suite`, `env_clear()` setup hooks) and Compose stacks with RAII `Drop` cleanup |
| `aws.rs` | Native AWS SigV4 HTTP JSON-RPC client for loopback DynamoDB and SQS steps and read-only formal probes (zero extra crates) |
| `synthesize/` | TLA+ counterexample, action witness, and `suite-uncovered` YAML synthesizer (`mod.rs`, `action_map.rs`, `short_form.rs`, `observe.rs`, `trace.rs`, `emit.rs`, `suite_uncovered.rs`) |
| `explore/` | Model-guided concurrency fuzzer with auto-shrinking (`mod.rs`, `driver.rs`, `strategy.rs`, `compile.rs`, `shrink.rs`, `report.rs`), SplitMix64 PRNG, commuting/competing `http_concurrent` bursts, forbidden calls (`forbidden.rs`), delta-debugging shrinker, `explore.{json,md}`, `repro-<n>.yaml`, `repro-<n>-replay.{html,md}` |
| `interleave/` (`crates/anabasis-interleave/src/`) | Order of concurrent requests in the database (`lib.rs`, `proxy.rs`, `burst.rs`, `schedule.rs`; `pg.rs` and `wire.rs` for Postgres, `mysql.rs` for MySQL): loopback proxy that holds commands during an `http_concurrent` burst, lock detection and the schedules (Section 4.7) |
| `interleave_search.rs` (runner) | The search of `interleave`: repeats a run from a clean environment with one schedule after another, and replays the one that found a race (Section 4.7) |
| `workbench_run.rs` (runner) | The trait `WorkbenchRun`: one clean run of a spec, in Level 1 or Level 2, as a method of `Workbench` once the trait is in scope |
| `services.rs` (env) | Which services a run needs and where they answer: the addresses of the services, the database and Redis, as `anabasis.yaml` says them |
| `shell.rs` (env) | Starting a shell command and waiting for a service to answer its healthcheck |
| `rng.rs` (core) | The deterministic SplitMix64 generator, keyed by `--seed`, that the choice of a schedule and the walk of `explore` share |
| `pr_proof/` | Pull request summary, frozen (`mod.rs`, `schema.rs`, `hash.rs`, `delta.rs`, `markdown.rs`), SHA-256 manifest, secret-leak audit, per-model TLA+ coverage deltas, `pr-proof.{json,md}` |
| `tla_check/` | `anabasis check`: TLA+ model checking on the embedded `everystate` (`mod.rs`, `manifest.rs`, `runner.rs`, `workers.rs`, `report.rs`): single model or `checks.yaml` manifest with expected `pass` / `violates <Invariant>`, selection by name/tag/folder, `--shard K/N`, `--jobs`, `--workers`, time/state budgets, `check.{json,md}` |
| `mcp.rs` | Native stdio JSON-RPC 2.0 MCP server (`anabasis mcp`) exposing the daily commands as in-process `anabasis_*` tools (newline & `Content-Length` framing, single-exit redaction) |
| `removed.rs` | Names that v3 removed from the CLI and the MCP server, and what to use instead |
| `init.rs` | Auto-detecting project onboarding (`anabasis init`), starter `anabasis.yaml` & spec, `.gitignore` update, `.agents`/`.claude` `SKILL.md` installation, optional `.mcp.json` merge |

Workspace lints are enforced on every crate (`[lints] workspace = true`):
`unsafe_code = "forbid"` and `clippy::all = "warn"` (CI runs `-D warnings`).

---

## 3. Project Configuration (`anabasis.yaml`)

Unknown fields are rejected (`deny_unknown_fields`). `anabasis` searches for
`anabasis.yaml` in the current working directory unless `--config <PATH>` or
`ANABASIS_CONFIG` is given.

### 3.1 Top-Level Fields

```yaml
version: 2                    # optional, defaults to 2; any value != 2 is rejected
services: { ... }             # map<service_name, ServiceConfig> (optional if containers, compose or chaos_providers is set)
containers: { ... }           # optional map<container_name, ContainerConfig> (isolated Docker containers)
compose: { ... }              # optional ComposeConfig (isolated Docker Compose stack)
aws: { ... }                  # optional AwsConfig (loopback LocalStack/DynamoDB/SQS endpoint + SigV4)
database: { ... }             # optional DatabaseConfig
redis: { ... }                # optional RedisConfig
reset: "..."                  # optional Level 1 reset command between runs
personas: { ... }             # optional map<persona_name, PersonaConfig>
env_guard: { ... }            # optional EnvGuardConfig (safe defaults apply when omitted)
http_delay_ms: 0              # optional delay (ms) before each sequential HTTP request (default 0)
http_rate_limit: { max: 3, per_ms: 1000 }  # optional rate limit of the services, kept per route (see below)
providers: { ... }            # optional ProvidersConfig
chaos_providers: [ ... ]      # optional Vec<ChaosProviderConfig> (built-in loopback HTTP chaos proxy, frozen)
clock: { ... }                # optional ClockConfig (virtual clock control endpoint/file, frozen)
formal: { ... }               # optional FormalDefaults
# Level 2 fields (all optional for Level 1):
repo: "../my-api"             # optional path to git repository/clone for worktrees
workdir: ".anabasis"          # optional working directory (default ".anabasis")
slots: { ... }                # optional SlotsConfig
lifecycle: { ... }            # optional LifecycleConfig
mutant: { ... }               # optional MutantPolicy
```

All resolved paths (`config_dir`, `workdir`, `repo`, and `{{worktree}}`) are
canonicalized when present on disk or cleanly absolutized when not yet created,
so `{{workdir}}` and `{{worktree}}` always expand to absolute paths in both
Level 1 and Level 2.

**`http_rate_limit`.** When the services refuse more than `max` requests to one
route in `per_ms` (at most `60000`), anabasis waits before the request that
would be over, and only then: `http_delay_ms` pays for every request, also the
first one to a route. It covers `http` and `http_concurrent` steps, persona
logins and HTTP probes, and with `lifecycle.reuse_environment` it goes on
counting from one run to the next. The requests of one `http_concurrent` still
go at once, after there is room for all of them, or after an empty window when
there are more than `max`. Which part of a path is an id cannot be told from the
path, so requests with the same service, method and number of path segments
share one limit: a request may wait for another route, and never goes over the
limit of its own. Only specs that run in parallel against the same `url`, without
a slot each, are not held back for each other. It never hides a refusal: a `429` is an answer like any
other. A spec that proves this very limit sends the requests in one
`http_concurrent`; one that proves a longer window (100 in a minute) goes over
it as before.

### 3.2 `services`

Map of service name (`^[a-z][a-z0-9-]{0,63}$`) to `ServiceConfig`:

| Field | Type | Description |
|---|---|---|
| `url` | `Option<String>` | Base URL of an already-running service (e.g. `http://127.0.0.1:3000`). Must target loopback (`127.0.0.1`, `localhost`, `[::1]`) unless `env_guard.allow_non_loopback_services: true`. |
| `start` | `Option<String>` | Shell command to start the service (Level 1 managed process). Requires `port` (or `url` with explicit port). |
| `stop` | `Option<String>` | Optional shell command to stop the service. It runs first, and then what `start` began is killed, with the processes that it started (on Linux, see [3.7](#37-providers-optional)). |
| `port` | `Option<u16>` | Base loopback TCP port (`1..=65535`). In Level 2, shifted by `slots.port_offset` per slot. |
| `healthcheck` | `Option<HealthcheckConfig>` | `{ path: String, status?: u16 (default 200), timeout_s?: u64 (default 30), interval_ms?: u64 (default 500) }`. `path` must start with `/`. `interval_ms` is between two answers that are not the expected one. While nobody answers, it looks every 50 ms, or every `interval_ms` when that is less. |
| `cwd` | `Option<String>` | Working directory for `start`/`stop`. |
| `env` | `BTreeMap<String, String>` | Static or templated env vars passed to `start`. |
| `log_file` | `Option<String>` | Path template (relative to worktree/cwd) read by `log` steps. |
| `pid_file` | `Option<String>` | Path template to PID file used for process env / dead-proxy checks. A process that ended, or whose environment cannot be read because it is of another user, makes the run `Inconclusive` (cause `environment`). When there is nothing to look at (no `pid_file` nor `start`, no pid in the file, not on Linux, or a service started by anabasis whose environment the system hides), step `0` of `steps.jsonl` says what was not verified, and so does the `warning` of the result when the spec asks for variables (`requires.env`, `requires.flags`). |

Validation rules:
- At least one of `services`, `containers`, `compose`, or `chaos_providers` must be declared.
- Every service must declare either `url`, (`start` + `port`), or `port` when
  `lifecycle.up` is configured (Level 2).
- `start` cannot be empty/whitespace.
- Resolved base ports across all services, `containers`, `database.port`,
  `redis.port`, and `slots.ports` must be unique (no duplicates).

### 3.2b `containers`, `compose`, and `aws` (Optional)

- **`containers`**: map of container name (`^[a-z][a-z0-9_-]{0,63}$`) to
  `ContainerConfig`:
  - `image`: Docker image reference (non-empty, no leading `-`, no whitespace).
  - `port` / `container_port` / `ports`: loopback ports strictly bound as
    `127.0.0.1:<shifted_host_port>:<container_port>`.
  - `env`: templated env vars passed to `docker run` (`{{random_uuid}}`,
    `{{run_id}}`, `{{slot}}`, etc.).
  - `pull`: `missing` (default) | `never` | `always`.
  - `scope`: `run` (default: fresh container per spec run) | `suite` (started
    once per suite worker/slot, health-checked and `setup` re-run with a fresh
    `{{random_uuid}}` per spec, and removed via `Drop` when the worker exits).
  - `healthcheck`: optional loopback HTTP `HealthcheckConfig`; otherwise waits
    for loopback TCP readiness when `tcp_ready: true` (default).
  - `setup`: optional `HookSpec` executed after readiness using `env_clear()` +
    minimal OS env (`PATH`, `HOME`, `TMPDIR`, `USER`) + `container.env` +
    `setup.env` + `ANABASIS_SLOT`/`ANABASIS_RUN_ID`/`ANABASIS_RANDOM_UUID` +
    `dead_proxy` (never leaking parent `AWS_PROFILE`/`AWS_SESSION_TOKEN`).
- **`compose`**: `{ file, services?, project_prefix?, down_volumes (default true) }`
  isolated per slot/run with automatic `docker compose down` on `Drop`.
- **`aws`**: `{ endpoint, region (default "us-east-1"), access_key_id (default "test"), secret_access_key (default "test"), table_prefix? }`
  for native SigV4 `dynamodb` and `sqs` steps/probes against loopback endpoints.

### 3.2c `chaos_providers` and `clock` (Optional, Frozen)

- **`chaos_providers`**: list of built-in loopback-only (`127.0.0.1:<port>`) HTTP/1.1 chaos/mock servers (zero external scripts, RAII `Drop` cleanup). Each entry (`ChaosProviderConfig`, also declarable per-spec in `requires.chaos_providers`, overriding by `name`):
  - `name`: `^[a-z0-9][a-z0-9-]{0,63}$` (unique).
  - `env_var`: optional env var injected into services as `http://127.0.0.1:<port>` (validated by `env_guard`).
  - `port`: optional fixed loopback port (`1..=65535`; ephemeral `127.0.0.1:0` if omitted).
  - `routes`: ordered list of `ChaosRoute` `{ method?, path (exact or trailing '*'), status (default 200), headers?, body? | body_text? }`.
- **`clock`**: virtual clock control target (`ClockConfig`) for deterministic `type: clock` steps:
  - `kind`: `http` (sends JSON control requests to a local service/loopback URL) or `file` (atomically writes a JSON clock state file inside worktree/workdir).
  - `service` / `url`: mutually exclusive target for `kind: http` (loopback-only by default).
  - `path`: endpoint path (default `"/dev/clock"` for `http`; required relative file path for `file`).
  - `method` (default `POST`), `reset_method` (default `DELETE`), `header` / `headers` (for `kind: http`).

### 3.3 `database` (Optional)

| Field | Type | Description |
|---|---|---|
| `kind` | `DatabaseKind` | `postgres` (default) or `mysql` (5.7 or later, see [3.3.1](#331-mysql)). |
| `url` | `Option<String>` | Connection URL for Level 1 (supports templates). In Postgres, one that every client reads the same way: one `@`, before the first `/`, one `?`, no space, `#` or `\`, and no `;` in the options. In a user, a password or an option write `@` as `%40`, `#` as `%23`, `/` as `%2F`, `?` as `%3F` and `;` as `%3B`. This check is against a mistake, such as a `.env` with the address of another database. It is not a barrier against an address made to get around it: an option that only one client knows may still name another host. |
| `admin_url` | `Option<String>` | Admin connection URL for Level 2 DB drop/create/template operations. Every host in it must be loopback unless `env_guard.allow_non_loopback_services: true`, as in `url`. |
| `host` | `String` | Default `"127.0.0.1"`. |
| `port` | `Option<u16>` | Base port (shifted by slot offset in Level 2). |
| `database` | `Option<String>` | Target database name (e.g. `shop_verify`). |
| `template` | `Option<String>` | Clean template database name (Level 2, e.g. `shop_qa_clean`). |
| `role` | `Option<DatabaseRole>` | Unprivileged SQL role `{ name, password }` used for reproduction `fixtures`, `sql`, and `sql_write` (`NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS`). |
| `schema` | `String` | Schema granted to `role` (default `"public"`). Only for Postgres. |

Validation: must provide either `url` or (`port` + `database`).

A template is made again for each commit of `repo`. Without a `repo` nothing says when it is
old, so each command makes it once.

#### 3.3.1 MySQL

```yaml
database:
  kind: mysql
  port: 3306
  database: shop_verify
  template: shop_clean                  # optional: every run starts with a copy of it
  admin_url: mysql://root:verify-root@127.0.0.1:{{database.port}}
  role: { name: shop_qa, password: verify-shop }
lifecycle:
  template: ./load-schema.sh shop_clean # makes that database: a dump, or the migrations
```

MySQL 5.7 and 8.0 are tested. Later versions are accepted, MariaDB is refused.

**What works, and what does not.** Nothing in this table is ignored without a word: "refused"
is an error that says what to write in its place, before any service starts when the
configuration or the spec shows it.

| | In MySQL |
|---|---|
| `url`, `admin_url` | `mysql://user:password@127.0.0.1:3306/shop`, without parameters after `?` (refused: one of them can name another host). There is no TLS, as in Postgres |
| `port` + `database` | Needs a `role`, because MySQL has no default user, and `template` needs `admin_url` (refused without) |
| `schema` | Refused: a schema of MySQL is a database |
| `template`, one database for each run | Works, see *Back to the start* below. Only with `lifecycle`, `slots` or `repo` (refused in Level 1, which has `reset`) |
| `role` | Made as `'name'@'%'`, with `SELECT`, `INSERT`, `UPDATE`, `DELETE`, `EXECUTE` and `CREATE TEMPORARY TABLES` on the database. Every other privilege that this user had is taken away, so give each database a role of its own. It cannot be the user of `admin_url` (refused) |
| `requires.fixtures` | Works, with any number of statements in one transaction. DDL commits it, as always in MySQL. `DELIMITER` is of the `mysql` program and not of the server: leave it out, the body of a trigger or procedure needs none |
| `sql`, `formal.probes` | Works: `SELECT`, `WITH`, `SHOW`, `EXPLAIN`. The session is read only, also for tables without transactions. What begins with another word is refused, also `CALL`, because a procedure may write. So are two columns with the same name, of which only one could be read |
| `sql_write` | Works. `rows` counts the rows that were found, as in Postgres, also when they already had the value |
| `table(...)` and `sql(...)` of a flow file | Work. There is one statement for each row, all in one snapshot. `1` and `0` are read as true and false |
| `together` of a flow file, `interleave`, `explore --interleave` | Work, with `admin_url` (refused without). See Section 4.7 |
| `lifecycle.reuse_environment`, `pair`, `mutant`, `explore`, suites, `compare` | Work |
| `requires.env` | `MYSQL_*` is protected, as `POSTGRES*` and `PG*` are. `env_guard.allow` lets one through |
| `cause` | A statement that the server rejects is `spec`. A lock that does not come (50 s), a deadlock or a full server is `environment` |

**Values.** Each one is read as it is, and nothing is rounded:

| Column | In `expect`, `save` and probes |
|---|---|
| whole numbers, `YEAR`, `BIT` | a number. `TINYINT(1)` and `INT(1)` too, so `equals: 1` and not `true`: the column may also have a 2 |
| `DECIMAL(p,s)` | the exact text, with all its decimals: `equals: "10.50"`. Without decimals (`s` = 0, `sum` of whole numbers) it is a number, when it fits in 64 bits |
| `FLOAT`, `DOUBLE` | a number |
| `DATE`, `DATETIME`, `TIME` | a text as MySQL shows it: `"2024-02-29 01:02:03"`, `"0000-00-00"`, with the fraction that the column has. No time zone is applied |
| `TIMESTAMP` | the same, in the time zone of the server |
| text, `ENUM`, `SET` | a text, whatever the character set of the column (`latin1`, `utf8mb3`, `utf8mb4`) |
| `BINARY`, `VARBINARY`, `BLOB`, `GEOMETRY` | `"0x00FF"` |
| `JSON` | its value |

**The session.** anabasis reads and writes in `utf8mb4`, with the `sql_mode` of the server and two
changes. `0000-00-00` can always be read, compared and written. A value that does not fit is an
error (`STRICT_ALL_TABLES`): a server that is not strict cuts a text, or writes `?` for a letter that
`latin1` does not have, and the spec would go on with another value. A fixture that needs that says
`SET SESSION sql_mode = ''` itself.

**An old database.**

- *A table without transactions (MyISAM).* What a fixture or a `sql_write` wrote there before it
  failed stays, and the error says so. The next copy of the template takes it away.
- *A table without a primary key.* It works. Two equal rows are two rows, and only an `ORDER BY` over
  all the columns gives an order that does not change.
- *Text written with the wrong character set.* When an old program wrote UTF-8 through a `latin1`
  connection, the database has `JosÃ©`, and that is what is read. To see what the program sees:
  `CONVERT(CAST(CONVERT(name USING latin1) AS BINARY) USING utf8mb4)`.

**Back to the start.** MySQL has no `CREATE DATABASE ... TEMPLATE`, so the server copies the template:
tables with their rows and next `AUTO_INCREMENT`, foreign keys, generated columns, views, triggers,
procedures and functions. From the second run on, when the definitions are still those of the
template, only the rows are put back, in one transaction. The connections of the services are closed
first, so a pool has to reconnect, as with Postgres.

What is closed is what is surely of that database: every connection of `role`, one that was seen at rest
there, and one that stays there with the same statement for 2 s. A server may be shared with another
project, and 5.7 says that whoever reads its triggers is in each database in turn, so a connection that
is only passing by is left alone, and so is one whose statement reads definitions (`SHOW`,
`information_schema`), however long it takes. When one is still there after 8 s, the database is not put
back, and the error names the connection, its user and what it runs. Let the services connect with
`role`, and all of theirs are closed.

MySQL 5.7 has a defect that anabasis cannot go around: when a connection is killed at the instant that
another one comes, the server may keep it, with whatever it had locked. Another KILL does not end it, so
the database is not put back, the run is inconclusive, and the error says to restart MySQL. 8.0 did not do
it once in 6,000. So do not share a 5.7 server between projects that run at the same time.

- Every row is copied, so keep the template small: the rows that the specs need.
- Give the data a memory disk. The time goes in writing tables: `docker run --tmpfs /var/lib/mysql
  mysql:8.0 --skip-log-bin --innodb-flush-log-at-trx-commit=0`.
- Refused, because the run would leave its own database: a scheduled event (end `lifecycle.template`
  with `DROP EVENT`), a `FEDERATED` table, and a definition that names the template. One that names a
  third database is copied as it is, and still goes there.
- The table `anabasis_template` of the template says of which commit it is, and is not copied.

### 3.4 `redis` (Optional)

| Field | Type | Description |
|---|---|---|
| `url` | `Option<String>` | Redis URL (Level 1, loopback-only by default). |
| `host` | `String` | Default `"127.0.0.1"`. |
| `port` | `Option<u16>` | Base port (shifted by slot offset in Level 2). |
| `password` | `Option<String>` | Optional `AUTH` password. |
| `flush_on_reset` | `bool` | Run `FLUSHALL` on clean reset (default `true`). |

Validation: must provide either `url` or `port`.

### 3.5 `personas` (Optional)

Map of persona name (`^[A-Za-z][A-Za-z0-9_-]{0,63}$`) to `PersonaConfig`:

```yaml
personas:
  customerA:
    service: shop-api              # optional affinity; validated against step service & requires.services
    auth:
      type: http_login               # http_login | static_header | bearer | basic | script
      method: POST                   # default POST
      path: /v1/auth/login
      credentials_file: tests/fixtures/accounts.json   # optional JSON file loaded from worktree/cwd
      body:
        email: "{{fixtures.customers.a.email}}"
        password: "{{fixtures.customers.a.password}}"
      token_path: accessToken        # dotted JSON path in login response
      header: authorization          # default "authorization"
      prefix: "Bearer "              # default "Bearer "
```

Supported `auth` variants (tagged by `type`):
- `http_login`: `{ service?, method (default POST), path (must start with /), headers?, body?, credentials_file?, token_path, header (default "authorization"), prefix (default "Bearer "), expect_status (default 200) }`
- `static_header`: `{ header, value }` (sent verbatim; redacted in evidence)
- `bearer`: `{ token }` (sets `authorization: Bearer <token>`)
- `basic`: `{ username, password }` (sets `authorization: Basic <base64>`)
- `script`: `{ command, header (default "authorization"), prefix (default "Bearer ") }` (executes local command; stdout trimmed becomes token/header value, or JSON `{"headers": {...}}`)

Validation: if `service` (or `auth.service`) is set, it must reference a declared
service in `services`. All persona tokens/secrets are automatically added to the
run's runtime redaction set.

### 3.6 `env_guard` (Optional)

Controls what reproductions may inject via `requires.env`, `requires.flags`,
provider env, and HTTP headers. Safe defaults are always active unless
explicitly relaxed:

| Field | Type | Default | Description |
|---|---|---|---|
| `dead_proxy` | `Option<String>` | `Some("http://127.0.0.1:9")` | Exported to `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` (both cases) with `NO_PROXY=127.0.0.1,localhost` on services, providers, `exec`, container `setup`, and lifecycle hooks **except `lifecycle.prepare`** (so cold-cache dependency installs work). Set `dead_proxy: ""` or `dead_proxy: null` only if explicitly disabled. |
| `synthetic_prefixes` | `Vec<String>` | `["qa-", "verify-", "test-"]` | Required prefixes for credential-like env vars, headers, `basic`, and `hmac` secrets. |
| `synthetic_literals` | `Vec<String>` | `["local", "test"]` | Exact synthetic credential literals accepted alongside `synthetic_prefixes` (e.g. LocalStack's default `"test"`/`"local"` credentials). |
| `flag_prefix` | `Option<String>` | `None` | If set (e.g. `"VERIFY_"`), `requires.flags` must start with this prefix and `requires.env` must not. |
| `allow` | `Vec<String>` | `[]` | Additional explicitly allowed env var names/prefixes. |
| `deny` | `Vec<String>` | `[]` | Additional denied env var names/prefixes, merged with built-in protected defaults. |
| `allow_non_loopback_services` | `bool` | `false` | When `false`, service/DB/Redis URLs must resolve to loopback (`127.0.0.1`, `localhost`, `::1`). |

**Built-in protected defaults.** The names in the first three points are denied in
`requires.env` and `requires.flags` unless a rule of `allow` names them (`deny` goes before
`allow`). `allow` does not lift the other points, which are about values:
- Exact: `DATABASE_URL`, `USE_SSL`, `NODE_ENV`, `NODE_OPTIONS`,
  `NODE_TLS_REJECT_UNAUTHORIZED`, `PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`,
  `PORT`, `TZ`, `LANG`, `TMPDIR`, `TERM`, `ENCRYPTION_KEY`,
  `CARD_VAULT_KMS_KEY`, `COMPOSE_PROJECT_NAME`.
- Prefixes: `REDIS_`, `KAFKA_`, `JWT_`, `VAULT_`, `AWS_`, `LD_`, `BUN_`,
  `NODE_`, `LC_`, `S3_`, `DOCS_`, `DATABASE_`, `POSTGRES`, `PG`, `SMTP_`.
- Substrings/suffixes: `*PROXY*`, `*ENVIRONMENT*`, `*_PORT`.
- Address-like names (`*_HOST`, `*_HOSTNAME`, `*_URL`, `*_URI`, `*_ENDPOINT`,
  `*_ADDR`, `*_ADDRESS`, `*_SERVER`, `*_BROKER`, `*_BROKERS`, `*_DSN`,
  `*_DOMAIN`, `*_URL_*`, `*_HOST_*`): value must be `127.0.0.1`, `localhost`, or
  `http(s)://(127.0.0.1|localhost)[:port][/path]` with no `@`, `?`, or `#`.
- Credential-like names (`*_KEY`, `*_SECRET`, `*_TOKEN`, `*_PASSWORD`, `*_PASS`,
  `*_USER`, `*_USERNAME`, `*_CLIENT_ID`, `*_CERT`, `*_P12`, `*_PFX`, `*_PEM`,
  `*_BASE64`, `*SECRET*`, `*PASSWORD*`, `*PRIVATE*`, `*CREDENTIAL*`,
  `*API_KEY*`): value must match one of `synthetic_prefixes`.
- Other values: `true`/`false`, integer of 1–7 digits or 11–20 digits that
  cannot parse as a 32-bit decimal or octal IPv4 (`inet_aton`), single-label
  identifier (`^[A-Za-z][A-Za-z0-9_-]{0,63}$`), UUID, or local loopback URL.

### 3.7 `providers` (Optional)

| Field | Type | Default | Description |
|---|---|---|---|
| `search_paths` | `Vec<String>` | `["providers"]` | Allowed root directories (or named prefixes like `verify:tools/verify`) for fake provider scripts. No `..`. |
| `port_base` | `u16` | `59993` | First loopback port reserved for fake providers (shifted by slot offset in Level 2). |
| `max_per_run` | `usize` | `6` | Maximum fake providers allowed in one reproduction (`1..=16`). |
| `runtime` | `String` | `"node"` | Default interpreter for fake provider scripts (e.g. `node`, `bun`, `python3`). |

A provider has to listen only on loopback (`127.0.0.1` or `::1`), and a run whose
provider listens anywhere else is `Inconclusive` (cause `environment`). On Linux
this is read from `/proc`: every TCP and UDP socket of the process and, when it is
another process that has the port, as one that a shell started, the socket of that
port and no other. When it is of a process that the provider did not start, the
run goes on, as it may be the one of a container that the provider started, and the
`warning` says that it may be another program. When Linux hides the sockets of the process, the port is still
looked at, and the `warning` of the run says that the rest was not. Other systems,
and a Linux without `/proc`, do not say where a process listens, so there the run
goes on, its `warning` says that nobody looked, and `listen_addrs` in
`providers.json` is empty.

At the end of a run, on Linux, what a provider or the `start` of a service started
ends with it, as the server of `npm run`. With `lifecycle.reuse_environment`, a
service that is kept ends when its environment does. Two kinds stay: a process that
opened a session of its own (`setsid`, `detached: true` in Node), as the daemon of a
build tool that other terminals share, and one whose parent ended before. On other
systems only the process that anabasis started is ended.

### 3.8 Level 2: `slots`, `lifecycle`, `mutant`, `formal`

#### `slots`

| Field | Type | Default | Description |
|---|---|---|---|
| `default` | `u8` | `1` | Default slot count when `--slots` is not passed (`1..=max`). |
| `max` | `u8` | `8` | Hard upper bound on slots (`1..=16`). |
| `port_offset` | `PortOffset` | `{ base: 2000, step: 100 }` | Slot `0` uses offset `0`; slot `n >= 1` uses `base + step * n`. Validated so highest port + max offset `<= 65535`. |
| `ports` | `BTreeMap<String, u16>` | `{}` | Named auxiliary ports (e.g. `kafka`, `payments`, `shipping`) shifted by slot offset and exposed as `{{ports.<name>}}`. |
| `env` | `BTreeMap<String, String>` | `{}` | Per-slot environment templates exported to lifecycle hooks and to the services that anabasis starts. Supports `{{slot}}`, `{{sha}}`, `{{workdir}}`, `{{worktree}}`, `{{ports.<name>}}`, `{{services.<name>.port}}`, `{{database.port}}`, `{{interleave.port}}` (Section 4.7), `{{redis.port}}`, `{{random_hex_32}}` (one value for the whole run). |

#### `lifecycle`

Each hook accepts either a shell command string or `{ command: String, cwd?: String, timeout_s?: u64, env?: BTreeMap<String, String> }`:

- `prepare`: One-time worktree setup for a SHA (e.g. install dependencies, generate ORM client, reflink build cache). Runs **without** `dead_proxy` by default so cold-cache installs succeed.
- `build`: Build step for services (re-run on mutant worktrees).
- `template`: Optional custom DB template builder; if omitted and `database.template` is set, Anabasis creates the clean template automatically via Postgres `CREATE DATABASE <template> TEMPLATE <db>` with SHA comment verification and unprivileged role grants.
- `up`: Starts the requested services (`{{services}}` space-separated, `{{env_file}}` path to generated shell/dotenv file with validated `requires.env` + fake provider URLs).
- `down`: Stops running services for the slot.
- `reset`: Resets ephemeral infra between runs (e.g. recreate Kafka/Zookeeper containers, wipe service logs).
- `reset_reused`: Runs instead of `reset` when the services were kept from the run before (`reuse_environment`). It has to empty what the services are still connected to and leave it running, because `up` does not run after it. See [6.5](#65-cause-timing-and-environment-reuse).
- `teardown`: Tears down all slot infra and volumes (invoked by `anabasis down` or when rebuilding a stale template).

Two settings next to the hooks:

- `transient_retry_s` (default `20`, `0` turns it off): longest total wait when a transient environment error is retried before giving up: a fake-provider or service port still held by the previous owner, a port conflict (`EADDRINUSE`) printed by `up`, or a service that is slow to pass its healthcheck. A retried error that recovers is not hidden: the run carries a `warning`. One that does not recover ends as `Inconclusive` with cause `environment` and says how many attempts it took. A fake provider's port is only reused once the previous process was killed, reaped, and its socket closed.
- `reuse_environment` (default `false`): see [6.5](#65-cause-timing-and-environment-reuse).

#### `mutant`

| Field | Type | Default | Description |
|---|---|---|---|
| `allow_paths` | `Vec<String>` | `[]` | Allowed path prefixes (e.g. `["apps/", "libs/"]`). Empty means any non-hidden, non-denied path. |
| `deny_paths` | `Vec<String>` | Built-in lockfiles, manifests, `.env`, hidden paths | Path prefixes or exact filenames forbidden in mutant diffs (merged with built-in hidden-file & lockfile rules). |
| `forbidden_added_patterns` | `Vec<String>` | Built-in safe regexes | Regexes rejected on any `+` line added by the diff. |
| `max_patch_bytes` | `usize` | `262144` (256 KiB) | Maximum patch size in bytes (`1..=1048576`). |
| `verify_clean_worktree` | `bool` | `true` | Assert `git status --porcelain --untracked-files=all` is empty on the clean worktree before and after mutant runs. |
| `copy_from_clean` | `Vec<String>` | `[]` | Clean relative paths (no `..`, no leading `/`, e.g. `["node_modules", "dist"]`) copied from the clean worktree into the mutant worktree via CoW reflink (`cp -a --reflink=auto` on Linux, cross-platform recursive fallback elsewhere) when present and not touched by the patch. |

Built-in default `forbidden_added_patterns`:
`\bimport\b`, `\brequire\s*\(`, `process\.env`, `://`, `child_process`,
`\beval\s*\(`, `\bFunction\s*\(`, `\bmacro\b`, `\bBun\.`, `\bDeno\.`.

Built-in default `deny_paths` filenames (always enforced):
`package.json`, `project.json`, `bun.lock`, `bun.lockb`, `package-lock.json`,
`npm-shrinkwrap.json`, `yarn.lock`, `pnpm-lock.yaml`, `Cargo.lock`, `anabasis.yaml`,
any hidden path segment (`.*`), and any `*.env` file.

#### `formal` (Project Defaults)

| Field | Type | Default | Description |
|---|---|---|---|
| `library_paths` | `Vec<String>` | `[]` | Extra TLA+ module search directories passed to `everystate`. |
| `default_hidden` | `u32` | `0` | `formal.hidden` of the specs that do not set it (`0..=64`). Above `0`, every formal spec needs `hidden_actions` (Section 5.1). |
| `default_stutter` | `bool` | `true` | Default `ConformOptions.stutter`. |
| `default_limit` | `usize` | `100000` | Default `ConformOptions.limit`. |
| `priority_models` | `Vec<String>` | `[]` | TLA+ specs (`formal.spec` of the reproduction specs, found the way those are) whose model weighs more: the score of its uncovered actions counts twice in `uncovered_by_risk` (Section 5.3). Nothing else changes. Each entry has to be a file the project can find, listed once; `validate` and `run` refuse one that is not (exit `3`). |

### 3.9 Example: Level 1 (Minimal Plug-and-Play)

```yaml
version: 2

services:
  api:
    url: http://127.0.0.1:3000

database:
  kind: postgres
  url: postgres://app:app@127.0.0.1:5432/app_test

redis:
  url: redis://127.0.0.1:6379

reset: "psql $DATABASE_URL -c 'TRUNCATE orders RESTART IDENTITY CASCADE'"

personas:
  alice:
    service: api
    auth:
      type: http_login
      path: /auth/login
      body: { email: "alice@example.test", password: "qa-password" }
      token_path: token
```

### 3.10 Example: Level 2 (Every Section Filled In)

```yaml
version: 2

repo: ../shop
workdir: .anabasis
http_delay_ms: 400

services:
  shop-api:
    port: 18080
    log_file: .verify/logs/shop-api.log
    pid_file: .verify/shop-api.pid
    healthcheck: { path: /health, status: 200, timeout_s: 60 }
  admin-api:
    port: 18081
    log_file: .verify/logs/admin-api.log
    pid_file: .verify/admin-api.pid
    healthcheck: { path: /health, status: 200, timeout_s: 60 }

database:
  kind: postgres
  port: 55432
  database: shop_verify
  template: shop_qa_clean
  admin_url: "host=127.0.0.1 port={{database.port}} user=postgres password=postgres dbname=postgres connect_timeout=5"
  role:
    name: shop_qa_repro
    password: shop-qa-repro

redis:
  port: 56379
  password: verify
  flush_on_reset: true

personas:
  customerA:
    service: shop-api
    auth:
      type: http_login
      path: /auth/login
      expect_status: 201
      credentials_file: tests/fixtures/accounts.json
      body: { identifier: "{{fixtures.shop.customerA.email}}", password: "{{fixtures.shop.customerA.password}}" }
      token_path: accessToken
  customerB:
    service: shop-api
    auth:
      type: http_login
      path: /auth/login
      expect_status: 201
      credentials_file: tests/fixtures/accounts.json
      body: { identifier: "{{fixtures.shop.customerB.email}}", password: "{{fixtures.shop.customerB.password}}" }
      token_path: accessToken
  admin:
    service: admin-api
    auth:
      type: http_login
      path: /staff/login
      expect_status: 201
      credentials_file: tests/fixtures/accounts.json
      body: { email: "{{fixtures.staff.admin.email}}", password: "{{fixtures.staff.admin.password}}" }
      token_path: accessToken
  reviewer:
    service: admin-api
    auth:
      type: http_login
      path: /staff/login
      expect_status: 201
      credentials_file: tests/fixtures/accounts.json
      body: { email: "{{fixtures.staff.reviewer.email}}", password: "{{fixtures.staff.reviewer.password}}" }
      token_path: accessToken
  readOnly:
    service: admin-api
    auth:
      type: http_login
      path: /staff/login
      expect_status: 201
      credentials_file: tests/fixtures/accounts.json
      body: { email: "{{fixtures.staff.readOnly.email}}", password: "{{fixtures.staff.readOnly.password}}" }
      token_path: accessToken

env_guard:
  dead_proxy: http://127.0.0.1:9
  flag_prefix: VERIFY_
  synthetic_prefixes: [verify-, qa-]

providers:
  search_paths: [providers, "verify:tools/verify"]
  port_base: 59993
  max_per_run: 6

slots:
  default: 4
  max: 8
  port_offset: { base: 2000, step: 100 }
  ports:
    kafka: 59092
    identity: 59981
    payments: 59990
    shipping: 59991
    shipping_events: 59992
  env:
    VERIFY_ROOT: "{{worktree}}"
    COMPOSE_PROJECT_NAME: "shop-qa-v{{slot}}"
    VERIFY_ENCRYPTION_KEY: "{{random_hex_32}}"
    VERIFY_SHOP_PORT: "{{services.shop-api.port}}"
    VERIFY_ADMIN_PORT: "{{services.admin-api.port}}"
    VERIFY_PG_PORT: "{{database.port}}"
    VERIFY_REDIS_PORT: "{{redis.port}}"
    VERIFY_KAFKA_PORT: "{{ports.kafka}}"
    VERIFY_IDENTITY_PORT: "{{ports.identity}}"
    VERIFY_PAYMENTS_PORT: "{{ports.payments}}"
    VERIFY_SHIPPING_PORT: "{{ports.shipping}}"
    VERIFY_SHIPPING_EVENTS_PORT: "{{ports.shipping_events}}"

lifecycle:
  prepare: "bun install --frozen-lockfile && bunx prisma generate"
  up: "bash tools/verify/scripts/up.sh {{services}}"
  down: "bash tools/verify/scripts/down.sh"
  reset: "docker compose -f tools/verify/docker-compose.verify.yml -p shop-qa-v{{slot}} rm -s -f -v kafka zookeeper"
  teardown: "docker compose -f tools/verify/docker-compose.verify.yml -p shop-qa-v{{slot}} down -v --remove-orphans"

mutant:
  allow_paths: ["apps/", "libs/"]
  deny_paths: ["libs/test-tools/"]
  copy_from_clean: ["node_modules", "dist"]

formal:
  library_paths: ["formal"]
  default_hidden: 0
  default_stutter: true
  default_limit: 100000
```

---

## 4. Reproduction YAML Schema

A reproduction file is pure YAML data (`deny_unknown_fields`). Unknown keys,
invalid types, or violated constraints fail validation before any service is
touched (exit code `3`).

### 4.1 Top-Level Structure

```yaml
id: duplicate-reservation-race     # ^[A-Za-z0-9._-]+$, not "." or ".."
title: Concurrent reservations for the same item keep only one active
source: PR #412 / Transfer.tla DebitAtMostOnce
tags: [concurrency, ledger]        # optional tags for `run <DIR> --tag` / `--list`
requires:                          # optional
  services: [shop-api]
  flags: { ... }
  env: { ... }
  providers: [ ... ]
  chaos_providers: [ ... ]         # optional per-spec ChaosProviderConfig overrides
  redis: [ ... ]
  fixtures: [ ... ]
  forge_origin_ip: false
formal:                            # optional (Section 5)
  spec: formal/transfer/Transfer.tla
  ...
steps:                             # non-empty; at least one proof step (or strict formal spec)
  - type: http
    ...
```

### 4.2 `requires`

- `services`: `Vec<String>` — services to start and monitor. When empty, inferred
  from steps and personas (falling back to all configured services if none are
  referenced). If specified, any step referencing a service outside this list is
  rejected.
- `flags`: `BTreeMap<String, String>` — validated by `env_guard` (respecting
  `flag_prefix` if configured).
- `env`: `BTreeMap<String, String>` — validated by `env_guard`, injected into
  service processes on top of base env.
- `providers`: `Vec<FakeProvider>` (up to `providers.max_per_run`, default 6):
  - `name`: `^[a-z0-9][a-z0-9-]{0,63}$` (unique)
  - `script`: relative path within `providers.search_paths` (no `..`)
  - `args`: `Vec<String>` — `{port}`, `{log}`, or simple literal (`^[A-Za-z0-9_.-]+$`)
  - `env`: `BTreeMap<String, String>` — starts from clean env; `PORT`/`*_PORT` only accept `{port}`
  - `env_var`: `Option<String>` — unique env var name (not duplicating `requires.env`) injected into services as `http://127.0.0.1:<port>`
- `redis`: `Vec<RedisSeed>` (`SET [EX]` before step 1):
  - `key`: `^[A-Za-z0-9:_.{}-]{1,200}$` (unique)
  - `value`: JSON/YAML value (strings verbatim, others serialized as JSON; ≤ 1 MiB; no URLs of any kind, no `\u` escapes)
  - `ttl_s`: `Option<u64>` (must be `>= 1` if present)
- `fixtures`: `Vec<SqlFixture>` (`{ name, sql }`): each runs in its own
  transaction under the unprivileged database role after Redis seeding.
- `fresh_environment`: `bool` (default `false`): with `lifecycle.reuse_environment` on, this spec never runs on a reused environment and nothing reuses its environment afterwards. So does each schedule of an `interleave`. It changes nothing when reuse is off.
- `forge_origin_ip`: `bool` (default `false`):
  - When `true`, allows `x-forwarded-for` (up to 5 comma-separated literal IPs)
    and `x-real-ip` (1 literal IP) in HTTP step headers, restricted strictly to
    RFC 5737 (`192.0.2.0/24`, `198.51.100.0/24`, `203.0.113.0/24`), RFC 3849
    (`2001:db8::/32`), or loopback (`127.0.0.0/8`, `::1`). No `{{var}}`, CIDR,
    port, zone ID, or IPv4-mapped IPv6 (`::ffff:…`).
  - Declaring `forge_origin_ip: true` when no step sends `x-forwarded-for` or
    `x-real-ip` is rejected.
  - Other proxy/forwarding headers (`forwarded`, `via`, `x-forwarded-host`,
    `x-forwarded-proto`, `proxy-*`) remain unconditionally rejected.
  - Evidence summaries, cards (`card.md`), and `suite.json` (`forged_ip`)
    explicitly flag any reproduction that sets `forge_origin_ip: true`.

### 4.3 Step Roles & Run Outcomes

Every step with assertions has `role`:
- `proof` (default): assertion mismatch → run outcome `Fail` (exit `1`).
- `setup`: assertion mismatch → run outcome `Inconclusive` (exit `2`).

Execution stops at the first step that does not match. Runtime/environment
errors (network error, SQL syntax error, undefined `{{var}}`, provider crash)
always yield `Inconclusive` (never `Pass` or `Fail`).

### 4.4 Conditions (`Condition`)

Used in `expect.body`, `expect.headers`, `sql.expect`, `redis.expect`,
`redis.filter`, and `http_concurrent.expect.body` / `responses[].body`.
Each condition specifies `path` (dotted path with 0-based array indices; `""`
targets the whole value) and **exactly one** operator:

| Operator | Value Type | Semantics |
|---|---|---|
| `equals` | any JSON (including `null`) | Exact JSON equality. `equals: null` requires key present and `null` (absent fails). |
| `one_of` | non-empty `Vec<Value>` | Value equals at least one element. |
| `contains` | non-empty `String` | Literal substring in value's text (string verbatim, non-string as compact JSON). |
| `not_contains` | non-empty `String` | Literal substring absent; missing path still fails (use `exists: false`). |
| `exists` | `bool` | `true` iff path exists (even if `null`); `false` iff path is absent. |
| `length` | `usize` | Exact array length or string character count; fails on other JSON types. |
| `occurrences` | `{ needle: String, count: usize }` | Exact non-overlapping count of `needle` (non-empty) in value text. |

`{{variable}}` interpolation is supported in `equals`, `one_of`, `contains`,
`not_contains`, and `occurrences.needle`. Substituted values are strings;
re-validation runs after interpolation (empty interpolated `contains` →
`Inconclusive`).

### 4.5 `save` Specifications

Map of variable name (`^[A-Za-z_][A-Za-z0-9_]*$`) to one of:
- `"a.b.0.c"` — dotted JSON path.
- `{ path: "...", regex: "..." }` — regex (≤ 200 chars) with **exact** 1 capture
  group applied to the value's text.
- `{ integrity: "sha256" | "sha384" | "sha512" }` — **`http` step only**; stores
  the SRI hash (`<alg>-<base64>`) of the raw response bytes.

Values saved from secret-named fields (`token`, `secret`, `password`,
`manualCode`, `qrCode`, `clientSecret`, etc.), from any `redis` step, or from
`compute` are automatically added to the run's redaction set and scrubbed from
all evidence (including prior lines via final rewrite).

### 4.6 Step Types (`type`)

1. **`http`**:
   - Target: **exactly one** of `service: <name>` or `provider: <name>` (provider
     calls cannot carry `persona`).
   - `method`: `GET | POST | PUT | PATCH | DELETE | OPTIONS`.
   - `path`: starts with `/` (supports `{{var}}`). Redirects (`3xx`) are never followed.
   - Auth (mutually exclusive): `persona`, `basic: { username, password }`
     (synthetic or single `{{var}}`), or `headers.authorization`.
   - Body (at most one):
     - `body`: JSON value (serialized deterministically).
     - `body_text`: exact raw bytes (1..=65,536 bytes, supports `{{var}}`, default `content-type: application/json`).
     - `multipart`: non-empty `Vec<MultipartPart>` (forbids `content-type` header).
       Each part has `field` (`^[A-Za-z0-9_.\[\]-]{1,128}$`) and **exactly one** of:
       - `value`: text form field (supports `{{var}}`)
       - `content`: inline text file (supports `{{var}}`)
       - `content_base64`: standard RFC 4648 base64 (≤ 1 MiB decoded, validated at load time, no `{{var}}`)
       - `file`: git-tracked relative path inside worktree (≤ 10 MiB, no `..`, no hidden components, no symlinks)
       Optional `filename` and `content_type` (only valid on file parts).
   - `expect`:
     - `status`: `u16` (`100..=599`) or `{ one_of: [u16, ...] }` (non-empty)
     - `headers`: `Vec<Condition>` (lowercase header names)
     - `raw`: `Option<{ min_bytes?: u64, starts_with?: String (1..=64 printable ASCII), integrity?: String (SRI or single {{var}}) }>` (at least one field)
     - `body`: `Vec<Condition>`
     - Evaluation order: `status` → `headers` → `raw` → `body`.
   - `save`: `BTreeMap<String, SaveSpec>` (supports `integrity`).
   - `observe`: `Option<ObserveSpec>` (Section 5).

2. **`http_concurrent`**:
   - `requests`: 2..=10 `HttpRequest` items (same request fields as `http`,
     without `name`, `role`, `expect`, `save`, `observe`). All logins complete
     before a barrier releases every request simultaneously.
   - `expect`:
     - `status`: `StatusExpect` (applies to every response)
     - `counts`: `BTreeMap<u16, usize>` (accepts integer keys `201: 1` or numeric string keys `"201": 1` in `100..=599`; every status accepted by `expect.status`; sum ≤ `requests.len()`)
     - `body`: `Vec<Condition>` (applies to every response)
     - `responses`: `Vec<ResponseGroup>` — `{ status?, body (non-empty), count (1..=requests.len()), save (only when count == 1, no integrity) }`.
       Variables saved in an earlier group are available to subsequent groups in
       the same step and later steps.
   - `interleave`: `Option<InterleaveSpec>` (Section 4.7). Without it the
     requests race by chance.
   - `observe`: `Option<ObserveSpec>`.

3. **`sql`**:
   - `query`: single read-only SQL query executed via prepared statement in a `READ ONLY`
     transaction under the unprivileged role. Result rows serialize as a JSON array (`0.col`).
   - `expect`: `Vec<Condition>`, `save`: `BTreeMap<String, SaveSpec>` (no `integrity`), `observe`: `Option<ObserveSpec>`.

4. **`sql_write`**:
   - `role`: must be `setup`.
   - `statement`: single SQL command executed via prepared statement in a transaction under the
     unprivileged role (multiple commands must be split into separate `sql_write` steps; use
     `requires.fixtures[].sql` for multi-statement setup scripts).
   - `rows`: `Option<u64>` (exact expected affected row count).
   - What `sql` and `sql_write` do in MySQL is in [3.3.1](#331-mysql).
   - `observe`: `Option<ObserveSpec>`.

5. **`redis`**:
   - Exactly one of:
     - `key`: returns `{ exists, kind, ttl_ms, value, length }`
     - `keys`: glob pattern (`*`) returning `{ count, keys }` (sorted)
     - `queue`: BullMQ queue (`^[a-z0-9-]{1,64}$`) returning `{ count, jobs: [{ id, name, data, attempts, failed_reason }] }` newest first
   - `filter`: `Vec<Condition>` (only valid with `queue`).
   - At least one of `expect` or `save` must be non-empty.
   - Values read are never written raw to evidence (shape only); every saved value
     becomes a runtime secret.
   - `observe`: `Option<ObserveSpec>`.

6. **`redis_write`**:
   - `role`: must be `setup`.
   - Exactly one of:
     - `delete`: 1..=20 keys (`DEL`)
     - `delete_pattern`: pattern containing `*` with a non-empty fixed prefix before the first `*` (checked before and after `{{var}}` interpolation)
     - `set`: `{ key, value, ttl_ms?: u64 (>= 1) }` (`SET [PX]`; URL-free value rule)
     - `hset`: `{ key, field, value }` (`HSET`; URL-free value rule)
   - `deleted`: `Option<u64>` (only valid with `delete` or `delete_pattern`).
   - `observe`: `Option<ObserveSpec>`.

7. **`compute`**:
   - Always `setup` (no `role` field). Computes a value into `save` (variable name).
     Both the result and any secret input become runtime secrets.
   - Exactly one calculation:
     - `hmac`: `{ algorithm: sha1|sha256|sha512, secret (synthetic or single {{var}}), message (1..=65536 bytes), format: hex|base64|base64url (default hex) }`
     - `totp`: `{ secret (single {{var}} base32) }` — RFC 6238 (HMAC-SHA-1, 30 s step, 6 digits; waits past boundary if < 5 s remain)
     - `basic`: `{ username, password }` (each synthetic or single `{{var}}`) — computes `Basic <base64(username:password)>`

8. **`log`**:
   - `service`: declared service name (must have `log_file` configured).
   - Exactly one of `contains` or `not_contains` (non-empty string, supports `{{var}}`).
   - `observe`: `Option<ObserveSpec>`.

9. **`sleep`**:
   - Always `setup` (no `role` field). `seconds`: `1..=70`. Cannot be nested inside `wait_until`.

10. **`wait_until`**:
    - `timeout_s`: `1..=1200`, `interval_s`: `1..=timeout_s` (default `10`).
    - `step`: nested `http`, `sql`, `log`, `redis`, `dynamodb`, or `sqs` step (inherits outer `role`).
    - Retries until the inner step matches or `timeout_s` elapses; final attempt
      determines outcome.
    - `observe`: `Option<ObserveSpec>`.

11. **`exec`**:
    - Executes a local command (`command` + optional `args`, `cwd`, `env`, `inherit_env`, `timeout_s`) with `env_clear()` and `dead_proxy`.
    - Optional `parse_json: stdout | { file: <path> }` with `expect` (`exit_code`, `stdout_contains`, `stdout_not_contains`, `json` conditions including `gt`/`gte`/`lt`/`lte`), `save`, and `observe`.

12. **`dynamodb` & `sqs`**:
    - Native SigV4 HTTP JSON-RPC calls against `aws.endpoint` (loopback-only by default) with automatic `aws.table_prefix` application, DynamoDB AttributeValue unmarshaling, `expect`, `save`, and `observe`.

13. **`chaos`** (frozen):
    - Controls a declared `chaos_providers` server (`provider: <name>`) with `action`:
      - `set_fault`: installs a `ChaosFault` (`normal`, `status`, `delay` `1..=30000ms` with optional nested `inner`, `timeout_after_accept` with `hold_ms` and optional `callback`, `drop`, `duplicate` `2..=5` times with `callback`, or `reorder` `2..=10` buffer with optional `order` permutation and `callback`), optionally scoped by `route_path`, `skip_calls`, and `for_calls`. When the callback of a fault takes from the request something that it does not have (`{{request.body.<path>}}`), it is not sent, and the run is `Inconclusive` (cause `spec`) at that step.
      - `reset`: restores normal routing (optional `clear_calls: true`).
      - `deliver`: immediately dispatches `callback` or `callbacks` (with optional `duplicate`, `delay_between_ms`, `reorder`, `order`) to a declared loopback service using `{{request.body.<path>}}` and `{{call_index}}` templates.
      - `flush`: flushes buffered reordered callbacks.
      - `inspect`: returns `{ count, calls: [{ index, method, path, headers, body, accepted, fault_applied, responded_status, timestamp_ms }], deliveries }` for `expect` and `save`.
    - Default `role`: `proof` for `inspect` or whenever `expect` is non-empty; `setup` otherwise. Supports `observe`.

14. **`clock`** (frozen):
    - Mutates the configured virtual `clock:` target (`action`: `{ advance: { seconds } }`, `{ set: { epoch_ms } }`, or `reset`). Defaults to `role: setup`. Supports `observe`.

### 4.7 `interleave`: the order of concurrent requests in the database

Two requests sent together meet in a window of less than a millisecond only by
luck. With `interleave`, anabasis puts a proxy between the services and the
database, Postgres or MySQL, and decides which request moves, one database command at a time. The proxy only
delays messages, so every order it makes is one the service can meet by itself.

```yaml
- type: http_concurrent
  name: charge-twice
  interleave: { schedules: 8 }        # search: try up to 8 orders
  # interleave: { order: [1, 2, 2, 1] }   # or repeat one
  requests: [ ... ]
```

| Field | Type | Description |
|---|---|---|
| `schedules` | `1..=500` | How many schedules to try. Each one is a whole clean run (reset, database clone, service start), and the search stops at the first one that fails. With `lifecycle.reuse_environment` they can share the services (see *Reuse* below). |
| `seed` | `u64` (default `0`) | Shuffles the schedules that have the same number of switches. `0` tries the earliest switch first. |
| `order` | `Vec<usize>` | The requests, numbered from 1 as in `requests`, in the order in which their commands go. |

Exactly one of `schedules` and `order`; `seed` only with `schedules`.

**Setup.** The spec needs `database` in `anabasis.yaml`, and the services must be
started by anabasis (`services.<name>.start` or `lifecycle.up`). Every
environment variable that holds a `postgres://` or `mysql://` URL with the host and
port of the database gets the address of the proxy instead, from
`services.<name>.env`, `slots.env` or the environment anabasis runs in. A service
that takes the port by itself (`DB_HOST` and `DB_PORT`) gets
`{{interleave.port}}`: the port of the proxy in these runs, and of the database in
all the others. When no service gets either, the run is `Inconclusive`, and the
error says so. Fixtures, `sql` steps, probes and the other
hooks go straight to the database. A run whose spec has no `interleave` starts no
proxy and is not changed in any way.

**What is scheduled.** Requests are sent one after the other, each one once the
one before has a command waiting. A command is a simple query or an extended
batch up to its `Sync` or `Flush`; `BEGIN`, `SAVEPOINT`, `RELEASE`, `SET` and `SHOW` are not
counted, because it does not matter when they run. After a command goes, nothing else moves until its
request sends the next one, is answered, or waits for a lock. The search first
runs one request after the other, then stops a request before each of its
commands and lets another one run to its end, and then tries pairs of switches.
One switch is enough for most races, so a budget as large as the number of
commands of a request covers them. A real request may have dozens of commands
(a login, a permission check, then the write), so a small budget may never switch
at the one where the race is: with `seed: 0` the search goes from the earliest
command on, and `schedules: 6` on a request of 55 commands switches only at the
first five, which are rarely the write.

**What a green covers.** A *single switch* stops one request before one of its
commands and lets another run to its end. A search that passes without having
tried all of them says so, in the `summary` and in the `warning` of the result
(which a suite shows too), and names the step:

```text
'charge-twice': only 5 of 54 single switches were tried, so a race at a command that was never switched was not looked for; raise schedules to 55 or more to try them all, or change seed to try others
```

Only the switches before a request is answered count, in the tried and in the
total. A service may go on with the database after it answered (an audit trail,
the end of a transaction it left open): those commands are in `order`, and a
switch there hands over to the other request only because this one is already
done, so a request that answered after 32 of 55 commands has 31 single switches,
not 54. They are still tried, in the same place of the search, and covering all
of them takes `schedules` for all 54. `before_answer` in the burst has, for each
request, how many of its commands went before the answer.

When some request has not yet run first, the total is not known: the note says
`only 5 of at least 20 single switches` and asks for more `schedules`, with no
number to reach. With every single switch tried there is no note. A failure has
none either. `schedules` is at most `500`: for a request with more commands than
that, `seed` is the way to try others.

**Locks.** When a command waits for a lock (asked of the
database on a connection of its own), the request that holds it goes on. `lock_waits` counts
those commands. This is why an `order` recorded with a bug still runs once the bug
is fixed: the database refuses the order, and the run goes on with what is
possible. Entries for a request that was already answered are skipped, and
`unmatched` counts the commands that did not match. Commands left over at the end
of a stretch of the `order` are normal. What matters is whether each interruption
it asks for happened: an `order` interrupts a request when it moves to another one
and asks for the first again later (`1, 1, 1, 2, 2, 1`). If that request was
already answered at that point, there was nothing to interrupt, and the requests
ran one after the other. A run like that which passes, with no command that waited
for a lock (`lock_waits` is `0`) to explain it, has a `warning` that names the
request, the command after which the interruption was asked and the one it was
answered after (`before_answer`):

```text
'charge-twice': the order interrupts request 1 after its command 51, but it was answered after 32, so the requests may have run one after the other and this pass may have tested nothing; search again with schedules and write down the new order
```

An `order` recorded from an old bug can stop reaching the point of the race and
pass without testing anything. The result and the exit code do not change. The same warning shows up in the repro of `explore` when its
`order` was written from a switch after the answer: that switch interrupts nothing.

**Report.** `interleave` in the result of `run` and in the line of the step in
`steps.jsonl`:

```json
{ "schedules": 2, "orders": 2,
  "bursts": [{ "step": "charge-twice", "order": [1, 2, 2, 1], "connections": 2, "together": 2, "lock_waits": 0 }],
  "reach": [{ "step": "charge-twice", "switches_tried": 1, "switches_total": 3 }] }
```

`before_answer` is the number of commands each request sent before it was answered.
`reach` has one entry for each step that searches, never added across steps:
`switches_tried` of `switches_total` single switches (see *What a green covers*).
`total_at_least: true` appears when `switches_total` is only what is known so far.
Reports from before it have no `reach`.

The summary of a failure has the order. `together` is the most requests that were
at the database at the same time: with 5 requests and a pool of 2 it is 2, and
that is all that was ordered. `background` lists the commands that belong to no
request, and were not held.

**Whose a command is.** Only one request runs in the service at a time, so a
command that comes is of the request that is running, or of one that was silent
for so long that another one went, unless the service sent it by itself (a cron, a
worker, a health check). The words do not tell, because with an ORM a cron and a
request send the same ones. So a command whose words were also seen before the
first request of the run waits, and two things tell:

- *The connection.* When the service had sent these words on this connection, and
  no request ever used it, it is most likely a worker's: it passes as soon as the
  request goes on without it (another command, or its answer).
- *The time.* On any other connection it is held as of the request when it came
  within 10 ms of something the request did (sent a command, got an answer, opened
  a connection), or on a connection opened during the burst, because a request may
  use two connections at once. Otherwise it passes when the request goes on without
  it.

When the request stays silent instead, for 30 ms right after it moved and for
200 ms otherwise, the command is its own, and is held as any other one. All this
is about the first command of a transaction, and the others follow it. In a
transaction taken for the service's, a command the service never sent before is
held all the same. A transaction that was open when the requests were sent is the
service's.

A command that is only likely to be of a request counts for `together` once the
request goes on right after it. So a worker does not stand in for a request that
waits for a lock in memory.

**When the order was not controlled**, `uncontrolled` says why, and a run whose
answers were all as expected is `Inconclusive` (exit `2`), never `Pass`:

- fewer than two connections reached the database (a pool of size 1, a lock
  inside the process or in Redis), or no two requests were there together;
- the `order` asks for a request that is not at the database, not waiting for a
  lock and not answered;
- the service asks for TLS: the proxy has none, so turn it off for this database (`sslmode=disable` in Postgres);
- the hold may have changed an answer (`disturbed: true`): a request was held for
  1.5 s, also one that was already answered, the database ended a command or a
  connection by a timeout, the service cancelled a command, or a connection
  closed in the middle of one. Then a wrong answer does not count as a failure
  either. A search tries such a schedule once more.

A failure without `disturbed` stays a failure, controlled or not.

**Cause** (Section 6.5):

| Result | `cause` |
|---|---|
| `Fail`, with the order controlled or not | `product` |
| Not controlled because the service or the spec leaves nothing to control: a pool of 1, a lock outside the database, an `order` that cannot be followed, TLS, no variable with the URL of the database | `spec` |
| `disturbed`, or the proxy could not ask the database about locks | `environment` |
| A schedule took the service down | `product` |

A search goes on after a schedule that was not controlled, except the first one,
because what stops that one stops all of them. The result is then the first
inconclusive one, or the one with cause `product` if there is one. When a
disturbed schedule was tried again, the result has a `warning` that says so, also
when it passed: the answers of a disturbed burst say nothing about the product,
and the second try checks the same schedule. `phases` adds up every schedule.

**In a suite.** The second attempt of a spec runs the same search, with the same
schedules in the same order, so a race fails both and is `Fail`, not `Flaky`. An
attempt that was not controlled (cause `spec` or `environment`) followed by `Pass`
is `Pass` with a warning, as in Section 6.2.

**Reuse.** With `lifecycle.reuse_environment` the schedules of one search share
their services, and the proxy these were started with, instead of starting them
once per schedule. Everything else goes back to clean before each one, as in
Section 6.5. A single run (`order`) and the first schedule always start their own
environment, and never one that another spec left.

The switches are planned from the commands the first schedule sent, so a service
that keeps something in memory (a cache it fills once) would not be stopped where
the plan says. To rule that out, the first schedule is repeated on the kept
services. Only when every request sends the same commands in the same order are
they used for the rest. Otherwise every schedule starts its own environment, and
the result has a `warning` that says so. This repeat is not counted in
`schedules`. What it cannot see is memory that sends no command to the database.

A schedule that does not pass on kept services is repeated at once on new ones,
and that repeat is the result, with its `order`. When the repeat passes and the
first one had blamed the product, the result is `Inconclusive` (exit `2`) with
cause `product`, never `Pass` and never `Fail`: either the bug is intermittent, or
the service remembered something. The search goes on, in case another schedule
fails for good. A second attempt in a suite starts new services for every
schedule.

**MySQL.** It works in 5.7 and 8.0, with these differences:

- It needs `database.admin_url`, of a user with `PROCESS`, and in 8.0 also with `SELECT` on
  `data_lock_waits`, `data_locks` and `threads` of `performance_schema`: the role of the services does
  not see who waits for whom. What is missing is said before the services start.
- Only waits for a row are followed. When a command waits for a `GET_LOCK`, for `LOCK TABLES` or for the
  definition of a table (`ALTER TABLE`), the order is not controlled, and the result says for which one.
- What commits or reads is counted and waits for its turn, also when it does not look so: DDL, `SHOW`
  (but `SHOW WARNINGS`), a `SET` with parentheses, and with a transaction open also `BEGIN` and
  `SET autocommit`. `SELECT @@variable` is not counted.
- 5.7 takes about 0.1 s to say who has a lock each time that a wait begins. When another program reads
  `INNODB_TRX` without pause it never says so, and the order is not controlled.
- When the server keeps a connection after a `KILL` (Section 3.3.1), the search ends there, and the
  summary says how many schedules it had tried.

**Limits.** Only commands of the database are ordered: what a request does in Redis, in
a queue or in memory runs when it runs. The proxy offers no TLS to the services. A lease or lock that expires in less than
1.5 s can expire because of the hold. A connection pooler between the service and
the database hides which connection waits for which. When one service goes through the
proxy and another one around it, only the commands of the first are ordered, and nothing
says so: give both the port or the URL.

Whose a command is comes from what is seen. These are not held, and only
`background` shows them:

- a command that a request sends together with another one, when its words and its
  connection were used by the service before the first request and by no request
  since;
- a command whose words the service also sends by itself, when a request sends it
  on a second connection more than 10 ms after it last did something;
- a command that begins after its request was answered.

These are held, but may be counted for the wrong request, which adds to its
switches or makes a recorded `order` match less:

- a command of a cron that uses the connections of the requests, when it comes
  within 10 ms of something the request did, or while it computes. On a busy
  machine it may stand in for the request, and the search then ends without control
  (exit `2`), with the reason. On a connection of its own it adds nothing;
- a command of a worker that the service had not sent before the first request,
  such as the update of an outbox that was empty until then. When it comes while a
  request waits for a lock in memory, `together` counts it too;
- a command of a request that was silent for more than 250 ms, as when it waits
  for another service, if the one that went instead is not at the database either.
  A race right after such a pause can be missed.

An `order` says which request goes, not which command. When a request uses two
connections at once, the one that comes first is up to the service, so a recorded
`order` may stand for other commands the next time, and a repeat of it may pass
with the bug still there. For such a request keep `schedules`. Its search may also
end without control (exit `2`), with the reason.

A part of the service that reaches the database by another address (a replica, a
Unix socket, a URL built from parts) is not seen at all.

---

## 5. Formal Verification Contract (`formal:` & `everystate::conform`)

The optional `formal:` block in a reproduction YAML binds real runtime
observations to a TLA+ specification checked directly in-process via
`everystate::conform::check_trace`.

### 5.1 Alignment with `everystate::conform`

| `formal:` field | `everystate::conform` equivalent | Default |
|---|---|---|
| `spec` | Root `.tla` module path (resolved relative to worktree/repo, then config dir) | required |
| `cfg` | Configuration `.cfg` path (optional if `specification`/`init`+`next` or default `<stem>.cfg` is used) | `<stem>.cfg` if exists |
| `specification` | Inline `SPECIFICATION` override | from `.cfg` |
| `init` / `next` | Inline `INIT` / `NEXT` overrides (mutually exclusive with `specification`) | from `.cfg` |
| `constants` | Inline `CONSTANTS` map (`BTreeMap<String, Value>`), merged on top of `.cfg` | `{}` |
| `invariants` | Additional `INVARIANT` names checked on every matched frontier state | from `.cfg` |
| `hidden` | `ConformOptions.hidden` (`0..=64`) — max unobserved TLA+ steps before each observation. Above `0` it requires `hidden_actions` | `0` |
| `hidden_actions` | `ConformOptions.hidden_actions` — the actions of the model such an unobserved step may be | `[]` |
| `stutter` | `ConformOptions.stutter` — whether an observation without an action, after the first, may be the state unchanged. With `false`, a step of `hidden_actions` has to have happened, so `validate` refuses such an observation (exit `3`) when nothing is listed | `true` |
| `limit` | `ConformOptions.limit` (`1..=1_000_000`) — max candidate spec states per observation | `100_000` |
| `constraints` | `ConformOptions.constraints` — enforce `CONSTRAINT` / `ACTION_CONSTRAINT` from `.cfg` | `true` |
| `mode` | `strict` (default: mismatch/invariant fails the run) or `advisory` (report only) | `strict` |
| `probes` | Named reusable read-only probes (`sql` / `http` / `redis` / `exec` / `dynamodb` / `sqs`) executed when referenced by `observe` | `{}` |
| `observe_defaults` | Optional default `{ probes, state }` inherited by `formal.initial` and every `steps[*].observe` with field-level merge/override | `None` |
| `initial` | Optional `ObserveSpec` captured before step 1 (after fixtures/redis seed); may be `{}` when `observe_defaults.state` is non-empty | `None` |

`ConformOptions.behavior` is always enabled (`true`) so every conforming run (or
invariant counterexample) yields a concrete `Vec<everystate::conform::BehaviorStep>`
witness for replay and suite action coverage.

#### What counts as observed

Every step the model takes has to be observed, or be one of `hidden_actions`.
What it takes for an action to be observed depends on the step that names it:

| The step | Its `observe` | What the checker takes from it |
|---|---|---|
| asks the service (Section 5.3) | `action` | It happened: the step passed only with an answer that says so. |
| asks the service | `burst` | What the answer to each request says: it happened, it did not, or either (see [Concurrent requests](#concurrent-requests-observeburst)). |
| only reads | `action`, not in `hidden_actions` | It happened, if a value read shows it. Otherwise there is no verdict (`trace-error`, exit `2`, cause `spec`). |
| only reads | `action`, in `hidden_actions` | It happened, now or unobserved before an earlier observation. |
| is done by the test itself | `action` | It happened, and says nothing about the service. |
| any | neither `action` nor `burst` (`observe: {}`, or only `state`) | Nothing happened: the state is the one before, or the one that `hidden_actions` lead to. |
| any | none | Nothing. The next observation is compared with the last one. |

- **An observation without an action is not a step.** If the state changed, it is
  a mismatch, and the message says which action would explain it: write it in
  `observe.action`, or list it if it is internal. A trace whose first observation
  names no action starts there, in an initial state of the model.
- **Nothing shows an action that a read names** when the action changes nothing
  that is read there, when every value read is the one that the observation before
  read, or when the trace up to there conforms without the action and without
  unobserved steps. That is so when the action changes only what the spec does not
  read, and when the value went back to what it was. Only what comes from a probe,
  an answer or a variable counts as read: a constant in `state` shows nothing. A
  value that the model only reaches after the action does show it. The
  service may be right, so the run is inconclusive and the message has the ways
  out: read a value that shows the action, list it in `hidden_actions`, or name it
  on the request that asks for it.
- **An action says all of its parameters,** in `action` and in `burst`, as an array
  or by name. With one left out, a step on `t2` would pass for one on `t1`.
  `validate` refuses it (exit `3`), and a run is inconclusive. When only the
  service knows which one it was, such as the winner of a race, read it:
  `params: [{ from: probe.race.winner }]`. `validate` also refuses parameters that
  the action does not have, too many or too few of them, and fixed values that no
  step of the model has. An action that chooses by itself, with the `\E` inside
  (`ApproveAny == \E t \in Open : Approve(t)`), has no parameters: to observe it
  does not say which one it was.
- **`observe.action` is for a request with one kind of answer.** When `expect` accepts
  a 2xx and something else, or a 5xx, only the answer can say what happened, so `validate`
  refuses `action` there and shows the `burst` to write. A list of only 2xx, or an
  answer such as `expect: 422` alone, is fine: some actions end that way.
- **Something has to be read.** A spec in which no step's observation takes a value
  from a probe, an answer or a variable is refused (exit `3`): any service would
  pass. What `formal.initial` reads, before the first step, does not count.
- `validate` reports all of this at once, each with its step.

What is in neither table nor list is not checked: a variable of the model that no
observation reads can have any value the model allows.

#### Unobserved steps (`hidden` and `hidden_actions`)

By default every step the model takes has to be observed. If the system does
something the model forbids, the trace does not conform.

`hidden: N` lets the checker insert up to `N` unobserved steps before each
observation. That can hide a bug: a wallet that refunds a transaction nobody
approved conforms if the checker may insert the missing approval. So the
actions that may go unobserved are named, one by one:

```yaml
formal:
  hidden: 1
  hidden_actions: [ReadBalance]   # internal: no request or probe shows it
```

- List only internal steps, such as the read half of a read-then-write. Do not
  list an action that a request, a job or a webhook performs: observe it.
- `validate` refuses (exit `3`) `hidden` or `formal.default_hidden` above `0`
  without `hidden_actions`, a name that is not an action of the model, and a
  name that does not stand for one action (below). There is no way to allow
  every action: `Next` itself, the name of the steps that have no operator of
  their own, is refused too.
- An inferred step has `inferred: true` in `formal.json` and is not coverage
  (Section 5.3).
- The orders of unobserved steps multiply, and with many of them the search passes
  `limit`. The checker then leaves out the listed actions that cannot make a difference:
  the ones that change nothing that is observed, checked by the configuration, or read by
  another action that matters, as told from the text of the model. The answer is the same
  as with them, also when it is `mismatch`, and `formal.json` says which were left out. If
  the search still passes the limit, it searches again with `0`, `1`, ... unobserved steps, up to
  the first number that passes the limit too. A trace that conforms with fewer of
  them conforms with `hidden` of them, because the same behavior is there, so it
  `conforms`, and `message` says with how many. One that does not is still `limit`,
  never `mismatch`: the service may have taken more steps, and `message` says up to
  how many were searched.
- The service does not wait for the test to look, so a listed step may also come
  after the observed action: `observe: { action: OpenAndDebit }` matches a state
  in which an internal step already followed the debit.
- For the same reason, a step that only reads (`sql`, `wait_until`, a `GET`, ...)
  and names a listed action in `observe.action` matches also when the action
  happened before an earlier observation. It must have happened by then.
- If a listed action undoes an observed one, a state that never changed conforms
  as "it happened and was undone". The report then does not count the action as
  covered (Section 5.3).
- The first observation, when it names no `action` (usually `formal.initial`),
  has to match an initial state of the model. Steps before it are unobserved.

**A name has to stand for one action.** The checker calls a step by the
innermost operator it can take apart. A step it cannot take apart, or one
written in place, gets the name of the group around it:

```tla
System == \/ \E i \in 1..Len(q) : Post(i)          \* called System, not Post
          \/ paid > 5 /\ paid' = 0 /\ UNCHANGED q   \* called System
```

To list `System` would let both go unobserved, so it is refused, and the message
says what is inside. Conditions on the current state, `\E` and `LET` do not
count. What is left of the definition is a group when:

- a `\/` has the step of another named operator as an alternative, next to
  anything else: another operator, or a step written in place. When other
  changes stand next to the `\/`, as in `(A \/ B) /\ x' = 1`, it takes two named
  operators, because a single one may be a helper. `UNCHANGED` is not a change;
- an `IF` or a `CASE` that is all of the step chooses between the steps of two or
  more named operators;
- all it does is to apply an operator that is a group;
- different operators have that name, in two `LET`s or two modules.

These stand for one action, and are accepted:

- `Settle(i) == Guard /\ DoSettle(i)`, and `AnyPost == \E i \in 1..Len(q) : Post(i)`:
  one operator does all of it. With a second one next to it, `AnyPost` is a group;
- `Approve(t) == \/ ... \/ ...`, with alternatives that have no names. The checker
  cannot tell whether they are cases of one action, so what is written in place
  under a name is what the name allows;
- `IF c THEN Reject(i) ELSE x' = 1 /\ ...`: one case is left to an operator, and the
  others are written in place;
- `x' = 1 /\ IF c THEN SetA ELSE SetB`: the operators say how some of the variables
  change, next to `x' = 1` or to an `UNCHANGED`. They are helpers, not steps.

A group whose actions the checker takes apart is not needed in the list: each
action has its own name there. To list one that lost its name, move the `\E` into
an operator of its own (`AnyPost`), and give a step written in place an operator.
If a name is an operator of the model but not the name of a step, the message says
which name its steps have, and why.

To observe a group (`observe.action`, or a key of `calls`) is allowed. It says that
one of its actions happened and not which, and coverage counts all of them as one
action. `validate` warns about each such name in `formal_models[].model.warnings`.

#### Concurrent requests (`observe.burst`)

An `http_concurrent` step is observed once, after all of its requests. Its
`observe.burst` names the action of each request, one entry per request in the
same order:

```yaml
- type: http_concurrent
  name: open both
  requests:
    - { service: wallet, method: POST, path: /tx/open, body: { tx: t1 } }
    - { service: wallet, method: POST, path: /tx/open, body: { tx: t2 } }
  expect: { status: 200 }
  observe:
    burst:
      - { action: OpenAndDebit, params: [t1] }
      - { action: OpenAndDebit, params: [t2] }
```

The actions may happen in any order, each at most once, and only as the answers
say:

| Answer to the request | Its action |
| --- | --- |
| 2xx | has to have happened |
| 4xx, or a status listed in `refused` | must not have happened |
| 2xx, with `effect_optional: true` | either |
| any other status (3xx, 5xx) | either |

So two `200`s with a single effect are a mismatch, and so is a `409` for a
request that took effect. The message names the request: `Wrong answer: request
2 answered 200, but its action OpenAndDebit(t2) did not take effect.`

Each entry takes these optional fields:

- `effect_optional: true`: a 2xx may come without the effect, because the
  request is an idempotent replay or the API answers `202` before doing the
  work. A refusal is still a refusal.
- `refused: [409, 5xx]`: the statuses that mean a refusal, instead of any 4xx.
  `[]` means that no status does. A 2xx cannot be listed.
- `refused_when_disabled: true`: a refusal is right only if the model had the
  action disabled at some point between the previous observation and this one,
  the end included. The checker looks for a way from one to the other, through
  the `hidden_actions` and the other requests of the burst, that passes through
  such a state. Without one, the refusal is a mismatch. If `hidden_actions` can
  disable the action and enable it again, that way always exists. `explore`
  writes this for the calls an internal action may disable (Section 5.4).

Write `null` as the entry of a request that is no action of the model, such as a
read: `burst: [null, { action: Refund, params: [t1] }]`. It may have no effect.

`burst` is mandatory in the `observe` of an `http_concurrent` step, also when the
state comes from `observe_defaults` (`observe: {}`), and `observe.action` cannot
take its place. Without it, the checker would accept one step of any action, or of
the named one, and ignore what the other requests answered. `validate` and `run`
refuse the spec (exit `3`) when `burst` is missing or does not have one entry per
request, and the message shows the `burst` to write.

A timeout or a dropped connection does not tell whether the action happened. It
makes the run inconclusive, as in any other step.

The allowance ends with the step, needs neither `hidden` nor `stutter`, and its
actions count as observed. `burst` replaces `action` and `params`. `explore`
and `synthesize` write it for the bursts they generate.

An `http` step may also have a `burst`, of one entry. It is the way to ask for
something that may be refused, and check that the answer is true:

```yaml
- type: http
  name: refund before the approval
  service: wallet
  method: POST
  path: /tx/refund
  body: { tx: t1 }
  expect: { status: { one_of: [2xx, 4xx] } }
  observe:
    burst: [{ action: Refund, params: [t1] }]
```

In `one_of`, `4xx` stands for the whole class.

#### Forbidden calls (`explore`)

At about half of the states it visits, `explore` also asks for an action that
the model does not enable there, with parameters the model knows. The API has to
refuse it and change nothing. It is a bug if the observed state changes, if the
answer is a 2xx (unless the action is `effect_optional`), or if it is any other
status that is not a refusal, such as a 5xx.

It applies to the `calls` of the action map (Section 5.4) that are a single
request. Each one takes:

```yaml
calls:
  Refund:
    POST: wallet/tx/refund
    body: { tx: "{{param.0}}" }
    expect: 200
    effect_optional: true   # default false; also used in the bursts
    refused: [409, 422]     # default: any 4xx; also used in the bursts
    try_forbidden: false    # default true
```

- Use `try_forbidden: false` when the model disables the action only to stay
  small, such as a counter with a maximum, and the API may rightly accept it.
- A call is not made when its request is also the request of an action the model
  enables in that state (two outcomes of one request), or when it needs a
  variable that no earlier step saved. With `refused: []` it is never made.
- Nor is it made when the model would allow it after some `internal` actions,
  which the service may have done by the time the request arrives. `explore` looks at
  up to 256 such states, and when there are more, only at what decides whether that
  call is allowed: internal actions that cannot change it do not count.
- When that is still too many states, the call is made as the last one of a walk. The
  checker judges the answer against every internal step the model allows, so a service
  that is right to accept it passes, and one the checker cannot judge has no answer.
  If the same request may then be that of another action, it is not made.
- `forbidden_skipped` in `explore.json`, and a table in `explore.md`, say which actions
  were passed over for those two reasons, how many `times`, and whether no walk asked for
  one at all (`never_asked`). That is not green (exit `2`), because nothing says that the
  service refuses the action. `--allow-unanswered` does not accept it, since it is about
  an action and not about a few walks: raise `--iterations`, give an internal action a
  wait, or say `try_forbidden: false`.
- `forbidden_not_tried` in `explore.json`, and a table in `explore.md`, say which actions of
  `calls` the model forbids in some state of the walks and are never asked for there, with the
  reason: it is not a single request, `try_forbidden: false`, or `refused: []`. It only says what
  was not looked at, and does not change the result. A state where `internal` actions leave too much
  open to tell does not count.
- The state is read through the probes of `formal.observe_defaults`,
  `formal.initial` and the action's own `observe`. Values taken from the
  response (`step.*`) and constants are left out, since they describe a success.
- What needs a variable that no earlier step saved is not read. When nothing can
  be read, the call is judged by its status alone. A name that no step of the map
  saves is an error (Section 5.4).
- The calls do not count toward `--max-depth` or action coverage.
  `forbidden_calls` in `explore.json` says how many were made.

The bug's `summary` says in one line what was asked, in what state, which guard
of the model is false there and what the API did. The generated
`repro-<n>.yaml` fails on its own with `anabasis run`.

### 5.2 Probes & State Projection

A probe in `formal.probes` is a read-only data source:
- `sql`: `{ query: String }` (runs in `READ ONLY` transaction; result is row array `0.col`)
- `http`: `{ service: String, method: GET, path: String, persona?: String, headers?: ... }`
- `redis`: `{ key?: String, keys?: String, queue?: String }`
- `exec`: `{ command: String, args?: [String], ... }`, a local command that only reads
- `dynamodb` and `sqs`: the actions that only read, as in the steps of the same names

An `ObserveSpec` (used in `formal.initial` or on any step's `observe:`) emits
one JSON observation line for `everystate::conform::read_observations`:

```yaml
observe:
  action: OpenAndDebit               # optional TLA+ action name
  params: ["t1"]                     # array or { param_name: value }, all of them (Section 5.1)
                                     # to tie the answer to it, use `burst` (Section 5.1)
  probes: [wallet, tx]               # optional probe names to execute immediately after this step
  state:                             # TLA+ variable name -> projected JSON value
    available:
      from: probe.wallet.0.available # reads from probe.<name>.<path>, step.<path>, or var.<name>
      as: int                        # raw (default) | int | bool | string | set | list
    status:
      t1:
        from: probe.tx.0.status
        default: "NONE"              # substitutes when SQL/JSON value is null or missing
      "...": 0                       # everystate::conform::REST_KEY — other keys (t2, t3) unconstrained
```

Projection rules:
- **Partial records & functions (`REST_KEY`):** Any JSON object in `state` may
  include `"..."` (matching `everystate::conform::REST_KEY`), telling `everystate`
  that unspecified record fields or function domain keys are unconstrained.
- **Typed value expressions:** Each leaf in `state` can be:
  - A direct JSON/YAML literal (int, bool, string, array, object) with `{{var}}`
    interpolation in strings; OR
  - A projection descriptor object `{ from, as?, default?, omit_if_null?, map?, divide_by? }`:
    - `from`: `probe.<name>.<path>`, `step.<path>` (current step's response/rows), or `var.<name>`.
    - `as`: `raw` (default), `int`, `bool`, `string`, `set`, `list`.
    - `default`: fallback JSON value when `from` resolves to `null` or missing
      (critical because `everystate::conform::matches` never matches JSON `null`).
    - `omit_if_null`: `bool` (default `false`); if `true` and resolved value is
      `null`/missing, omits this variable/key from the observation (leaving it unconstrained).
    - `map`: `BTreeMap<String, Value>` value translation table (e.g. mapping a
      device UUID or DB status to a TLA+ model value like `"a"` or `"NONE"`).
    - `divide_by`: `Option<i64>` (optional integer divisor for scaling real cent
      amounts into abstract TLA+ integer units).
- **Reusable Observation Defaults (`formal.observe_defaults`):** To avoid
  repeating `probes:` and `state:` on `formal.initial` and every step's
  `observe:`, declare `observe_defaults: { probes: [...], state: { ... } }` once
  under `formal:`:
  ```yaml
  formal:
    spec: WalletLedger.tla
    probes:
      wallet_state:
        type: http
        service: wallet
        method: GET
        path: /state
    observe_defaults:
      probes: [wallet_state]
      state:
        available: { from: probe.wallet_state.available, as: int }
        status: { t1: { from: probe.wallet_state.status.t1 }, "...": 0 }
        debits: { t1: { from: probe.wallet_state.debits.t1, as: int }, "...": 0 }
        refunds: { t1: { from: probe.wallet_state.refunds.t1, as: int }, "...": 0 }
    initial: {}
  steps:
    - type: http
      name: open-t1
      ...
      observe: { action: OpenAndDebit, params: [t1] }
  ```
  Resolution rules (`ObserveSpec::resolve_with_defaults`):
  - **`probes`**: order-preserving deduplicated union (`observe_defaults.probes`
    followed by any additional probes declared in `observe.probes`).
  - **`state`**: recursive JSON-object merge — when both default and override
    entries are plain nested maps (not projection descriptors `{ from: ... }`),
    they merge key-by-key so a step can override a single nested key (e.g.
    `status.t1`) while keeping the rest intact; when the override leaf is a
    projection descriptor (`{ from: ... }`), scalar, or array, it replaces the
    corresponding leaf from `observe_defaults.state`.
  - **Validation**: `observe_defaults.probes` are validated against
    `formal.probes`, and `observe_defaults.state` follows the same rules as
    `ObserveSpec.state`. `formal.initial: {}` and `observe: {}` are accepted
    when the resolved `ObserveSpec` has a non-empty `state` (or `action`), and
    remain rejected when no effective `state` or `action` is present.
  - **Synthesis & Exploration**: When the action map declares
    `formal.observe_defaults`, `anabasis synthesize` and `anabasis explore`
    preserve `observe_defaults` and compact redundant `probes`/`state` entries
    from `formal.initial` and generated steps while preserving exact resolved
    semantics.
- **Example (`Shipment.tla`):** `Orders = {o1, o2, o3}`, `available` projected
  from `stock.available`, `status` projected as `{"o1": <order.status>, "...": 0}`,
  `taken` projected as `{"o1": <count>, "...": 0}`.
- **Example (`UploadLink.tla`):** `status` projected as string, `required` as a JSON
  array of photo names (matches a TLA+ set), `boundTo` mapped from `deviceId`
  (with `default: "NONE"`), `uploads` as `{"COVER": <count>, "...": 0}`, `emitted`
  as an outbox event count. Both models are in `crates/anabasis/tests/fixtures/formal`.

### 5.3 Formal Semantics Across Commands

| Command | Formal Behavior |
|---|---|
| `run` | Runs `everystate::conform::check_trace` over the collected observations and writes `formal.json` (status, matched/total observations, `Report` diagnostics, witness `BehaviorStep` list, raw observed JSONL). In `strict` mode: `conforms` → ok; `mismatch` or `invariant` → `Fail` (exit `1`); `limit`, `trace-error`, `assumption`, or `error` → `Inconclusive` (exit `2`). |
| `pair` | Formal conformance participates in every run's `Pass`/`Fail`/`Inconclusive` verdict. A bug that breaks a TLA+ transition or invariant fails on `before` and passes on `after` → `Valid` (exit `0`). |
| `mutant` | **A mutant is killed (`Fail`) if it breaks EITHER a concrete step assertion OR formal conformance (`mismatch` / `invariant`).** Formal `limit`/`error`/`trace-error` yields `Inconclusive`, never `Kills`. |
| `mutant` with a folder | Evaluates every patch (2× clean + 2× mutated per patch), separating **concrete kills** from **formal TLA+ kills** (`KilledByBoth`, `KilledByFormalOnly`, `KilledByConcreteOnly`, `Survived`, `Flaky`, `Inconclusive`, `NotRun`) to compute `combined_score_pct`, `concrete_score_pct`, and `formal_score_pct`, enforcing optional `--min-score` / `--min-formal-score` gates. |
| `run <DIR>` | Aggregates per-spec formal verdicts, collects concrete witness summaries, and computes **TLA+ action coverage** per spec (`covered_actions / total_actions`) in `suite.json` and `suite.md`. Only what the service was seen to do in conforming runs is covered (see below). `inferred_actions` and `simulated_actions` are listed apart, and stay in `uncovered_actions` with their witness. `uncovered_by_risk` orders every uncovered action, with the reason and the next step of each (see below). |
| `explore` | Uses `everystate` to drive coverage-guided sequential and concurrent (`http_concurrent`) traces against a live API (strict formal conformance always active), automatically delta-debug shrinking any `FormalStatus::Invariant`, `FormalStatus::Mismatch`, or concrete proof failure into minimal `repro-<n>.yaml` + dual-track `repro-<n>-replay.{html,md}`. `gaps` in `explore.json` says why each uncovered action is uncovered. A walk with a formal `limit`/`error`/`trace-error` has no answer, and is never a pass (Section 6.2). |
| `pr-proof` | Aggregates formal action coverage from `suite.json` (covered actions only, `inferred_actions` and `simulated_actions` apart, with per-model baseline deltas and `--no-formal-regression` gate when `--baseline-suite` is supplied), `mutant_suite.json`, `pair.json`, `mutant.json`, and `explore.json` into `pr-proof.json` + `pr-proof.md`, with the SHA-256 of each file and a secret audit. |
| `replay` | Renders **two synchronized tracks** in `replay.html` and `replay.md`: (1) concrete execution steps (`steps.jsonl`) and (2) formal conformance trace (`formal.json`, showing matched observations, inferred hidden/stuttering steps, and full mismatch/invariant diagnostics `before`/`nearest`/`enabled`/`hints`). |

**What counts as covered.** An action is covered when a conforming run saw the
service do it. That depends on the step that observes it:

| The step | Its action is |
|---|---|
| asks the service: `http` to a service (not a `GET`), `exec`, `sqs` `send_message`, `chaos` `deliver` and `flush` | covered; in `inferred_actions` if nothing it changes looks different and the checker had to add steps that undo it, or that it undoes, or if the answer does not tell whether it happened (a 5xx, a 2xx with `effect_optional`) and no value read shows it |
| only reads: `sql`, `redis`, `log`, a `GET`, `wait_until`, DynamoDB and SQS reads, `chaos` `inspect` | covered if a value read is new, and is what the action made it; otherwise in `inferred_actions` |
| is done by the test, before the first step (`formal.initial`) or in place of something outside the service: `sql_write`, `redis_write`, `clock`, a request to a `provider`, DynamoDB writes, `sqs` `purge_queue`, `chaos` `set_fault` and `reset` | in `simulated_actions` |
| none: the checker placed it between two observations | in `inferred_actions` |

Inferred and simulated actions stay in the total and in `uncovered_actions`, so
they lower the percentage, and `--no-formal-regression` does not count them. An
action that one run covers is covered, whatever the others did.

**Uncovered actions by risk.** `suite.json` has `uncovered_by_risk`, every
uncovered action of every model in the order to cover them, and each
`formal_coverage` entry has `risk` with the same actions of its model and the
`basis` of the numbers. `suite.md` opens the coverage with the first 15 that can
be covered now. It only orders and explains: coverage, verdicts, exit codes and
`--no-formal-regression` are the same without it, and a `suite.json` written
before it reads as before.

An action is as risky as the invariants that watch what it changes, and an
invariant counts for what it can tell apart. Nothing is declared by hand:

- *changes*: the variables whose value the action changes in the steps it takes
  from the state of the witness search where it first fires (a variable it only
  keeps with `UNCHANGED` is not one). Only the model decides it, never what else
  is covered. It is looked at for every action the model fires, covered or not;
- *weight* of an invariant (`basis.invariants`): the share of the actions the
  model fires (`actions_firing`) that change nothing it reads, from `0` to `1`,
  to three decimals. `touched_by` is how many do. An invariant that nearly every
  action touches, such as a type check, weighs almost nothing, with no rule about
  its name or about how many variables it reads. One that only reads what some
  of the actions change weighs more, even if it is a type check: the rule cannot
  tell them apart. An invariant whose reads could not be told is in
  `basis.ignored`;
- *guarded_by*: the invariants, with a weight above `0`, that read one of the
  changed variables;
- *score*: the sum of their weights, to three decimals. `watched_changes` (how
  many of the changed variables some counted invariant reads) breaks a tie.

Each entry has a `kind`, which is also its next step (`next_step`), and `reason`
says why it is there:

| `kind` | When | Next step |
| --- | --- | --- |
| `write_spec` | the model reaches it and no run did | follow the shortest path of the witness |
| `observe_value` | runs only inferred it | observe a value it changes |
| `service_does_it` | runs only simulated it | make the service do it, not the test |
| `raise_budget` | not reached within the witness budget | raise `max_states`/`max_depth`, or see if the model can fire it |
| `review_model` | no state of the model fires it | fix or remove the action |

The order is: the first three kinds before `raise_budget` before `review_model`
(what cannot be covered yet never ranks above what can), then a higher `score`,
more `watched_changes`, the shorter witness, the name of the action and of the
model. An action the model never fires has no `changes` and no score. With no
invariant of any weight, every score is `0` and the order is the shortest
witness. The weights are relative to one model, so a score does not compare
exactly between models, and a model with many invariants tends to rank above one
with few; the list does not interleave models, because that measured no better.
It ranks what to cover first, not how safe a model is.

**Marking a model.** `formal.priority_models` (Section 3.8) lists the specs whose
errors cost more, for what no model can say about itself, such as money leaving.
It says priority, not what the priority is. The uncovered actions of a marked
model rank with their score counted twice, so they move up among what can be
covered now, and never above a different tier. The score shown is still the
model's own; `reason` says that the mark counted, and the model's entry in
`formal_coverage` has `priority: true`. With no mark the order is the one above,
unchanged. Coverage, verdicts, exit codes and `--no-formal-regression` do not
depend on it.

### 5.4 Action Maps

`explore` and `synthesize` read an action map: for each action of the model, how
it happens when a test drives the service. An action goes in one of three
sections, by who does it:

```yaml
base: specs/withdrawal.yaml    # optional: takes `requires` and `formal` from this spec

calls:                         # the test asks the service
  OpenAndDebit:
    POST: api/withdrawal
    persona: customer
    body: { amount: 1 }
    expect: 201

internal:                      # the service does it by itself
  - ReadBalance                # nothing shows it
  - Settle:                    # this read shows it, repeated until it matches
      sql: SELECT status FROM withdrawal WHERE id = 1
      expect: [{ path: 0.status, equals: SETTLED }]

simulated:                     # the test does it, in place of something outside
  BankPays:
    sql_write: UPDATE bank_transfer SET paid = true WHERE id = 1
```

**`calls`.** At least one step has to ask the service for something. A call that
only reads is refused: nothing in it makes the action happen. If a `GET` does
change the service, such as a confirmation link, add `has_effect: true`; it is
still covered only when a value read shows the change. A call
also takes `effect_optional`, `refused` and `try_forbidden` (Section 5.1).

**A 4xx in `expect`.** `expect: [201, 422]` can mean two things: the API refused,
and the action did not happen, or the action itself ends that way, such as a
withdrawal that the model records as rejected. The map has to say which, in
`refused`, or it is refused when it is loaded:

```yaml
  OpenAndDebit:
    POST: api/withdrawal
    expect: [201, 422]
    refused: [409]        # a 409 is a refusal. A 422 is one of the ends of the action
```

A status in `refused` says that the action did not happen. One left out of it says
nothing, so what was read after it decides, and only that makes it covered.
`refused: []` says that no status is a refusal.

**`internal`.** A consumer, a job, the part of a request that comes after the one
the test sees. This list is the only place to say it: it becomes
`formal.hidden_actions` in every generated spec, and `formal.hidden_actions` in a
map is refused. `Next` and the names of groups are refused, as in a spec
(Section 5.1).

- `explore` and `synthesize` never send anything for an internal action. They go
  through it in the model to reach what comes next.
- Give a wait to an action that is not done yet when the previous request is
  answered. Without it the next call may come too early, and be refused by a
  service that is right.
- When an internal action may disable a call before it arrives, `explore` accepts
  a refusal too, but only if the state read after it shows that the call may have
  been disabled (`refused_when_disabled`, Section 5.1). If the call was refused
  and a later step fails, the walk is run again up to the call, and judged by
  that. A call that saves a variable ends the walk, and one of several steps is
  not made in that state.
- A wait is a step that reads, with an `expect` or a `save`. It is repeated every
  `interval_s` (default `1`) up to `timeout_s` (default `30`), and takes both next
  to the read. It fails if the action never shows.
- `formal.hidden` (default `16` in a map) bounds how many internal steps may come
  between two observations.

**`simulated`.** What a provider, a person or the clock would do. No step may
ask the service. It is reported apart and is never coverage (Section 5.3).

**Steps.** An action is one step, or a list under `steps`. A step is written as in
a reproduction spec (Section 4.6), or in a short form in which one key gives its
type and main field:

| Short | Long |
|---|---|
| `POST: api/orders` (and `GET`, `PUT`, `PATCH`, `DELETE`, `OPTIONS`) | `type: http`, `method: POST`, `service: api`, `path: /orders`. With a leading `/` it is only the path, next to `service` or `provider` |
| `expect: 201`, `expect: [201, 409]` on a request | `expect: { status: 201 }`, `expect: { status: { one_of: [201, 409] } }`. In a call, a list with a 2xx and a 4xx needs `refused` |
| `sql: SELECT ...` | `type: sql`, `query: SELECT ...` |
| `sql_write: UPDATE ...` | `type: sql_write`, `statement: UPDATE ...` |
| `wait: { sql: ..., expect: [...], timeout_s: 60 }` | `type: wait_until` around that read |

`name` is optional, and `role: setup` is the default of `sql_write` and
`redis_write`. `{{param.0}}`, `{{param.<name>}}`, `{{state.<path>}}`,
`{{prev_state.<path>}}`, `{{action}}` and `{{step_index}}` come from the model;
any other `{{var}}` is a variable that a step saved.

**Observation.** The map writes `observe` itself, with the action and its
parameters, on the step after which the action has happened: the last request
of a call, or the wait after it; the wait of an internal action; and the last write of a simulated one.
When nothing the map reads can show a call that ends in a wait, the request names
the action, with `effect_optional`, and the wait observes nothing.
It reads what `formal.observe_defaults` and `formal.initial` read, except the
constants of `formal.initial` and what needs a variable not saved yet. To read
something else, give that step an `observe` with `probes` and `state` only. A map
in which nothing reads the state is refused: any service would pass.

**`base`.** The path of a reproduction spec, relative to the map. The map starts
from its `requires` and `formal`, without `hidden` and `hidden_actions`. What the
map writes in these blocks goes on top: mappings merge key by key, lists,
probes and projections are replaced, and a key set to `null` is taken out.

**Other fields.** `id_prefix` (default: the file name), `source`, and
`concurrency: { enabled, same_action_groups }`, which lets `synthesize` send
consecutive calls of one action at the same time.

**Four false alarms that come from the map.** None is a bug of the service:

- *The id is born on the server.* A probe names the first thing created `t1`,
  while the path of the walk may begin with `t2`, so the row read is not the one
  the call made. Recognize each item by a value the test chose, such as the
  amount (`WHERE amount = {{param.1}}`), and not by its position or its id.
- *The fixture fixes a choice that the model leaves open.* If the fixture makes
  every account approve, a path in which one is refused never happens, and a map
  that expects its effect fails on a run that is right. Expect only the effect
  of a path the fixture can take, and leave the other to the model.
- *The service accepts a repeat that the model counts once.* A webhook or a
  redelivery that is answered `201` again, with nothing new done, is a mismatch
  (`request 2 answered 201, but its action did not take effect`) when `explore` sends
  it twice together. Give the call `effect_optional: true`.
- *The model leaves open a race that only time decides.* A request that the model lets
  wait in a queue until something else happens (a refund asked before the payment is
  approved) may end in either way, and the service takes one, by its retries and its
  clock. `explore` plans one end, waits for it, and fails when the service took the other.
  Take that start out of the walks with a `CONSTRAINT` in a configuration made for
  `explore` (`--cfg`), as in the fixture case above.

**Read `gaps` before trusting an `explore` with no bugs.** No bug only says that
the walks that ran conformed; `gaps` says which actions no walk showed the
service doing. A map has passed green without ever running its main action, and
only `gaps` showed it.
To make that a gate and not a thing to read, give the actions that have to happen
to `--require` (Section 6.2): if one is not seen done by the service, the result is
not green (exit `4`), with the reason `gaps` gives.

**What the map leaves out** is reported. `explore` lists every uncovered action
in `gaps` with the reason: not in the map, internal without a wait, simulated,
refused every time it was called (and how many), or never reached. `synthesize`
lists in `not_driven` the internal actions of a trace that no step shows, in `skipped` the uncovered actions no spec could cover, and
stops when the trace needs an action that is not in the map. A name that the model
does not have is refused (exit `3`).

**A name in a probe or in `state` has to come from somewhere.** `{{order_id}}` is what a step
saved. Until a walk gets to that step, what needs it is not read. A name that no step of the
map saves is refused (exit `3`), with its place, by `explore` and by `synthesize`: in a probe that
the map uses, in the `state` and the keys of `formal.observe_defaults`, `formal.initial` and an `observe`, and in
`from: var.<name>`. `{{run_id}}` and the other names of the run (`slot`, `random_uuid`, `workdir`, `worktree`, `sha`,
`sha7` with a `repo`, `containers.<name>.port`, `.url` and `.ports.<name>`, `services.<name>.port` and `.url`, `ports.<name>`,
`database.port`, `redis.port`, `aws.endpoint`, `aws.region`, `aws.table_prefix`) are known in a probe of type `exec`,
`dynamodb` or `sqs`, and nowhere else: there they are refused too, unless a step saves them. A probe and
`formal.observe_defaults` are the same for every step, so `{{param.0}}`, `{{state.x}}` and `{{action}}` are refused in
them, and so is a probe that `formal.probes` does not have.

**Errors in a map** are all reported at once, each with its action, before a
service starts (exit `3`): every step is read when the map is loaded, and
`explore` checks it against `anabasis.yaml`. An error that may be about a value
the model gives waits until the model gives it.

---

## 6. CLI Surface & Exit Codes

### 6.1 Global Flags

| Flag | Env Var | Default | Description |
|---|---|---|---|
| `--config <PATH>` | `ANABASIS_CONFIG` | `./anabasis.yaml` | Path to project configuration file. |
| `--workdir <PATH>` | `ANABASIS_WORKDIR` | from config (`.anabasis`) | Working directory for worktrees, slot locks, and evidence. |
| `--repo <PATH>` | `ANABASIS_REPO` | from config | Git repository/clone path (Level 2). |
| `--slots <N>` | `ANABASIS_SLOTS` | from config (`1`) | Maximum concurrent slots (`1..=slots.max`). |

### 6.2 Subcommands

```text
anabasis check <MODEL.tla> [--cfg <CFG>] [--deadlock] [--workers <N>] [--timeout-s <S>] [--max-states <N>] [--max-memory-mb <MB>] [--out <DIR>]
anabasis check <FLOW.ts|DIR> [--name <NAME|PATTERN>]... [--shard <K/N>] [--jobs <N>] [--workers <N>] [--timeout-s <S>] [--max-states <N>] [--max-memory-mb <MB>] [--no-reuse] [--out <DIR>]
anabasis check --manifest <CHECKS_YAML> [--name <NAME|PATTERN>]... [--tag <TAG>]... [--exclude-tag <TAG>]... [--dir <DIR>]... [--shard <K/N>] [--jobs <N>] [--workers <N>] [--timeout-s <S>] [--max-states <N>] [--max-memory-mb <MB>] [--budget-min <M>] [--deadlock] [--no-reuse] [--out <DIR>]
anabasis explore --spec <TLA> --map <ACTION_MAP> [--cfg <CFG>] [--sha <REF>] [--iterations <N>] [--max-depth <N>] [--seed <N>] [--concurrency <0..1>] [--max-bugs <N>] [--shrink-budget <N>] [--interleave <N>] [--swarm] [--require <ACTION>]... [--budget-min <M>] [--allow-unanswered <N|P%>] [--dry-run] [--out <DIR>]
anabasis synthesize --map <ACTION_MAP> [--spec <TLA>] [--cfg <CFG>] [--mode <counterexample|action|suite-uncovered>] [--target-action <ACTION>] [--suite <SUITE_JSON>] [--out <PATH>] [--max-states <N>] [--max-depth <N>] [--concurrent]
anabasis run <SPEC> [--sha <REF>] [--out <DIR>] [--no-formal]
anabasis run <DIR> [--sha <REF>] [--parallel <N>] [--budget-min <M>] [--out <DIR>] [--no-formal] [--tag <TAG>]... [--list]
anabasis run <TESTS.ts> [--name <NAME|PATTERN>]... [--sha <REF>] [--parallel <N>] [--budget-min <M>] [--out <DIR>] [--tag <TAG>]... [--list]
anabasis run <FLOW.ts> [--sha <REF>] [--out <DIR>] [--name <NAME|PATTERN>]... [--tries <N>] [--until-s <S>]
anabasis compare <RUN_A> <RUN_B> [--ignore <FIELD>]... [--out <DIR>]
anabasis pair <SPEC> --before <REF> --after <REF> [--source <TEXT>]
anabasis pair <TESTS.ts> [--name <NAME|PATTERN>] --before <REF> --after <REF> [--source <TEXT>]
anabasis mutant <SPEC> --mutant <PATCH> [--sha <REF>] [--out <DIR>]
anabasis mutant <SPEC|DIR> --mutant <PATCH|DIR> [--sha <REF>] [--out <DIR>] [--min-formal-score <PCT>] [--min-score <PCT>] [--budget-min <M>]
anabasis mutant <TESTS.ts> [--name <NAME|PATTERN>]... --mutant <PATCH|DIR> [--sha <REF>] [--out <DIR>] [--min-score <PCT>] [--budget-min <M>]
anabasis validate [SPEC|DIR] [--no-formal] [--requests]
anabasis validate --covers <FILE.ts|DIR>
anabasis replay <EVIDENCE_DIR>
anabasis init [--dir <PATH>] [--agents <auto|agents|claude|both|none>] [--mcp] [--level <1|2>] [--force]
anabasis doctor
anabasis down [--slot <N>]
anabasis mcp
anabasis pr-proof [--verify <PATH>] [--suite <JSON>] [--baseline-suite <JSON>] [--pair <JSON>]... [--mutant <JSON>]... [--mutant-suite <JSON>]... [--explore <JSON>] [--sha <REF>] [--title <TEXT>] [--no-formal-regression] [--out <DIR>]
```

`setup`, `suite` and `mutant-suite` were removed in v3. They exit with `3` and
the command to run instead, with the arguments they were given.

- `init`: Auto-detects the repository stack (Node/Bun/pnpm, Rust, Python, Go,
  Docker Compose, Prisma, `formal/*.tla`), writes a tailored `anabasis.yaml`
  (Level 1, or a Level 2 skeleton with `--level 2`) and `specs/health.yaml`, adds
  `.anabasis/` to `.gitignore`, installs the coding-agent `SKILL.md` into
  `.agents/skills/anabasis/` and/or `.claude/skills/anabasis/`
  (`--agents auto|agents|claude|both|none`), and with `--mcp` merges the
  `anabasis mcp` entry into `.mcp.json`. Refuses to overwrite existing files
  without `--force` (exit `3`). An existing `anabasis.yaml` is kept when only the
  skill or the MCP entry is missing. Prints a JSON summary to stdout.
- `validate`: Validates `anabasis.yaml`, plus optional target (a single
  `*.yaml` spec file, or a directory validated with the full rules of
  `run <DIR>`), and (unless `--no-formal` is set) compiles/validates every referenced
  `.tla`/`.cfg` model via `everystate` without starting any service. Prints a
  JSON summary to stdout; exits `0` when valid or `3` when invalid. With
  `--requests` each entry of `specs` also has `requests`: what the steps ask, in
  their order and with what repeats, as `{ service, method, path }`, or `provider`
  in the place of `service`. It has the requests of `http`, `http_concurrent` and
  what `wait_until` wraps, also in a file of tests, and is `[]` for a spec without
  any. `path` is as the spec has it, with `{{name}}` for what is only known when it
  runs. The name in the braces is not stable, least of all in a `.ts`. In a query,
  the value of a secret-named parameter is `<redacted>`. This is the plan, and does
  not prove that a request was made, nor that anything looked at its answer. The
  login of a persona, the probes of `observe`, `exec` commands, `chaos` callbacks
  and what the service calls by itself are not in it. Only the CLI has it, and not
  the tool of the MCP server.
  `validate --covers <FILE.ts|DIR>` says what the flow files and files of tests cover with `covers(...)`
  ([6.4.1](#641-flow-files-ts-experimental)), and takes no other argument. It reads the file, or every `.ts` of the
  folder and of the folders in it, and starts nothing. It needs no `anabasis.yaml`. Prints JSON to stdout:
  `{ target, files: [{ file, kind, covers, imports }], covers }`. `kind` is `flow` or `test`; `covers` of
  a file has its paths without repeats, in order, and `[]` when it has none; `imports` are the other files that
  it reads; `covers` of the report has those of all files. A `.ts` that only another file imports is a module, and
  has no entry. A file with no `flow`, `never`, `scenario`, `regression` nor `test` at the top given by name,
  and a path that `covers` cannot take, are exit `3`.
- `run <SPEC>`: Executes one clean run of a spec file. Prints JSON result (including
  `replay` path and `formal` summary) to stdout. `--parallel`, `--budget-min`,
  `--tag` and `--list` need a folder and are refused (exit `3`).
- `run <FLOW.ts>` (experimental): makes each scenario of a flow file against the service, and
  writes `flow-run.json` ([6.4.2](#642-run-of-a-flow-file-experimental)). Prints it to stdout, and
  what a person needs to stderr.
- `compare`: Holds the evidence of two targets to each other ([6.2.1](#621-two-targets-compare)).
- `pair`: Runs `<SPEC>` 2× on `--before` and 2× on `--after` from clean state.
  Verdicts: `Valid` (2× Fail before + 2× Pass after), `DoesNotFailBefore`,
  `DoesNotPassAfter`, `Flaky`, `Inconclusive`. Prints `pair.json` to stdout and
  `card.md` to stderr.
- `mutant` with one spec and one patch: Validates `<PATCH>` strictly before touching any slot/worktree, runs
  2× on clean commit (`--sha`, default `HEAD`), and if both pass, runs 2× with
  the patch applied in an isolated mutant worktree on the same slot. Verdicts:
  `Kills` (2× Pass clean + 2× Fail mutant), `Survives`, `DoesNotPassClean`,
  `Flaky`, `Inconclusive`. Prints `mutant.json` to stdout and `card.md` to stderr.
- `mutant` with a folder of specs, of patches, or both: Pre-validates every `*.diff`
  patch of the folder (non-recursive, sorted) against `MutantPolicy` and thresholds (`0.0..=100.0`) before touching
  any slot (exit `3` on any refusal). Runs the clean baseline 2×, then evaluates
  each mutant 2× with full U1–U5 safety guarantees (`lock_mutant` before slot
  reservation, in-memory patch stdin, `allow_template_create = false`, clean
  worktree verification). Computes `combined_score_pct`, `concrete_score_pct`,
  and `formal_score_pct`, enforces `--min-score` / `--min-formal-score` (without
  either, one survivor is exit `1`), and writes `mutant_suite.json` +
  `mutant_suite.md`.
- `run <DIR>`: Validates **all** `*.yaml` files in `<DIR>` (non-recursive; duplicate
  `id`, `.yml` files, broken symlinks, or parse errors refuse the entire folder
  with exit `3` before running anything). Passes on first run are not retried;
  failures/inconclusives retry once:
  - `Fail + Fail` → `Fail`
  - `Fail + Pass` → `Flaky`
  - `Inconclusive + Inconclusive`, `Fail + Inconclusive` or `Inconclusive + Fail` →
    `Inconclusive`
  - `Inconclusive + Pass` → `Pass` (with warning in summary), **unless** the
    inconclusive attempt has cause `product` (a request took the service down, a
    `setup` step got a 5xx): that is `Flaky`, like `Fail + Pass`, because a product
    bug that shows once must not turn green on the second try. Cause `environment`,
    `spec`, or `limit` keeps the `Pass` with warning
  - Unstarted after `--budget-min` → `NotRun`
  Writes `suite.json`, `suite.md`, and copies replays of non-passing specs into
  `<out>/replays/<id>.{html,md}`. Every non-passing item carries a `cause` and
  every item its time per phase (see [6.5](#65-cause-timing-and-environment-reuse)).
  With `lifecycle.reuse_environment` a worker goes on with the specs that need the
  environment it has, and takes one another worker is on only when nothing else is
  left. With more than one worker, with or without reuse, the specs that may wait
  longest (`sleep` seconds and `wait_until` timeouts) start first. The report keeps
  file order.
- `replay`: Regenerates `replay.html` and `replay.md` from `replay.json`,
  `steps.jsonl`, and optional `formal.json` in `<EVIDENCE_DIR>` without running
  services (no `anabasis.yaml` required). Rejects path traversal / symlinks
  outside `<EVIDENCE_DIR>`.
- `down`: Stops running services and fake providers and tears down idle slot
  infrastructure (or a single `--slot N`) plus managed Docker containers (`anabasis.managed=true`).
  In Level 1, a process that started after its `pid_file` was written is another one with the same
  number: it is left alone, the output says so, and the file is removed. One that did not end, and
  one that has anabasis under it, keep their file, and the output says so. On Windows only `stop`
  ends a service: no process is ended by its `pid_file`, and without `stop` the output says so.
- `doctor`: Read-only environment health check (config, git repo, Docker daemon/images/compose, loopback ports, services) emitting structured JSON (`0` healthy, `1` unhealthy, `3` invalid config).
- `synthesize`: Synthesizes validated reproduction YAML specs from TLA+ counterexamples, target-action witnesses, or `suite.json` uncovered actions using an action map (Section 5.4). In `suite-uncovered` mode, actions that no spec made from the map could cover, and witnesses with an action that is not in it, are recorded in `skipped` while the others continue synthesizing. A search that stopped at `--max-states` or `--max-depth` has `budget_exceeded: true` and exit code `2`, also when other specs were written: it does not say that there is nothing to find. The limits are looked at every 1,024 states or so, so a search may go a little past them, and a model smaller than that is searched to the end.
- `explore`: Coverage-guided concurrency fuzzer driven directly by `everystate`
  over `--spec`/`--cfg` and `--map` (Section 5.4). Uses deterministic
  SplitMix64 PRNG (`--seed`, default `42`), injects commuting and competing
  `http_concurrent` bursts (`--concurrency`, default `0.35`), asks for actions the
  model forbids (Section 5.1), and on any real
  failure (`FormalStatus::Invariant`, `FormalStatus::Mismatch`, or concrete proof
  failure) automatically shrinks the trace via model-grounded delta debugging
  (`--shrink-budget`, default `20`). `--interleave N` puts
  `interleave: { schedules: N }` on every burst (Section 4.7), and each repro has
  the `order` that failed; `interleave` in `explore.json` counts the runs and adds
  `switches_tried` and `switches_total` over all of them (`total_at_least` when the
  total is only what is known), and `explore.md` says once, not per run, when not
  every single switch was tried. When no burst was controlled the exit code is `2`,
  and a walk with a burst that was not has no answer.
  A walk has no answer when its run is `Inconclusive`: the checker passed its limit, the
  environment failed, the map or the model does not let it be judged, or the service went
  down. With no bug, any of them makes the exit code `2`, however many passed.
  `inconclusive_runs` counts them, and `unanswered` has, for each `cause` (Section 6.5), how
  many `walks`, the `reason` and the `evidence` of the first, and what to do `next`;
  `explore.md` has the same table. `--allow-unanswered <N|P%>` (default `0`) accepts up to
  `N` of them, or `P%` of `iterations`, and the reports still say how many there were. It
  never accepts one with cause `product`, nor makes a pass of a run in which nothing passed.
  A walk that passed and took no value from the service, by the rule of Section 5.1 (a constant and what
  `formal.initial` reads do not count, nor does a value that came as nothing and `omit_if_null` left out), would pass with any service. `read_nothing` counts them and a
  warning says how many. When they are all that passed, the exit code is `2`. When no
  action was seen done by the service, as when the test did them all (`simulated`), a warning
  says so, and the exit code does not change.
  A walk that the environment cut short (cause `environment`) is made once more, on a new
  environment, and the second run is the one that counts; `repeated_walks` says how many
  were repeated, how many were `answered` then, and why the first was. After a repeat that
  the environment also cut short, no walk is repeated until one has an answer. A walk that
  begins where the model has nothing to ask of the service is in `empty_walks`, and is not
  one without an answer. `warnings` has what the runs warned of, once each. `status` is `pass`, `fail`, `inconclusive` or `not_observed`, as
  the exit code.
  `--swarm` makes each walk turn on only a random half of the actions the test does
  (`calls` and `simulated`; an internal action is always on, and so is a `--require`d one that
  has not been seen yet); the same `--seed` gives the same walks, and a repro stands alone as
  without it. It is off by default: on the 20 action maps it was measured on, it reached more
  of the model on some and less on others. `--require <ACTION>` (repeatable) says that the
  service has to be seen doing that action: when no bug was found but one is missing from
  `covered_actions` (so it was never seen done by the service, and being inferred or simulated
  does not count), the exit code is `4`, `explore.json` has `required_actions` and
  `missing_required` with the reason of each one's `gaps` entry, and `explore.md` says
  `NOT GREEN`. A name that the model does not have, or that no run of the map could see done
  (not in the map, `simulated`, or `internal` without a wait), is exit `3`, before a service
  starts. `--budget-min <M>` starts no walk after `M` minutes (`stopped_by_budget` in
  `explore.json`). `--dry-run` makes the walks of `--iterations` and prints what they reach
  (`actions`, `transitions`, `states`) without starting any service. Writes `explore.json`,
  `explore.md`, `repro-<n>.yaml`, and dual-track `repro-<n>-replay.{html,md}`.
- `check`: Model-checks TLA+ on the embedded `everystate`, without an
  `anabasis.yaml` or any service. `check <MODEL.tla> [--cfg <FILE>]` checks one
  model that must hold (cfg defaults to `<MODEL>.cfg`) and prints the
  counterexample step by step; `check <FLOW.ts>` (experimental) checks a flow file
  (§6.4.1); `check --manifest <checks.yaml>` runs the list in
  §6.4 and holds every result against its expectation. Selection: `--name`
  (exact or `*` patterns), `--tag`, `--exclude-tag`, `--dir` (all repeatable)
  and `--shard K/N` (deterministic; entries expecting `pass` and entries
  expecting a violation are dealt round-robin separately, in manifest order).
  A flow file takes `--name` and `--shard` too: `check pay.ts --name '*balance*'` runs only
  those of its checks, by the names in the report. When something was left out,
  the report says how many of how many checks ran (`out_of` in `check.json`).
  Limits: `--timeout-s` / `--max-states` cap every check (an entry may ask for
  less), `--max-memory-mb` caps what the process may take during a check (looked at
  as the search runs; checks running at the same time share it), `--budget-min` stops starting checks after a deadline, `--deadlock`
  reports deadlocks (off by default). `--jobs N` runs N checks at once (default
  1) and `--workers N` sets the workers in all (default: the cores of the
  machine), which the running checks share: with 4 cores, `--jobs 2` gives each
  check 2, and a check that starts alone gets 4. Every check has at least one, so
  only more jobs than workers go past N. A selector that matches nothing is exit `3`, never a green
  run. Prints `check.json` to stdout, one progress line per check and the
  Markdown summary to stderr, and with `--out` writes `check.json` +
  `check.md` (redacted like the other reports).
- `pr-proof` (frozen): Compiles evidence artifacts (`--suite`, optional `--baseline-suite`,
  `--pair`, `--mutant`, `--mutant-suite`, `--explore`) into
  `pr-proof.json` (with SHA-256 `manifest` and canonical `bundle_sha256`) and
  GitHub-safe `pr-proof.md` (≤ 60,000 chars), running an automatic secret-leak
  redaction audit (JWTs, PEM private keys, Authorization Bearer tokens) and
  computing per-model TLA+ coverage deltas (`--no-formal-regression` fails on
  regression). With `--verify <PATH>`, re-hashes every manifest file, validates
  `bundle_sha256`, and re-runs the secret audit (exits `0` if valid, `1` if a
  file changed or the audit fails, `3` if unreadable/invalid input). The hashes
  are not a signature. They show that nothing changed since the bundle was built,
  not who built it, nor that the reports came from a real run: whoever edits a
  `suite.json` and builds it again gets `verified`.
- `mcp`: Runs the native Model Context Protocol (MCP) JSON-RPC 2.0 stdio server
  (auto-detecting newline-delimited JSON and LSP `Content-Length` framing, zero
  extra crates, zero shell execution). Exposes six in-process redacted tools, with
  the arguments of the commands (but `explore --dry-run`): `anabasis_check`, `anabasis_explore`,
  `anabasis_validate`, `anabasis_run` (a file or a folder in `spec`),
  `anabasis_pair` and `anabasis_down`. A tool that v3 removed answers with the
  JSON-RPC error `-32602` and the tool or the command to use instead.

#### 6.2.1 Two Targets (`compare`)

For a system that takes the place of another one: the same specs against both, each with a database of
its own. Each target has its `anabasis.yaml`, with its services and its `database`, and both make
their template from the same schema and rows.

```sh
anabasis --config legacy.yaml run specs --out report/legacy
anabasis --config rewrite.yaml run specs --out report/rewrite
anabasis compare report/legacy report/rewrite --ignore created_at --out report/compare
```

Each `run` holds its target to the `expect` of the specs. `compare` holds the targets to each other,
also in what no `expect` looks at. It starts nothing: it reads the evidence of the two runs (the
`--out` of a file or of a folder), so the targets need not be up at the same time.

| Step | What is compared |
|---|---|
| `http` | The status, the whole body, and the headers that the spec has in `expect` |
| `http_concurrent` | The same for each answer, in any order of arrival |
| `sql` | Every row, in order: write an `ORDER BY`. A step without `expect` is enough to compare a table |
| `sql_write` | The number of rows |
| `wait_until` | What its step received last |
| the others | Nothing: logs, queues and commands say more of the target than of what it did |

`10` and `10.0` are the same, `10` and `"10"` are not, and a field that is not there is not a `null`.
To compare the state after each request, put a `sql` step after it.

- `--ignore <FIELD>` leaves out a field that has to be different, such as a time: its name, or the
  end of its path (`meta.id`). The report says how many values each one left out, and when it was none.
- Secrets are not in the evidence, so they are not compared. The report lists them.
- An answer that is not JSON is compared by its size and its first 200 characters. When that is not all
  of it, and nothing was different, the spec is `inconclusive`.
- A run ends at the first step that does not pass. What comes after it was not compared, so without a
  difference the spec is `inconclusive`, also when both ended at the same step.

Prints `compare.json` to stdout and the Markdown to stderr, and with `--out` writes `compare.json` and
`compare.md`. Exit `0`: all the same. `1`: something is different. `2`: nothing different was seen, and
not all of it could be compared, or a spec is in only one of the runs. `3`: not the evidence of a run,
no spec in common, or two versions of a spec.

### 6.3 Exit Codes

Every command uses one consistent exit code contract (including `clap` parse
errors, which are mapped to `3` so they are never confused with `2`):

| Exit Code | Meaning | `run` | `pair` / `mutant` | `explore` | `pr-proof` | `doctor` | `init` / `validate` / `synthesize` / `replay` / `down` / `mcp` |
|---|---|---|---|---|---|---|---|
| `0` | As expected | `Pass` / All `Pass` | `Valid` / `Kills` / Score gates met | No bugs found, ≥1 pass, and no more walks without an answer than `--allow-unanswered` accepts (none by default) | `verified` / nothing changed | `healthy: true` | Valid / Completed |
| `1` | Behavior Failure | `Fail` / `Flaky` | Failed verdict / gate missed / `Flaky` | ≥1 real bug discovered | `failed` / `failed_audit` / a file changed | `healthy: false` | — |
| `2` | Inconclusive / Env Error | `Inconclusive` / `NotRun` | `Inconclusive` / budget expired | Nothing passed, a walk without an answer, or a forbidden call only ever passed over | `inconclusive` | — | `synthesize`: a search stopped at `--max-states` or `--max-depth` |
| `3` | Invalid Input / Config / Refused | CLI, config, or invalid spec | CLI, config, spec, refused patch, or bad threshold | CLI, config, bad TLA+/map/options | CLI, missing/corrupt input, invalid flag combo | Invalid config | CLI, existing files without `--force`, invalid config/spec/TLA+/evidence |
| `4` | `explore --require`: no bug, but a required action was never seen done | — | — | A required action is missing | — | — | — |

`4` is used only by `explore --require`; the other commands never return it. A bug (`1`) outranks it, and so does `2`: the missing action may be in a walk without an answer.

`--help` and `--version` exit with `0`.

`check` follows the same four codes: `0` every check is what its manifest
expects; `1` a result differs (an expected `pass` that is violated, an expected
violation that passes or is violated by another invariant, or a checker error);
`2` a time, state or memory limit (or `--budget-min`) stopped a check, which never
counts as a pass; `3` invalid input (manifest, missing or unparsable spec or
configuration, a selector that matches nothing). When several apply the run
exits with the most serious: `3`, then `1`, then `2`.

### 6.4 `anabasis check` Manifest (`checks.yaml`)

```yaml
version: 1                  # required, must be 1
defaults:                   # optional; entries inherit what they do not set
  timeout_s: 600            # wall-clock seconds per check
  max_states: 50000000      # distinct states per check
  deadlock: false           # report deadlocks as violations (default false)
  workers: 4                # the most workers one check may use (default: its share)
checks:
  - name: wallet-ledger         # unique, [A-Za-z0-9._-]{1,128}
    spec: WalletLedger.tla      # relative to the manifest
    cfg: WalletLedger.cfg       # default: <spec>.cfg next to the spec
    tags: [smoke]               # optional
    expect: pass                # or: { violates: AvailableNeverNegative }
    # timeout_s, max_states, deadlock, workers: optional per-entry overrides
  - name: wallet                # a flow file (experimental): no `expect`, `cfg` nor `deadlock`
    spec: anabasis/flows/wallet.ts
```

`expect: pass` means no invariant, property or assertion is violated.
`expect: { violates: <Name> }` means the model must be violated by exactly that
invariant (or temporal property; a deadlock is named `Deadlock`): a model that
passes, or is violated by another name, has lost the ability to catch its bug
and is a mismatch (exit `1`). A single model run with `anabasis check <MODEL>`
behaves as `expect: pass`.

The number of workers changes how long a check takes, never what it finds. The
checker expands states in the same breadth-first order with any number of them,
so the violated name, the counterexample and the state counts are the same. When
a model breaks several invariants, the name is that of the first state, in that
order, that breaks one and, in that state, of the first broken invariant of the
configuration. `violates` names that one: to hold a model to another invariant,
give it a configuration of its own that lists only that invariant.

`check.json` has one item per check: `name`, `spec`, `cfg`, `tags`, `expect`,
`status` (`ok`, `unexpected`, `budget`, `invalid`, `not_run`), `actual`
(`verdict`: `pass` / `violates` / `error` / `budget` / `invalid`, plus `kind`,
`invariant` or `budget`), `message`, `distinct_states`, `generated_states`,
`depth`, `duration_ms`, `workers` (how many the check had), `trace_len` and, for an unexpected result (and always for
a single model), the counterexample `trace` (`action` and the value of every
variable at each state). The top level carries `mode`, `manifest`, `shard`,
`jobs`, `workers`, `total`, `ok`, `unexpected`, `budget`, `invalid`, `not_run`, and `out_of`
(how many checks there are) when the selection left some out.

A check that reaches more than `--max-states` distinct states has no verdict,
whatever it would have found past them, and one with exactly that many does. The
limit is looked at as the search runs, so a stopped check may report somewhat
more states than it. A check stopped by the time limit has no verdict either,
even when the checker had printed one.

#### 6.4.1 Flow Files (`.ts`, experimental)

> Experimental: the format may change in any version. `check` tries the design, and
> `run` makes its scenarios against the service ([6.4.2](#642-run-of-a-flow-file-experimental)).
> `explore` does not read these files.

One TypeScript file says what the backend does and what must never happen. It is
read, never run, by the binary itself: there is no Node, and the service may be in
any language. Files go in `anabasis/flows/<flow>.ts`.
[`examples/python-wallet/anabasis/flows/wallet.ts`](../examples/python-wallet/anabasis/flows/wallet.ts)
is a whole one. `import ... from 'anabasis'` finds its types in the npm package,
for the editor only.

```ts
import { flow, many, mutant, never, one, POST, refused, swap } from 'anabasis'

const wallet = one('Wallet', { available: 7 })
const txs = many('Tx', 2, { status: ['NONE', 'PAID'] })
const enough = () => wallet.available >= 4

flow('pay', txs, async (tx) => {
  await POST('/pay', { tx })
  if (tx.status !== 'NONE' || !enough()) return refused()
  wallet.available -= 4
  tx.status = 'PAID'
})

never('negative balance', () => wallet.available < 0)
mutant('pays without looking at the balance', 'negative balance', swap(enough, () => true))
```

| Word | Meaning |
|---|---|
| `one(name, fields)` | One thing. A field starts with a whole number, `true`/`false`, a text, or a list of words: a status, which starts as the first |
| `many(name, n or ids, fields)` | Several of the same thing. Read with `some`, `every`, `filter(...).length` and `length` |
| `flow(name, [rows], [{ times, atOnce }], async (row) => ...)` | What the system does from what starts it, in its first line, to its end. It starts with `await POST/PUT/PATCH/DELETE(...)`, `webhook(name)`, `clock(what)` or `someone(what)`. `times`: how often it may happen in all (default: any number). `atOnce`: how many runs may be in the middle at once (default 2, the double click), only for a flow that waits |
| `as(persona, { headers })` | Who asks, in front of the request: `const admin = as('admin')`, and then `admin.POST('/pay', { tx })` or `admin.GET('/state')`. `as({ headers })` has no persona. It is the same as `{ as: 'admin', headers }` after the body, `POST('/pay', { tx }, { as: 'admin' })`, and a request takes one of the two |
| `await commit()` | The write is saved, and others may get in before the next line. `await clock(...)`, `webhook(...)` and `someone(...)` in the middle do the same |
| `await until(() => ...)` | Waits until it is true |
| `await provider('paid', 'refused')` | Asks a provider, who gives any of these answers |
| `const bank = provider(name, () => ...)`, `await bank()` | A provider that also does something on its side, such as moving money. What it does and what it answers are one step |
| `oneOf('a', 'b')` | Any of these words |
| `maybe(what)` | It may happen or not. Alone, or with `&&`, `\|\|` and `!`, in an `if` or as a whole value |
| `crashes(times, { duringProvider })` | The process may die while a flow waits, this many times in all. What was written stays, and the run is gone. While a provider is asked only with `duringProvider: true`, before or after it did its part |
| `limits({ states, memoryMb })` | How far `check` searches this file (below) |
| `quiet()`, `running(f)` | No run is in the middle and no message waits; some run waits inside `f` |
| `topic(name, [rows])`, `asked.send([row])` | A topic of a queue, whose messages may be about a row. `send` goes with what is written beside it |
| `consumer(topic, { retries, atOnce, onDeadLetter }, async (row) => ...)` | Reads a topic, one for each. A message is tried once and `retries` times more. An `await until(...)` in the first line is when it is taken |
| `throw new Error(why)` | In a consumer the message goes to its next try and, after the last one, to the DLQ, once `onDeadLetter` ran. What was written stays |
| `throw defer(why)` | The message comes back later, from the start, and no try is spent |
| `lastTry()` | A `throw` now goes to the DLQ |
| `finding(what, ...sentences)` | A mutant for a bug that is known and still open: `false` in the design, and its own check has to break the sentences |
| `combined(what, [one, other], ...sentences)` | Mutants kept in constants that break the sentences only together |
| `return refused()` | The API says no and nothing changes. Refused itself when something already changed in that path |
| `never(sentence, () => ...)` | What must not be true in any order of events |
| `mutant(what, ...sentences, ...swaps)` | A defect. With it on, each sentence must be broken. `swap(name, other)` puts `other` in the place of a function or constant of the file, so the flow stays clean. A piece of a flow, with its waits, is swapped when it is in a function: `swap(debit, async () => { ... })`. A whole flow, a status or a field is not |
| `const bug = mutant(what, ...sentences)` | The same as a value: `false` in the design, `true` in the check of the defect |
| `scenario(name, async () => { ... })`, `regression` | A path that the design has to be able to follow to its end (below) |
| `service`, `setup`, `answers`, `readFrom`, `GET`, `table`, `fake`, `trigger`, `sql`, `command` | For the service ([6.4.2](#642-run-of-a-flow-file-experimental)). `check` verifies the names, rows, fields and files they use, and nothing else |

**Steps.** What is between two waits is one step: nothing else gets in. At each
`await` any other flow, or another run of the same one, may. Every other run is
the same as this one, so two double clicks in the other order are one case. After a
wait a flow reads the fields again, and its locals are what they were. `refused()`
goes before the first wait. `w.n += await f()` is refused, because it would write over
a change made meanwhile. A function that calls another which waits is `async`.

**Scenarios.** A scenario is one path, step by step, and a check of its own.

| Step | Meaning |
|---|---|
| `await pay('t1')` | Begins a flow of the file. It ends when the run does, or when the run waits for a provider that this scenario speaks for. A call that is refused ends at once |
| `await together(pay('t1'), pay('t1'))` | Begins several, in any order, and ends when all have |
| `await bank.called()`, `await bank.answers('paid')` | A named provider was asked; it answers this. A provider with one of these in the scenario says nothing else |
| `await until(() => ...)`, `await until(() => ..., { within: '90s' })` | Waits for it to happen. `within` is how long a test waits, and changes nothing in the design. It passes when some order of events gets there, and what comes after sees only the orders that did |
| `expect(x).toBe(y)`, `expect(x).toBeOneOf([y, z])` | At this line it is so, in **every** order of events that gets here. Two results that are both right are written with `toBeOneOf` |

It fails (exit `1`) when an `expect` finds something else in some order, told step by
step with the value that it found, or when no order gets past a step, with the line of
the first one.

Only the flows that it calls begin, and the consumers. Time passes only during an `until`: that is when
the flows of `clock` may begin. **Any of them, during any `until`**, also one that waits for something else. So an
`expect` that looks obvious may fail: after `await until(() => order.status === 'PAID')`, a job that
releases the money after some days may have run already, and `expect(wallet.held).toBe(4)` is not so in every order. Write
`toBeOneOf`, or put the `expect` before the `until`. What only a fault causes does not happen: a `maybe` is
false and nobody dies, since a test cannot make them happen. The rules of the design see
all of that. A `scenario` that does not end with `until` or `expect` says little, and
gets a warning. A `regression` may end anywhere, since the rules are what it is for.

Against the service these words mean the same: `until` asks again until a deadline,
and `expect` looks once, at that moment. A call ends with its response, or once the
stand-in of a provider holds it, and `answers` ends when the run that asked has got to
its next wait or to its end.

**Providers.** `answers(charge, 'bank')` names what stands for the provider in a test:
`providers/bank.ts`, beside `flows`, or a program of your own with a mode for each
answer. The file has only `standsFor('BANK_URL')`, `on('POST /charges/{id}', { paid:
reply(201, { ... }), refused: reply(422) })` and constants. It is data, and `check` does
not serve it: it says whether it can be read and gives every answer of the provider.

**Queues.** Messages of one topic and one try are taken one at a time, in any order,
except while one of them waits for a provider. Two messages about the same thing are
the same message twice. When the process dies, the message comes back at the same try.
In a flow that no message starts, a `throw` ends the run; after a change in the same
step it is refused, because whether an error undoes the change depends on the service.

A flow uses `if`, `for (const row of rows)`, `const`, `let`, `=`, `+=`, `-=`, `++`, `--`, `return`, functions of
the file, `=== !== < <= > >= + - * && || !`, `? :` and `['A', 'B'].includes(x)`.
Anything else is an error with its line and what to write instead (exit `3`), and
so are a name, field or word that does not exist, a value of another type, a
missing `await`, code that never runs, and a flow with more than 20,000 paths. The
whole file is checked, also functions that nothing calls. A story tells which run took
each step, what the provider answered and where the process died. `as` and `!` that quiet
the editor are accepted and change nothing: types are checked without them.

**Checks.** The design must hold (named after the file, or after the entry of the
manifest), each scenario must be possible (`<name>.<scenario>`), and each mutant must break each of its sentences, in a check of its own
(`<name>.<mutant>`, then `<name>.<mutant>-2`...). An entry of a manifest gives its
tags, folder and limits to all of them. `cfg`, `expect` and `deadlock` are refused
for a flow file, and `defaults.deadlock` does not reach it: a flow that ends is not
a deadlock. A file that cannot be read is one `invalid` check, and the others run.

**A mutant that proves nothing.** How the fields start, what a rule reads, and the
constants that a mutant swaps beside a function of a flow are its data, not its defect. When a mutant has data,
the design is also checked with them and without the defect: if it breaks the same
sentence, the check fails and says so, because the mutant catches what is already
there. A mutant that changes only data or rules, or swaps something that nothing uses,
is refused (exit `3`).

**Warnings** change no verdict. They name what nothing uses, a scenario without an
end, and each `return
refused()` that never happens in any order of events: without that guard the design
would be the same, so the data are too loose to need it. The second
searches the design again, within the time of the check and 2,000,000 states in all;
what it could not answer gives no warning.

**Limits.** Without others, 10,000,000 states, 300 seconds for each check, and 4096 MB for the process, which checks running at the same time share. A file that
needs more says so: `limits({ states: 40_000_000, memoryMb: 16_000 })`, for each of its checks, also
in `run`. Raise both: 10,000,000 states of a small flow already take over 3 GB. `max_states` of a
manifest, in the entry or in `defaults`, goes before `states`, and `--max-states` and `--max-memory-mb` only lower
what the file or the manifest says.
A search that did not end is exit `2`, and its message names the field that grows
and its lines, when a second small search finds a number that takes 20 steps or
more to get where it is.

**Report.** An item of `check.json` has `flow`: `file`, `mutant` (`text`, `line`), `finding`,
`breaks`, `scenario` (`text`, `line`), `stops_at` for one that does not end, `story` for an unexpected violation (`never`, or `expect` with its `text` and what it
`found`; `line`; and `steps`, each with `flow`, `consumer`, `row`, `run`, `line`, `text`, `answer`, `died`,
`nothing`, `messages` and `changes`: `what`, `from`, `to`, `lines`),
`growth` (`what`, `to`, `steps`, `lines`) and, for the design, `untested`: the
sentences that no mutant breaks, and `warnings` (`text`, `line`). The Markdown tells the same with the lines of the
file. When a sentence, a step or a `story` is in a file that the flow imports, it has `file` (a `story` always has it,
the others only when it is not the flow file), and `changes` and `growth` have `elsewhere`: the lines of other
files, as `file:line`. `line` is always that of its own file.

**Answers of earlier runs.** `check` keeps what a search of a flow file found, and does not make the
same search again, in any project of the same user. Editing a comment or a scenario leaves the design
as it was; editing a flow, a `never`, a mutant or the data makes another model, and a new search.

- *Same* is the whole text that the checker gets, its configuration, the limits asked for (time,
  states, memory) and the bytes of the `anabasis` program. The workers do not count: they change no
  answer. The report is always made from the file as it is now.
- Only an answer is kept, that nothing was violated or what was, and only of a search of a second or
  more. A search that a limit stopped, or that failed, is made again. The search of a mutant that
  breaks several rules is always made. A `.tla` is always searched, and so is what `run` asks.
- The report says it: `| Reused |` in the summary, `reused` next to the time of the check, and in
  `check.json` `reused` (`checks`, `dir`) and the `searches` of each one (`made`, `reused`).
- `--no-reuse` searches everything again. With `CI` in the environment nothing is reused or kept, nor
  with a variable of the checker (`EVERYSTATE_...`).
- The files are in `~/.cache/anabasis/searches` (`$XDG_CACHE_HOME/anabasis/searches`, or
  `$ANABASIS_CACHE_DIR/searches`; on Windows, `%LOCALAPPDATA%\anabasis\searches`). Delete that folder whenever you want. Past 64 MB what was not
  used for longest goes. They have the values of your model as they
  are, also those that `check.json` hides, in a folder that only you can read. One that is damaged, or
  of another version, is a new search.

**Generated model.** `anabasis/flows/pay.ts` leaves its TLA+, configurations and
manifest in `anabasis/.dist/pay/` (`.dist/pay/` next to a file that is not in a
`flows` folder), kept out of git by a `.gitignore` of its own. It is there to be
read or given to another checker. The check does not read it back.

**Modules and folders.** A flow may be in a folder, `anabasis/flows/order/index.ts`, and import the files of
its project: `import { rows } from './model'`, `import './rules'`, `export * from './more'`. A path is
`./name` or `../name`, with or without `.ts`, or a folder with an `index.ts`. They are read the same way, and
there is no Node: the files are one text, each after the ones that it imports, so a name has the same meaning in
all of them and two files cannot declare the same one. A module has `export const`, `export function`,
`export type` and `export interface` (which has no use in a flow), `export { a, b }` and `export * from`;
`as` is not accepted, because the names are one set. It may call `never(...)`, `flow(...)` and the others too.
Each file imports the words of `'anabasis'` that it uses.

- An import has to stay in the project folder, the one that holds the nearest `flows/` or `tests/` above the
  file (never past the folder with `.git` or `anabasis.yaml`), also by a link; files may not import each other,
  and a chain of imports is at most 64 files deep: all are exit `3`, and a cycle is told,
  `a.ts -> b.ts -> a.ts`. A `.ts` that is not UTF-8 is exit `3`. A flow finds `providers/<name>.ts` in the folder
  where it always was (`../providers` of `flows/`, the folder of any other file), and then in that of the project. An import that is not `'anabasis'` nor of the project is exit `3`. So is a name that the
  file does not export.
- An error, and a counterexample, say the file and the line where it is: `flows/order/rules.ts:3`. The result
  of `check` is of what all the files say, so an edit of an imported file that changes nothing of the model
  gives the same search, and one that changes it is searched again (`--no-reuse` below).
- `anabasis/flows/order/index.ts` is `order` in the names of the checks, in `.dist/order` and in the names of the
  scenarios of `run`; `flows/order/refund.ts` is `order-refund`. `setup('order.setup.yaml')` is next to the file
  that says it (also a module that the flow imports), and `providers/<name>.ts` is that of the project, as for any flow.
- `check <DIR>` checks each flow file of the folder and of the folders in it, in the order of their names. A `.ts` that
  another one imports is a module of it, and is not checked alone. A folder with none is exit `3`.
- **`covers(...paths)`** says which paths of the repository the flow covers (the CI chooses what to run by it).
  It takes texts, or a constant of the files that is a text or a list of texts, `covers(...PATHS)`, and may be
  called more than once and in any file. A path is relative to the root of the repository, not empty, with no
  `/` before and no `..`: else exit `3`. A constant that only `covers` reads is not part of the flow; a text that the file also reads stays in it,
  a list cannot be both (exit `3`). Two files cannot declare a constant with the same name, and `covers` is
  always a statement of its own at the top, called by that name. A folder that `check` or `validate --covers`
  reads may not have a link to a file outside of it. `validate --covers` says them ([6.2](#62-subcommands)).

#### 6.4.2 `run` of a Flow File (experimental)

`anabasis run anabasis/flows/wallet.ts` makes each `scenario` and `regression` of the
file against the running service, each from a clean state. `anabasis.yaml` says how the
service starts, as for any spec. The file says the rest:

```ts
service('wallet')                                // who answers, and others that have to be up
setup('wallet.setup.yaml')                       // `requires` of a spec: rows, variables
readFrom(wallet, GET('/state'))                  // each field under its own name
readFrom(txs, GET('/state'), '{field}.{id}')     // a pattern for all the fields
readFrom(order, table('orders', 'id = {id}'), { paid: 'paid_at IS NOT NULL', status: 'status' })
```

| Place | How it is read |
|---|---|
| `GET(path, { as, headers })` | JSON of the first service. A place is a dotted path (`data.items.0.status`). A 404 of a path with `{id}` says that the row does not exist |
| `table(name, condition)` | The Postgres or MySQL of `database`. `{id}` is a parameter, without quotes. A place is a column or any SQL (`count(*)`, `upper(state)`). With places, only the fields that have one are read there. All the tables are read in one statement, so they are of the same moment. A `NULL` is refused: say what it means |
| `fake(name)` | What a file of `providers/` counted, only for a `one`: `calls`, an answer (`paid`: how many times it was given), a route (`POST /charges`: how many times it was called), or a sum of them, `calls - refused` |

A `one` or `many` may be in several places. A field with a place of its own goes there, and
the others go to the `readFrom` without places. A field that is `null` in a JSON is not read. A row that does not exist counts as the file
starts it, and is shown as such. Numbers are whole, a boolean is true or false (in a table of MySQL, 1 or 0), and a status
has to be one of the words of the file: anything else stops the scenario (exit `2`), because a
rule over it would say nothing.

**What happens.**

1. `check` runs on the scenario first. One that the design does not follow is `invalid`
   (exit `3`), and nothing is started.
2. Before the first step the service is read. A field that does not start as the file says
   stops the scenario (exit `2`), with both values.
3. A flow is its request. It has to be answered as the design does in some order of events: 2xx
   or 3xx when it is accepted, 4xx for `refused()`. A 5xx always fails.
   A `429` counts as any 4xx, and has a warning with the call: a rate limit in front of the
   service may have said it, and then the rule of the design never ran. `http_rate_limit`
   ([3.1](#31-top-level-fields)) makes `run` keep to such a limit. Only the run that is reported is
   looked at, and only what was answered before its end, so no warning does not prove that there
   was no `429`.
4. After each step the service is read, and every `never` is held to it. When something seems
   wrong and it reads more than one place, which are not of the same moment, it is read once more.
5. `until` reads again until it is true, for the time that it says (`await until(() => ..., { within: '90s' })`,
   or `'5m'`), or else for `--until-s` seconds (default 30), and stops at once when
   a look finds a broken `never`. `expect` reads once.

**Green needs proof.** `never`, `expect` and `until` are three-valued: what needs a field that
nothing reads, or `quiet()` and `running(f)`, which nobody sees from outside, is `not_checked`, and
the output says why. A scenario passes only when some `expect` or `until` of it was read (some
`never`, when it has none) in a row that exists. Otherwise it is inconclusive.

**`together`.** With `database` in `anabasis.yaml`, the requests go through the proxy of
[`interleave`](#47-interleave-the-order-of-concurrent-requests-in-the-database), which
stops each one before each of its commands and lets another one go first. That takes one
clean run for each order, at most `--tries` (default 20), and ends when every single switch was
tried; `lifecycle.reuse_environment` keeps the services between them. Without a database, or when
the order cannot be controlled, the requests are sent at the same moment and go as they arrive,
`--tries` times (default 1). The result says which of the two it was (`order`), and why. A green by
chance is weaker, and a red by chance may not come back.

**Providers.** Each `providers/<name>.ts` that `answers(charge, '<name>')` names is served by the
binary on a loopback port, and the variable of its `standsFor` has the address for the service.
`{id}` of the path and `{body.amount}` of the request go into a reply; a text that is only one of
them becomes the value itself, so a number stays one. The calls are in
`provider-<name>.log.jsonl`. One that no route takes gets a 404, and a warning.

- In a scenario with `charge.called()` or `charge.answers('paid')`, each call to a route with several
  answers is held until the scenario answers, the oldest first. In the others, the route gives its
  first answer.
- A call of the test ends with its response, or once a stand-in holds what it asked. One that went on
  to ask the provider was not refused, and is held to the design so. One that does neither, next to
  one that is held, most likely waits for a lock of that one: after 2 seconds the scenario goes on.
- `called()` and `answers()` wait for the call for `--until-s` seconds. `answers()` ends when the
  service answers the call of the test, or asks a provider again. When no call of the test is open, as
  with a consumer, nobody outside sees that end: it is taken from a service that looked the same for
  half a second. After those, wait with `until` and not with `expect`.
- What the service answers to a call once the provider had answered is in the report, and the design
  does not say what it has to be. A 5xx there is a warning, and a call that is lost is exit `2`.
- While a call is held, whoever asked waits. An instance that takes one message at a time takes no
  other until the answer, so what the design allows at the same time needs two instances, as in
  production: two entries of `services`, both named in `service(...)`. An `until` that gives up with
  a call still held says which one, in `warnings`.
- With two calls in a `together`, the requests go by chance: one that is held cannot be ordered in
  the database.
- With modes (`answers(charge, 'bank', { paid: 'default' })`) the program is yours, and goes in
  the `providers` of the setup. A scenario cannot answer for it (`not_run`).

**Triggers.** A flow that begins with `webhook`, `someone` or `clock` says beside `readFrom` how a test
makes it begin. `{id}` is the row:

```ts
trigger(paid, POST('/webhooks/bank', { charge: '{id}' }))                        // a request
trigger(dispute, sql('INSERT INTO disputes (sale_id) VALUES ({id})'))            // an operation in the database
trigger(release, command('node', 'scripts/release.mjs', '{id}'))                 // a job, or a message sent to a queue
```

- A request is held to the design as any other: it has to be answered 2xx or 3xx.
- `sql` is one statement in the `database`, where `{id}` is a parameter, without quotes. The step ends
  when it is committed.
- `command` is a program and its arguments, each one apart and without a shell, in the folder of the
  service, with the isolation of the `exec` step ([4.6](#46-step-types-type)) and its templates
  (`{{services.api.url}}`, `{{database.port}}`), which are not looked for in an id. The step ends when it exits, and it has
  `--until-s` seconds, as a statement has. What it causes later is waited for with `until`.
- `clock('10 minutes')` (seconds, minutes, hours or days) needs no trigger when `anabasis.yaml` has a
  `clock`: that clock goes on by this much. It cannot be in a `together`.
- A statement or a command that fails is exit `2`: it says nothing of the service.
- In a `together` with a `sql` or a `command`, everything goes by chance, and the result says so.

A scenario with a flow that nothing makes begin is `not_run` (exit `2`), with the line to write.

**Logs.** A scenario that did not pass has in its evidence what its services wrote, `service-<name>.log`,
also when one of them never answered. It is the last 1 MiB of the `log_file` of the service, or what a service
with `start` wrote in its output. For one that `lifecycle.up` starts, say its `log_file` in
`anabasis.yaml`. It goes through the redaction of [section 7](#7-evidence-redaction--replay-guarantees), and
the credentials of its environment and the passwords of URLs are taken out too. A secret that the service made up
itself and writes in plain text is not known to anybody: see it before you publish the folder.

**Exit codes:** `3` when some scenario is `invalid`, then `1` when one failed, then `2` when one
is `inconclusive` or `not_run`, and `0` when all passed. Other errors of the file or of the
options are `3`. `--name` chooses scenarios by the names of `check`.

**Does a scenario catch the bug?** `mutant`, `pair` and `validate` do not take a flow file. Commit
the defect on a branch of your own and use `run --sha <COMMIT>`: the service is built from that
commit, and the flow file is the one of the folder you are in.

**`flow-run.json`**, in `--out` (default: a new folder in the evidence of the project) and on
standard output, is for other programs, such as one that reviews a pull request. Fields may be
added; `version` changes when one is renamed or goes away.

| Field | Meaning |
|---|---|
| `version`, `experimental`, `file`, `sha`, `status`, `exit_code`, `out` | `status` as of a scenario |
| `scenarios[]` | `name`, `text`, `file`, `line`, `kind` (`scenario` or `regression`), `status` (`passed`, `failed`, `inconclusive`, `not_run`, `invalid`), `cause` ([6.5](#65-cause-timing-and-environment-reuse)), `message`, `order`, `steps`, `claims`, `rules`, `not_read` (`what`, `why`), `warnings`, `evidence`, `replay`, `logs`, `duration_ms` |
| `scenarios[].order` | `{ by: "postgres", times, every_switch, orders }`, the same with `"mysql"`, or `{ by: "chance", times, why }`. Absent without `together` |
| `scenarios[].steps[]` | `line`, `text`, `result` (`ok`, `wrong`, `error`, `not_reached`) and `calls` (`by`: `http`, `sql`, `command` or `clock`; `method`, `path`, `persona`, `body`; `sql`, `with`; `command`; `seconds`; `status`, `response`), or `provider` (`name`, `call`, `answer`, `reply`) |
| `scenarios[].claims[]` | Each `expect` and `until`: `kind`, `text`, `file`, `line`, `status`, `seen`, `expected`, `found`, `read`, `why`, `evidence` |
| `scenarios[].rules[]` | Each `never` in that scenario: `text`, `file`, `line`, `status`, `seen`, `looks` and `checked` (how many times the service was read, and in how many it could tell), `read`, `why`, `evidence` |
| `rules[]` | Each `never` over all the scenarios: `text`, `file`, `line`, `status`, `scenarios` (how many say each `status`), `seen`, `read`, `why`, `evidence[]` |

`status` of a claim is `held`, `broken`, `not_checked` (`why` says what is missing) or `not_reached`.
A rule has one more:

| `status` of a rule | Meaning |
|---|---|
| `broken` | It happened |
| `not_checked` | At least once nobody could tell. It wins over `held`, in a scenario and over all of them: what was held elsewhere says nothing of the place where it could not be read |
| `held` | Every look could tell, and the service came close to breaking it |
| `not_tried` | Every look could tell, and it was held because nothing came close: a rule about refunds, where nobody refunded |
| `not_reached` | No look got there |

**Came close** is measured. A `never` is read as the ways in which it could be broken: each side of a
`||` is one, and the sides of a `&&` go together. A way was tried when, in one row, one side alone kept it from
happening, and that side had moved in the run. It has to be a number, or have been true before, or
another side has to have become true. So `refunded && !debited` needs a refund, and `debits > 1`
needs a debit. Each way has to be tried, in any of the scenarios. It does not show that the test
would catch the bug: for that, see "Does a scenario catch the bug?". `not_tried` and `not_checked`
change no exit code.

`seen` is true when the service was read
and could tell at least once. `read[]` has `what` (`txs[t1].debits`), `value`, `from` (`GET /state →
debits.t1`) and `no_row`. `evidence` is the line of `steps.jsonl` that shows it: `scenario`, `file`
(from the folder of the report) and `step`. All of it went through the redaction of
[section 7](#7-evidence-redaction--replay-guarantees).

---

#### 6.4.3 Files of Tests (`test`, experimental)

> Experimental: the format may change in any version.

A plain test of an API, without a model: calls, and what is expected of them. A file is one of tests when it
imports `test`. It goes in `anabasis/tests/<name>.ts`, is read and never run, and each `test` becomes the same
steps as a YAML of [section 4](#4-reproduction-yaml-schema), run by the same engine: clean state, evidence,
verdicts and exit codes are those of a spec. A form that does not fit is an error with its line (exit `3`).
[`examples/python-wallet/anabasis/tests/open.ts`](../examples/python-wallet/anabasis/tests/open.ts) is a whole one.

```ts
import { as, expect, given, service, sql, test } from 'anabasis'

service('api')
const ana = as('ana')
const bob = as('bob')

test('ana does not change an order of bob', async () => {
  const made = given(await bob.POST('/orders', { item: 'book' })).toAnswer(201)
  // the order is not hers
  expect(await ana.PATCH(`/orders/${made.body.id}`, { item: 'pen' })).toAnswer(404)
  expect(await sql(`SELECT item FROM orders WHERE id = '${made.body.id}'`)).toEqual([{ item: 'book' }])
})
```

- `run <FILE.ts>` runs its tests, `check <FILE.ts>` (with no option) and `validate <FILE.ts>` read them and start nothing, and a
  folder may have files of tests next to its YAML. `explore` and `replay` do not take one. The id is the name of
  the file, and with several tests `<file>.<name of the test>`.
- **Folders and modules.** Files of tests may be in the folders of `anabasis/tests/`, at any depth
  (`tests/auth/login.ts`), and import helpers of the project, as a flow does ([6.4.1](#641-flow-files-ts-experimental)):
  `import { buildOrder } from '../shared/helpers'`. A `.ts` that does not import `test` is not a test, and is
  not read alone: it is a module. Folders that start with a `.` and `node_modules` are not read. A file in the
  folder of the suite has the id above; one in a folder inside has `<folders>.<file>`, joined by `.`, and with
  several tests `<folders>.<file>.<name of the test>` (`auth.login`, `billing.refund.pays-back`), so that
  `auth/scope.ts` and `billing/scope.ts` are not the same. A folder with `*.yaml` is still left out of the suite and
  listed in `skipped_subdirs`; the `.ts` of the same folder are read. Run alone, a file has the id of its name.
  `covers(...paths)` works as in a flow.
- **Some tests of a file.** `--name <ID>`, with `*` for any text, chooses them in `run`, `pair` and `mutant`. A name
  that finds none, also because of a `--tag`, is exit `3`, with the ids next to the names of the tests. When some were left out, `suite.json`
  and `mutant_suite.json` have `out_of`, how many the file has, and the reports say it in words.
- **`pair <FILE.ts>`** takes one test: the only one of the file, or the one that `--name` finds. **`mutant <FILE.ts>`**
  takes them all, or those of `--name`, and always gives the scores (`mutant_suite.json`), as a folder does. The file and
  its `setup('x.yaml')` are read once, from where you are, as a YAML is: a commit without them is no problem, and
  a patch does not change them. What a request sends with `file('x')` comes from the commit that runs, also as in a
  YAML: a commit without it is `Inconclusive`.
- **What proves and what prepares.** `expect` proves: when it is not so, the run is `Fail`. Anything else
  prepares: when it is not so, the run is `Inconclusive`. `given(...)` says how the preparation has to be, and a
  call alone has to answer 2xx. One answer has `given` or `expect`, not both. A test without `expect` is refused.
- **Nothing is left out in silence.** Refused: a call without its `await`, also one kept in a `const`; an
  `expect` that says nothing; a `sql`, `redis` or `log` that nobody looks at; a persona that `anabasis.yaml` does
  not have; an argument too many; an `if`.
- **A request goes where its `await` is.** JavaScript sends it at the call, so nothing else may happen between
  the two. For requests at the same moment, `await together(a, b)`.
- **Functions, `const`, `let` and loops** over what is in the file are followed. How many things an answer has is
  only known when the test runs, so there is no loop over it.
- **The comment right above a line** is the name of its step. Without one, it is the line.

| Word | Meaning |
|---|---|
| `test(name, [{ tags, fresh }], async () => ...)` | One spec. `fresh` is `requires.fresh_environment` |
| `service(...names)` | Who answers, first, and others that have to be up |
| `GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `OPTIONS` | `POST(path, body)`, without a persona. The body is an object, a list, a text sent as it is, or a `form` |
| `as(persona, { headers, to, basic })`, `as({ ... })` | Who calls, in front: `const ana = as('ana')`, `ana.GET('/me')`. `to` is another service, or a provider. `basic` is `[user, password]`. Nothing about who calls goes after the body |
| `expect(answer).toAnswer(409, { code: 'IN_USE' })` | The status, and fields that the body has among others. It gives the answer back |
| `answer.status`, `.body`, `.headers`, `.size` | Used in a later call, or compared. `.size` is the bytes of the body, with `toBeGreaterThanOrEqual` |
| `toBe`, `toEqual`, `toBeOneOf`, `toContain`, `not.toContain`, `toHaveLength`, `toBeDefined`, `toBeUndefined`, `toBeGreaterThan`, `toBeLessThan` and their `OrEqual` | `toEqual` compares the whole list or object. `toContain` is below. `toStartWith` is only of a whole body that is not JSON. `toHaveLength` counts the items of a list or the letters of a text, as in JavaScript. `toBeUndefined` needs the object that would have the field |
| `sql(text, { rows })` | A `SELECT` gives its rows. What writes prepares, and `rows` is how many it has to change |
| `redis.get`, `.keys`, `.set`, `.hset`, `.delete` | `get` gives `exists`, `value`, `kind`, `ttl_ms` and `length`. `delete(pattern, { keys: 2 })` says how many it has to delete |
| `queue(name, { data: { to } })` | The jobs of a BullMQ queue with these fields, the newest first |
| `log(service)` | What it wrote in its `log_file`: `toContain` or `not.toContain`, one for each look |
| `until(() => ..., { within: '30s' })` | Asks again each second. All that it waits for goes in its own `toAnswer` or `toEqual`: nothing more is said of its answer later, and a field that a later call uses is waited for too. `await until(...).toEqual(...)` prepares, and `await expect(until(...)).toEqual(...)` proves |
| `together(a, b)` | Requests at the same moment. `toAnswer([201, 409])` has one status for each, in any order, and does not say which request got which. `find((r) => r.status === 201)` takes the only one with it, once `toAnswer` said that there is one |
| `sleep('12s')` | The test stands still |
| `text.match(/token=(.+)/)[1]` | A piece of a text, for a later call. The pattern has one group and no flags |
| `form({ ... })`, `file(path, { name, type })`, `file({ name, type, text })` | A form with files. `base64` may take the place of `text` |
| `hmac('sha256', secret, message, 'hex')`, `totp(secret)` | A signature (`hex`, `base64` or `base64url`), and the code of an authenticator now |
| `setup(file)`, `setup(sql(...))`, `setup(redis.set(...))`, `env({ ... })`, `provider(name, command(...), { standsFor, env })` | What is there before each test: `requires` |

**Values of an answer.** Used as a whole (`toBe(a.body.total)`, `{ total: a.body.total }`), a value keeps its
type. In a text, a path or a header it is its text. A field that is not there is never equal to anything, also when
neither answer has it: the step that should have given it does not match. A `null` that is there is a value.

**`toContain`** looks at what the value is. What it cannot look at fails, with `not` too, and says what to write.

| The value is | `toContain(x)` | `not.toContain(x)` |
|---|---|---|
| a text | it has this piece | it does not |
| a list | it has an item equal to `x`, whole: `['pencil']` does not contain `'pen'` | no item is equal, and all of them are of the type of `x`. An empty list passes |
| anything else, `null`, or not there | fails | fails |

`{ times: 2 }` counts the pieces, or the items. To look for a piece anywhere in an answer, also in the names of the
fields, say it: `expect(JSON.stringify(answer.body)).toContain('"paid":true')`. That is the JSON that a `contains` of
a YAML looks at: without spaces, with the names in alphabetical order, and `10.0` as `10.0`. As in JavaScript, a text in it has
quotes around it, and its own quotes have a `\` before them. There `not.toContain` looks for the piece as it is
written and also as it is in a JSON. It goes only in an `expect` or a `given`, and never in a request.

**Numbers.** `10` and `10.0` are the same, as in TypeScript; in the `equals` of a YAML they are not. Whole numbers are
compared digit by digit, also inside a list or an object, which is stricter than JavaScript. Past 2^53, a number with
a decimal is the same as no other, and one written in the file is refused.

**A value of a `together`.** Its answers are looked at when all of them came, one after the other, so one may be compared with
another. No request of a `together` can use an answer of the same one.

### 6.5 Cause, Timing, and Environment Reuse

**Cause.** Every result that did not pass says whose problem it is, in a machine-readable `cause` (`run` output, `suite.json` items, `suite.md`, `replay.json` executions, and `pr-proof.json` `suite.causes`). It never changes a verdict or an exit code; a failure of the environment is never a `Pass`, and a failure of the product is never blamed on the environment.

| `cause` | Meaning |
|---|---|
| `product` | A `proof` step's assertion mismatched, or formal conformance failed (`mismatch`, `invariant`); a `setup` request or persona login the service answered with a 5xx; a request after which a service that was healthy is down (its process gone, or its healthcheck no longer answers). The verdict of the last three stays `Inconclusive`. |
| `environment` | The environment did not come up or stayed unhealthy: containers, database template or clone, Redis, build/`reset`/`up` hooks (including a refused variable), fake providers and their ports, healthchecks, dead-proxy, or a transport/connection error during a step while the service is still healthy (when the service cannot be checked, because it has no pid and no healthcheck, the message says so). |
| `spec` | The spec is wrong or stale: a fixture or SQL the database rejected (syntax, data, or integrity error), an undefined variable, an invalid condition or projection, a `setup` step whose precondition no longer holds (a 4xx or unexpected value, never a 5xx), a formal model that cannot be loaded. |
| `limit` | A bound was hit: the formal checker's limits, or `--budget-min` (`NotRun`). |

`suite.json` has `causes` (counts) and `suite.md` opens with `Not passed, by cause: ...`. A `Flaky` result carries the cause of its failing attempt.

**Timing.** `suite.json` has `phases` per item (summed over its attempts) and `phase_totals`, in milliseconds: `teardown_ms` (`down` and stopping services/providers), `database_ms` (template check/clone, Redis flush), `startup_ms` (containers, `build`, `reset`, fake providers, `up`, health verification), `steps_ms`, `probes_ms` (formal observation probes), `formal_ms` (the conformance check). `run` prints the same `phases`. Specs may run in parallel, so totals can exceed `duration_ms`.

**Environment reuse (`lifecycle.reuse_environment: true`, Level 2, off by default).** The services started for one run are kept for the next run that asks for exactly the same environment (the same services, `requires.env`, `requires.flags`, fake providers, chaos providers, and commit). It applies between:

- the specs of a folder (`run <DIR>`), for each worker;
- the schedules of one `interleave`, with the conditions of [4.7](#47-interleave-the-order-of-concurrent-requests-in-the-database), also in `run <SPEC>`;
- the runs of one `explore`, shrinking included.

Between runs it still: runs `lifecycle.reset_reused` (or `reset`), recreates the database from its template, flushes Redis, truncates service logs, and stops and starts fake providers again. It does **not** reset memory or caches inside the services, and a pool that does not reconnect after its database is recreated will fail the next run, which is why reuse is off by default. A bug that only a process that has just started has (a cache filled by the first request) is looked for once per start, not once per run.

**What `reset` removes does not come back.** Before a new environment, `reset` can throw a broker away because `up` starts another one. With kept services `up` does not run, so the same `reset` leaves them with no broker. They stay healthy, their consumers get nothing, and every spec that waits for a message times out. `reset_reused` is the hook for that case: it empties the broker and leaves it running.

```yaml
lifecycle:
  up: ./up.sh                                    # starts the broker and the services
  reset: docker compose rm -sfv kafka            # before `up`
  reset_reused: node empty-topics.mjs            # instead of `reset`, with kept services
  reuse_environment: true
```

- When there is no `reset_reused`, `reset` runs before every run, also with kept services.
- With `database.template`, the database is dropped (in MySQL, emptied) before `reset_reused` and made again after it. While the hook runs, the services can neither publish what the last run left in an outbox nor write to the database of the next run. A hook for a queue should wait until the consumers finished what they already took, and then delete the messages.
- When `reset_reused` fails or times out, the kept environment is thrown away, a new one is started, and the run has a `warning`. So a hook that cannot tell that everything is empty should fail.

**Verdicts.**

- Reuse is checked with the services' healthchecks first; a service that died is replaced, never reused.
- A spec of a folder that does not pass on a reused environment is repeated once, as its second attempt, on a brand-new one (the same single retry every failing spec gets, so no third execution), and the two attempts are classified as in [6.2](#62-subcommands): `Fail`/`Inconclusive` with cause `product` followed by `Pass` is `Flaky` (exit `1`, the failing attempt's evidence and cause cited), never `Pass`. The summary names both explanations, intermittent product behavior or state another spec left inside the service, and the remedy for the second: `requires.fresh_environment: true`. `Fail` on both is `Fail`. A reused attempt that was inconclusive for `environment`, `spec`, or `limit` reasons followed by `Pass` stays `Pass` with a warning. `attempts` is `2` and both attempts' evidence is kept. Reuse on or off never changes the status or exit code of an intermittent bug.
- In `explore`, and for each schedule of an `interleave`, the repeat on a brand-new environment is part of the same run, and decides it. A failure of the product that the repeat does not show is `Inconclusive` with cause `product`. The evidence of the reused run is in a folder `reused`, inside the evidence of the run, or in a folder of its own when a file is run without `--out`.
- A passing run keeps its environment for the next one; any other run tears it down. So does a run that leaves state anabasis cannot put back: a spec with a `clock` step, a chaos provider in play, or per-run containers/compose (suite-scoped containers are kept and their `setup` hooks re-run on every spec).
- `pair` and `mutant` never reuse, neither across their sides nor between runs, nor between schedules. `run <SPEC>` always starts from scratch.

## 7. Evidence, Redaction & Replay Guarantees

1. **Single-Exit Redaction (`redact.rs`):** Every line of `steps.jsonl`,
   `formal.json`, summaries, `card.md`, `replay.json`, `replay.html`, and
   `replay.md` passes through a single redaction pipeline that:
   - Redacts secret-named JSON keys and credential headers to `<redacted>`, also when the
     name says that it was typed again: `transactionPinConfirmation`, `confirm_pin`.
   - Scrubs JWT-shaped tokens (`eyJ…`) in free text.
   - Hides the value of a secret-named parameter in the query of a URL, or after its
     `#`, in any text: `/reset?token=<redacted>`. That is the path of a request, a
     message, the line of a `.ts`, the log of a service, and a link in an answer.
     `{{name}}` and `${name}` stay. The service gets the real value. `compare`
     tells such a value apart as hidden, as any other. A secret in the path itself,
     `/reset/<secret>`, is not known, and is shown. The YAML that `explore` and
     `synthesize` write keeps the value, because it has to run again.
   - Takes `service-<name>.log`, `provider-<name>.out` and `provider-<name>.log.jsonl`
     of the evidence line by line, once the process that writes them has ended.
     Until then they are as the process wrote them, and stay so if anabasis is
     killed. A `log_file` of your own is never changed.
   - Masks all runtime secrets (tokens, Redis reads, `compute` outputs/secrets,
     saved secret fields; length ≥ 4, including JSON-escaped forms) across the
     entire `steps.jsonl` via final rewrite.
   - Truncates long values only *after* redaction and masking.
2. **Offline, Safe Replay (`replay.rs`):**
   - `replay.html` is a single self-contained HTML file with strict CSP
     (`default-src 'none'`), embedded JSON escaped against `</script>` / `<>&`,
     and DOM rendering via text nodes only.
   - `replay.md` stays within 60,000 characters (GitHub comment safe) and
     neutralizes `@mentions`, `#issue` refs, auto-links, HTML, and triple-backtick
     fences in response payloads.
