# Out-of-model fixture (soundness assumption H2)

This fixture documents adversarial metaprogramming patterns that are explicitly
**outside** anabasis's soundness model under contract assumption **H2**
(see `README.md` and `docs/model.md`):

- Monkey-patching an external client obtained through `[trust]` via dynamic
  key walks (`Object.keys` / `Object.values`), `Map` aliasing, or `Proxy` traps
  to smuggle database writes into a trusted third-party client call.

anabasis targets honest developers writing idiomatic TypeScript: trusted
external clients are modeled as `Value::Unknown` (while visible DI
contradictions fail with a configuration error and callbacks touching the
database still emit havoc + `uncovered`).
