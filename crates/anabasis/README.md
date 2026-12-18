# anabasis

Declarative, language-agnostic black-box verification, model-guided concurrency
fuzzing, and TLA+ trace conformance harness for backend services. Runs data-only
YAML reproduction specs (`init`, `setup`, `validate`, `run`, `pair`, `mutant`,
`mutant-suite`, `suite`, `synthesize`, `explore`, `pr-proof`, `replay`, `doctor`,
`down`, `mcp`), drives built-in loopback HTTP chaos proxies and virtual clocks,
checks observed runtime states against TLA+ specifications via the embedded
`anabasis-everystate` engine (with reusable `formal.observe_defaults`), scores
formal vs. concrete mutation kills, compiles tamper-evident SHA-256 PR proof
bundles, and produces redacted evidence and self-contained offline dual-track
replays (`replay.html` / `replay.md`).

The TLA+ model checker (`anabasis-everystate`) is compiled directly into the
`anabasis` binary: no separate `everystate` or JVM install is needed.

Quick onboarding for projects and coding agents:

```sh
anabasis setup --agents both --mcp
anabasis validate specs/
anabasis suite specs/ --out .anabasis/suite
anabasis pr-proof --suite .anabasis/suite/suite.json --out .anabasis/proof
```

See [`docs/v2-contract.md`](https://github.com/IsraelAraujo70/anabasis/blob/main/docs/v2-contract.md)
in the [repository](https://github.com/IsraelAraujo70/anabasis) for the complete
v2 contract (`anabasis.yaml`, reproduction YAML schema, `chaos`/`clock`,
`formal:` projections, `explore`, `mutant-suite`, `pr-proof`, `mcp`, and CLI
exit codes). Anabasis v1.x is preserved at git tag `v1.2.0` and branch
`legacy/v1`.

MIT licensed.
