# anabasis

Derives a TLA+ model from a NestJS + Prisma backend (or generic exported
TypeScript entry points) and model-checks the promises the code must keep
("a terminal status is never overwritten", "a balance never goes negative"),
hand-written `.tla` refinements (`[[refinements]]`), and concurrency
mutations (`anabasis mutate`). It also runs hand-written `.tla` + `.cfg`
specs directly with TLC parity (`anabasis tla`). A violation comes back as a
sequence of steps pointing at TypeScript files and lines.

The TLA+ model checker (`anabasis-everystate`) is built into the `anabasis`
binary: no separate `everystate` or JVM install is needed.

```sh
cargo install anabasis --locked
anabasis init path/to/project
anabasis check path/to/project
anabasis tla Spec.tla -config Spec.cfg
anabasis mutate path/to/project
```

TypeScript teams can install the prebuilt binary with npm instead
(`npm install -D anabasis`, with the model checker built in), and run it in
CI with the GitHub Action. The contract, usage and design are in the
[repository](https://github.com/IsraelAraujo70/anabasis).

MIT licensed.
