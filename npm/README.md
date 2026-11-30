# anabasis

Derives a TLA+ model from a NestJS + Prisma backend and model-checks the
promises the code must keep ("a terminal status is never overwritten", "a
balance never goes negative"). A violation comes back as a sequence of steps
pointing at TypeScript files and lines.

```sh
npm install -D anabasis
npx anabasis init .
npx anabasis check .
```

This package holds a launcher. The binary comes in the optional dependency
for your platform (`anabasis-linux-x64`, `anabasis-linux-arm64`,
`anabasis-darwin-x64`, `anabasis-darwin-arm64`, `anabasis-win32-x64`), so do
not install with `--omit=optional`. The model checker,
[everystate](https://github.com/mattzcarey/everystate), comes pinned as a
dependency; `ANABASIS_EVERYSTATE` overrides it, and `ANABASIS_BINARY`
overrides the anabasis binary.

The contract, usage, the GitHub Action and the design are in the
[repository](https://github.com/IsraelAraujo70/anabasis).

MIT licensed.
