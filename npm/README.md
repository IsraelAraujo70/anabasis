# anabasis

Declarative, language-agnostic black-box verification, model-guided concurrency
fuzzing, and TLA+ trace conformance harness for backend services. Run data-only
YAML reproduction specs (`init`, `setup`, `validate`, `run`, `pair`, `mutant`,
`mutant-suite`, `suite`, `synthesize`, `explore`, `pr-proof`, `replay`, `doctor`,
`down`, `mcp`), inject HTTP chaos faults and virtual clock steps, verify
observed runtime state against TLA+ specs in-process (no JVM), score formal
mutation kills, compile tamper-evident SHA-256 PR proof bundles, and inspect
self-contained dual-track HTML/Markdown replays.

```sh
npm install -D anabasis
npx anabasis setup --agents both --mcp   # config + specs + coding-agent skills + .mcp.json
npx anabasis validate specs/
npx anabasis suite specs/ --out .anabasis/suite
npx anabasis pr-proof --suite .anabasis/suite/suite.json --out .anabasis/proof
```

This package holds a launcher. The binary comes in the optional dependency
for your platform (`@israelaraujo70/anabasis-linux-x64`, `-linux-arm64`,
`-darwin-x64`, `-darwin-arm64` or `-win32-x64`), so do not install with
`--omit=optional`. `ANABASIS_BINARY` overrides the binary. The TLA+ engine is
built into it: a vendored copy of
[everystate](https://github.com/mattzcarey/everystate) (MIT, copyright (c)
2026 Matt Carey; see `NOTICE`).

The contract, runnable `examples/python-wallet/` concurrency-race demo, GitHub
Action, and v1 archive (`v1.2.0` / `legacy/v1`) are in the
[repository](https://github.com/IsraelAraujo70/anabasis).

MIT licensed.
