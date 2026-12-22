# anabasis

Check a TLA+ model of your backend, hold the running service to it, and keep what
breaks as a YAML regression.

A TLA+ model lists what your backend may do, in any order. `anabasis check` walks
every state of the model. `anabasis explore` walks the model against the running
service, with concurrent requests and calls the model forbids, and writes each
difference as a small YAML spec. `anabasis run` repeats those specs as
regressions, on your machine and in CI. The service can be in any language, and
the TLA+ checker is inside the binary: there is no Java to install.

```sh
cargo install anabasis --locked
anabasis init                                # anabasis.yaml, a first spec, a skill for coding agents
anabasis check formal/Model.tla              # is the model right?
anabasis explore --spec formal/Model.tla --map action-map.yaml --out found
anabasis run specs --out report              # every spec of the folder
```

The [repository](https://github.com/IsraelAraujo70/anabasis) has a quickstart you
can run and the limits of a green result. The
[contract](https://github.com/IsraelAraujo70/anabasis/blob/main/docs/contract.md)
has the configuration, the spec format and the commands. Coming from v2, see
[migrating to v3](https://github.com/IsraelAraujo70/anabasis/blob/main/docs/migrating-to-v3.md).

MIT licensed.
