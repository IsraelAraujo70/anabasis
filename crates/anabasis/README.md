# anabasis

Derives a TLA+ model from a NestJS + Prisma backend and model-checks the
promises the code must keep ("a terminal status is never overwritten",
"a balance never goes negative"). A violation comes back as a sequence of
steps pointing at TypeScript files and lines.

```sh
cargo install anabasis --locked
npm install -g everystate@0.4.4   # the model checker anabasis runs
anabasis init path/to/project
anabasis check path/to/project
```

TypeScript teams can install it with npm instead (`npm install -D
anabasis`, which brings the pinned everystate with it), and run it in CI
with the GitHub Action. The contract, usage and design are in the
[repository](https://github.com/IsraelAraujo70/anabasis).

MIT licensed.
