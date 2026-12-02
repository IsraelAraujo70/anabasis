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
for your platform (`@israelaraujo70/anabasis-linux-x64`, `-linux-arm64`,
`-darwin-x64`, `-darwin-arm64` or `-win32-x64`), so do
not install with `--omit=optional`. `ANABASIS_BINARY` overrides the binary.
The model checker is built into it: a vendored copy of
[everystate](https://github.com/mattzcarey/everystate) (MIT, copyright (c)
2026 Matt Carey; see `NOTICE`).

The contract, usage, the GitHub Action and the design are in the
[repository](https://github.com/IsraelAraujo70/anabasis).

MIT licensed.
