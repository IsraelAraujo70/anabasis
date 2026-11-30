<img src="assets/icon.svg" width="64" height="64" alt="">

# anabasis

Formal verification is rare in product backends for two reasons: writing the
model (TLA+) is expensive, and the model goes stale as soon as the code
changes. anabasis derives the model from the code instead.

It reads a NestJS + Prisma backend, takes **promises** (what must always be
true, such as "a terminal status is never overwritten"), extracts only the part
of the code that can affect each promise, generates a TLA+ model and runs a
model checker on it. The answer is either "the promise holds" or "it breaks
like this", with the sequence of steps pointing at TypeScript files and lines.
TLA+ is an intermediate format; nobody has to read it.

## The contract

> **The generated model contains every behaviour the code can have.** It may
> contain more, never fewer.

- The model passes: the code keeps that promise, within the declared bounds.
- The model fails: a real bug, or an effect of the simplification. The report
  shows the trace for a person to check.
- Nothing the extractor does not understand is dropped silently. It becomes
  "anything can happen here" in the model, or it is listed as **not covered**,
  with file and line.

Every design decision that conflicts with this contract loses.

## Status

v1 targets NestJS + Prisma + Postgres and checks five built-in promises on every
status enum ([definitions](corpus/README.md#the-promises)). The scope, stack,
milestones, risks and decisions are in [`docs/plan.md`](docs/plan.md).

- **M0, corpus**: done. Seven mini backends with planted bugs, their fixed
  twins, expected verdicts, and scenarios that reproduce every bug on a real
  Postgres. See [`corpus/`](corpus/README.md).
- **M1, extraction** to the IR in [`docs/ir.md`](docs/ir.md): in progress.
- M2 TLA+ and checking, M3 watch mode, M4 user promises and slicing, M5 trace
  conformance: not started.

## Layout

```text
crates/anabasis   the CLI (commands are stubs until M1)
crates/corpus     loads the corpus and checks that its expectations point at real code
corpus/           the acceptance corpus (TypeScript, pnpm workspace)
docs/plan.md      scope, stack, milestones, risks, decisions
docs/ir.md        the intermediate representation
```

## Development

```sh
cargo fmt --all --check && cargo clippy --all-targets -- -D warnings && cargo test
cd corpus && docker compose up -d --wait && pnpm install && pnpm test
```

## License

MIT
