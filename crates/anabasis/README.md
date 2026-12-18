# anabasis

Declarative black-box verification and TLA+ trace conformance harness for
backend services. Runs data-only YAML reproduction specs (`run`, `pair`,
`mutant`, `suite`, `replay`, `down`), checks observed runtime states against
TLA+ specifications via the embedded `anabasis-everystate` engine, and produces
redacted evidence and self-contained offline replays.

The TLA+ model checker (`anabasis-everystate`) is built into the `anabasis`
binary: no separate `everystate` or JVM install is needed.

See `docs/v2-contract.md` in the
[repository](https://github.com/IsraelAraujo70/anabasis) for the full v2
contract (`anabasis.yaml`, reproduction YAML schema, `formal:` projections, and
CLI exit codes).

MIT licensed.
