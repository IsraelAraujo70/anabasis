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
anabasis run specs --out .anabasis/suite             # reuse_environment: true (as committed)
cat .anabasis/starts.log                              # one line: the service started once
sed -i 's/reuse_environment: true/reuse_environment: false/' anabasis.yaml
anabasis run specs --out .anabasis/suite-cold         # five starts, five times the startup
```

`up` also starts a tiny message broker (`service/queue.mjs`), to show the two hooks that put one back
to clean. `reset` throws it away, right before `up` starts another. A kept service is still connected
to it and `up` does not run, so `reset_reused` empties it instead. With `reset` alone the service
would stay healthy with no broker, and `GET /push/<message>` would never be consumed.

Measured on one machine (debug build, 3 s boot):

| | wall time | `startup_ms` | `teardown_ms` | `steps_ms` | service starts |
|---|---:|---:|---:|---:|---:|
| `reuse_environment: false` | 16.7 s | 16 002 | 685 | 30 | 5 |
| `reuse_environment: true` | 3.4 s | 3 203 | 56 | 28 | 1 |

Reuse does not reset memory inside the service: `GET /hits` counts across specs. A spec that needs
a pristine process sets `requires.fresh_environment: true`. A spec that fails on a reused
environment is repeated on a new one as its second attempt; if it then passes, the result is
`Flaky` (exit 1), never `Pass`, and the summary says the cause is either intermittent behavior or
state another spec left in the service (the remedy for the latter is `requires.fresh_environment`).
`GET /coin` and `GET /crash-once` (used by the tests) fail on the first call ever and work after
that, like an intermittent product bug: the result is `Flaky` with reuse on or off.
