# anabasis

Declarative, language-agnostic black-box verification and TLA+ trace conformance
harness for backend services. Runs data-only YAML reproduction specs (`init`,
`validate`, `run`, `pair`, `mutant`, `suite`, `replay`, `down`), checks observed
runtime states against TLA+ specifications via the embedded `anabasis-everystate`
engine, computes suite-level TLA+ action coverage with minimal witnesses, and
produces redacted evidence and self-contained offline dual-track replays.

The TLA+ model checker (`anabasis-everystate`) is compiled directly into the
`anabasis` binary: no separate `everystate` or JVM install is needed.

See [`docs/v2-contract.md`](https://github.com/IsraelAraujo70/anabasis/blob/main/docs/v2-contract.md)
in the [repository](https://github.com/IsraelAraujo70/anabasis) for the complete
v2 contract (`anabasis.yaml`, reproduction YAML schema, `formal:` projections,
and CLI exit codes). Anabasis v1.x is preserved at git tag `v1.2.0` and branch
`legacy/v1`.

MIT licensed.
