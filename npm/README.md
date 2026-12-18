# anabasis

Declarative, language-agnostic black-box verification and TLA+ trace conformance
harness for backend services. Run data-only YAML reproduction specs (`init`,
`validate`, `run`, `pair`, `mutant`, `suite`, `replay`, `down`), verify observed
runtime state against TLA+ specs in-process (no JVM), score mutation kills, and
inspect self-contained dual-track HTML/Markdown replays.

```sh
npm install -D anabasis
npx anabasis init
npx anabasis validate specs/
npx anabasis suite specs/
```

This package holds a launcher. The binary comes in the optional dependency
for your platform (`@israelaraujo70/anabasis-linux-x64`, `-linux-arm64`,
`-darwin-x64`, `-darwin-arm64` or `-win32-x64`), so do not install with
`--omit=optional`. `ANABASIS_BINARY` overrides the binary. The TLA+ engine is
built into it: a vendored copy of
[everystate](https://github.com/mattzcarey/everystate) (MIT, copyright (c)
2026 Matt Carey; see `NOTICE`).

The contract, examples, GitHub Action, and v1 archive (`v1.2.0` / `legacy/v1`)
are in the [repository](https://github.com/IsraelAraujo70/anabasis).

MIT licensed.
