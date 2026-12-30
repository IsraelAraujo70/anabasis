# Contributing

Thanks for looking. `anabasis` is useful only if its verdicts and evidence can
be trusted, so changes must stay aligned with
[`docs/contract.md`](docs/contract.md): strict `deny_unknown_fields`
parsing, single-exit secret redaction, deterministic exit codes, loopback-only
isolation, and in-process TLA+ conformance via `anabasis-everystate`.

> **Looking for Anabasis v1?** The v1.x static extractor and its historical
> docs (`plan.md`, `roadmap.md`, `formats.md`, `ir.md`, `model.md`, etc.) are
> archived at git tag
> [`v1.2.0`](https://github.com/IsraelAraujo70/anabasis/tree/v1.2.0) and branch
> [`legacy/v1`](https://github.com/IsraelAraujo70/anabasis/tree/legacy/v1).

## Reporting issues

When opening an issue, include:

- The `anabasis` version (`anabasis --version`) and OS/platform.
- A minimal `anabasis.yaml`, reproduction YAML spec, and (when relevant)
  `.tla`/`.cfg` model using generic domain names (orders, wallets, bookings).
- The exact command, exit code, and redacted output or `replay.md`.

Never paste code, credentials, or data you are not allowed to publish: see
[clean origin](#clean-origin).

## Setting up

You need:

- Rust 1.98 or later with `rustfmt` and `clippy` (the TLA+ engine,
  `anabasis-everystate`, is a crate in this workspace at `crates/everystate`,
  so no JVM or external checker is required).
- Node.js 24+ to run `node npm/scripts/versions.mjs`.
- Python 3 to run the [`examples/python-wallet`](examples/python-wallet)
  example suite.
- Optional: Java 11+ to [compare with TLC](#comparing-with-tlc).
- Optional: local Postgres, MySQL and Redis instances for the live integration suites
  (`crates/anabasis/tests/live_pg_redis.rs`), and Docker for container/compose
  tests.

## Running the checks

What CI runs ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)):

```sh
# rust job: formatting, lints, unit and integration tests, npm version sync
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
node npm/scripts/versions.mjs

# python-wallet example suite
cargo build --locked -p anabasis
./target/debug/anabasis --config examples/python-wallet/anabasis.yaml validate examples/python-wallet/specs
./target/debug/anabasis --config examples/python-wallet/anabasis.yaml run examples/python-wallet/specs --out .anabasis/out
```

To run the live Postgres + Redis integration suite against local services:

```sh
ANABASIS_TEST_PG_ADMIN_URL="host=127.0.0.1 port=5432 user=postgres password=postgres dbname=postgres connect_timeout=5" \
ANABASIS_TEST_REDIS_PORT=6379 \
cargo test --locked --test live_pg_redis -- --nocapture
```

The MySQL tests need a server of their own, 5.7 or 8.0, where they may create databases and users.
CI runs them on both:

```sh
docker run -d --name anabasis-mysql -e MYSQL_ROOT_PASSWORD=verify-root -p 127.0.0.1:55480:3306 \
  --tmpfs /var/lib/mysql mysql:8.0 --skip-log-bin --innodb-flush-log-at-trx-commit=0
export ANABASIS_TEST_MYSQL_ADMIN_URL=mysql://root:verify-root@127.0.0.1:55480
cargo test --locked -p anabasis-env -p anabasis-interleave --lib mysql
cargo test --locked -p anabasis --test live_mysql
```

Set `ANABASIS_TEST_REQUIRE_LIVE=1` (or a comma-separated subset of `postgres`,
`mysql`, `redis`, `python3`) to fail tests instead of skipping when those live
dependencies are missing.

## Comparing with TLC

The verdicts of `anabasis check` are meant to be those of
[TLC](https://github.com/tlaplus/tlaplus), the reference TLA+ model checker.
`scripts/tlc-diff.sh` runs both on every check of a manifest:

```sh
scripts/tlc-diff.sh --manifest crates/anabasis/tests/fixtures/tlc/checks.yaml   # what CI runs
scripts/tlc-diff.sh --manifest your/checks.yaml --exclude-tag heavy --out result.jsonl
```

It needs Java 11 or later, and downloads TLC 1.7.4, pinned by SHA-256. It
compares the verdict, the property that is violated and, when the model holds,
the number of distinct states. Exit code `0`: all equal; `1`: something differs;
`2`: something has no answer (a limit, an error in both, or a temporal property
that TLC does not name because the configuration has several); `3`: invalid input.
The limits of the manifest are ignored; `--timeout-s` and `--heap-mb` set those
of the comparison.

The order of strings is not part of TLA+, and TLC changed its own between 1.7.4
and 1.8.0. The engine follows 1.8.0, so a violation may be reached after another
number of states (a note in `--out`), and a model whose answer depends on which
string `CHOOSE` takes may differ. To ask TLC 1.8.0, download its jar and pass
`TLC_JAR=<jar>` and `--tlc-sha256 <hash>`.

A change to the engine that a model can see needs a case in that corpus.

## What tests check

- Observable behavior: CLI exit codes, redacted `steps.jsonl` / `verdict.json`
  / `suite.json` outputs, TLA+ trace conformance and coverage witnesses, and
  offline `replay.html` / `replay.md` artifacts.
- Keep contract guarantees tested end to end; never weaken an existing test or
  contract invariant to make a change pass.
- The commands of the README quickstart and the snippets of the migration guide
  run in `crates/anabasis/tests/docs.rs`.
- Update [`docs/contract.md`](docs/contract.md) and [`README.md`](README.md)
  in the same pull request when changing CLI flags, config/spec schemas, or
  contracted output formats.

## Clean origin

Nothing from private backends or unpublished code enters this repository: no
private entity names, business rules, credentials, or models. Examples,
fixtures, and issue reproductions are written from scratch with generic
domains.

## Pull requests

- One focused concern per pull request, with a short description of the problem
  and how it was verified.
- Code, docs, and commit messages in English.
- Keep CI green (`rust` and `integration` jobs).

By contributing you agree your work is released under the [MIT license](LICENSE).
