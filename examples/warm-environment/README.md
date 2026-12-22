# warm-environment

A service that takes 3 seconds to boot (like a real backend loading config and warming caches)
and five independent specs. It shows two things:

1. **Time per phase.** `suite.json` splits every spec's time into `teardown_ms`, `database_ms`,
   `startup_ms`, `steps_ms`, `probes_ms` and `formal_ms`, so it is obvious that the specs here
   spend their time starting the service, not testing it.
2. **`lifecycle.reuse_environment`.** With it on, the service starts once and the five specs run on
   it. Each still sees clean service logs: every spec leaves a marker in the log and asserts that
   no other spec's marker is there.

```sh
cd examples/warm-environment
anabasis suite specs --out .anabasis/suite           # reuse_environment: true (as committed)
cat .anabasis/starts.log                              # one line: the service started once
sed -i 's/reuse_environment: true/reuse_environment: false/' anabasis.yaml
anabasis suite specs --out .anabasis/suite-cold       # five starts, five times the startup
```

Measured on one machine (debug build, 3 s boot):

| | wall time | `startup_ms` | `teardown_ms` | `steps_ms` | service starts |
|---|---:|---:|---:|---:|---:|
| `reuse_environment: false` | 16.7 s | 16 002 | 685 | 30 | 5 |
| `reuse_environment: true` | 3.4 s | 3 203 | 56 | 28 | 1 |

Reuse does not reset memory inside the service: `GET /hits` counts across specs. A spec that needs
a pristine process sets `requires.fresh_environment: true`; a spec that only fails because the
process was reused is repeated on a new environment and the second result stands, with a
`warning` saying so.
