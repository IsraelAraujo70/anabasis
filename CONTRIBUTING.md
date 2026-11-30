# Contributing

Thanks for looking. anabasis is useful only if its verdicts can be trusted,
so most of this file is about how a change proves it keeps
[the contract](README.md#the-contract): the generated model contains every
behaviour the code can have, and nothing the extractor does not understand
is dropped silently. A change that conflicts with the contract loses, however
convenient it is.

The scope, the decisions taken so far and the risks are in
[`docs/plan.md`](docs/plan.md); what comes next is in
[`docs/roadmap.md`](docs/roadmap.md). Read the decision table before
proposing to change one of them, and say in the issue why it should change.

## Reporting

Use the issue forms, they ask for what triage needs:

- **False alarm**: `anabasis check` reports a violation the code cannot
  actually reach.
- **Unsupported pattern**: anabasis lists your code as not covered, or
  misreads it, and it should understand it.

Shrink the code to the smallest backend that still shows it, with generic
names (orders, payments, bookings). Never paste code you are not allowed to
publish: see [clean origin](#clean-origin).

## Setting up

You need:

- Rust 1.98 or later, with `rustfmt` and `clippy`;
- [everystate](https://github.com/mattzcarey/everystate) 0.4.4, the model
  checker (`npm install -g everystate@0.4.4`);
- for the corpus: Node 24, pnpm 11 (`corepack enable`) and Docker;
- optionally Java 21 and TLC 1.7.4 (`tla2tools.jar`), the reference checker.
  CI requires it, so run it before a change to the model.

## Running the checks

What CI runs, job by job (`.github/workflows/ci.yml`):

```sh
# rust: formatting, lints, unit and integration tests, the corpus oracle
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
ANABASIS_TLC_JAR=/path/to/tla2tools.jar ANABASIS_REQUIRE_TLC=1 cargo test --locked   # also on TLC

# corpus: every planted bug replayed on a real Postgres, and every trace conformed
cargo build
cd corpus
docker compose up -d --wait
pnpm install --frozen-lockfile
pnpm typecheck
pnpm test

# quickstart: the README quickstart, command by command, then the sample's typecheck
python3 .github/scripts/follow-quickstart.py
(cd examples/quickstart && npm ci && npx prisma generate && npx tsc --noEmit)
```

`cargo test` needs no database: it checks every corpus `expected.toml`
against the code, the extractor against every hand-written
`expected-ir.json`, and `anabasis check` against every expected verdict, at
exactly its locations. The corpus scenarios are slower; run them when you
touch the corpus, the trace instrumentation or `conform`. The quickstart
script runs the steps for real: it installs `anabasis` from your checkout
into `~/.cargo/bin` and everystate 0.4.4 globally, and edits
`examples/quickstart`. It refuses to start on an edited sample; `git checkout
examples/quickstart && git clean -fd examples/quickstart` puts it back.

## A new pattern enters with a corpus case

The [corpus](corpus/README.md) is the acceptance test of the whole project.
Teaching the extractor a new pattern (an ORM call, a lock, a kind of entry
point) starts there, before any extractor code:

1. Add `corpus/cases/NN-domain-what/` with two twins, `buggy/` and
   `fixed/`: the same small NestJS app, with one planted bug that needs the
   new pattern and the same code with the bug fixed.
2. Write `expected.toml` for each twin: the verdict of each promise, the
   file and line a counterexample may end at, what must be listed as not
   covered. `cargo test` checks every location against the code.
3. Write `expected-ir.json` for each twin **by hand**, from the code, never
   copied from the extractor's output. When the extractor disagrees later,
   decide against the code which one is wrong.
4. Write `scenario.test.ts`: it runs both twins on a real Postgres and shows
   the bug in `buggy/` and not in `fixed/` (it must fail if the twins are
   swapped), forcing the race with the harness rather than hoping for it.
5. Only then change the extractor or the model until `cargo test` and the
   corpus pass.

A pattern the extractor should **not** model yet still must not vanish: add
it to `crates/anabasis/tests/fixtures/unrecognized` with its
`// uncovered:` marker, and `tests/unrecognized.rs` fails if it comes out
silently.

## What tests check

- Observable behaviour: the IR produced, the verdict, the counterexample,
  the exit code, the trace. Not internal calls, not mocks.
- Every new rule of the model has a test from a hand-written IR in
  `crates/anabasis/tests/model.rs`, and the test was seen failing with the
  rule broken. Say in the pull request how you broke it.
- A new gate (a CI step, a test that guards a promise) is seen failing on
  broken code before it is trusted.
- A verdict holds on both checkers: everystate and TLC must agree, with the
  same number of states.
- Never weaken an existing test or expectation to make a change pass. If an
  expectation is wrong, show why from the code in the pull request.

## Clean origin

The idea for anabasis came from looking at a private backend, and nothing
from it, or from any code you cannot publish, enters this repository: no
entity names, business rules, code or models. Corpus cases, examples and
issue reproductions are written from scratch with generic domains.

## Pull requests

- One concern per pull request, with the issue it closes.
- Code, docs and commit messages in English.
- A decision that changes how anabasis models code goes in the decision table
  of `docs/plan.md`, with what it replaced and why.
- When a change alters the README's quickstart output, update the README in
  the same pull request: the quickstart job compares them.
- CI green: `rust`, `corpus` and `quickstart`.

By contributing you agree your work is released under the [MIT licence](LICENSE).
