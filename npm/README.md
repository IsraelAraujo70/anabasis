# anabasis

Check a TLA+ model of your backend, hold the running service to it, and keep what
breaks as a YAML regression.

A TLA+ model lists what your backend may do, in any order. `anabasis check` walks
every state of the model. `anabasis explore` walks the model against the running
service, with concurrent requests and calls the model forbids, and writes each
difference as a small YAML spec. `anabasis run` repeats those specs as
regressions, on your machine and in CI. The service can be in any language, and
the TLA+ checker is inside the binary: there is no Java to install.

A flow can also be written in TypeScript instead of TLA+ (experimental): `anabasis check` and
`anabasis run` take `anabasis/flows/<flow>.ts`, and `import ... from 'anabasis'` gives its types to the editor.
A plain test of an API, without a model, goes in `anabasis/tests/<name>.ts` (experimental): it imports `test`.

```sh
npm install -D anabasis
npx anabasis init                                # anabasis.yaml, a first spec, a skill for coding agents
npx anabasis check formal/Model.tla              # is the model right?
npx anabasis explore --spec formal/Model.tla --map action-map.yaml --out found
npx anabasis run specs --out report              # every spec of the folder
```

This package holds a launcher. The binary comes in the optional dependency
for your platform (`@israelaraujo70/anabasis-linux-x64`, `-linux-arm64`,
`-darwin-x64`, `-darwin-arm64` or `-win32-x64`), so do not install with
`--omit=optional`. `ANABASIS_BINARY` overrides the binary. The TLA+ engine is
built into it: a vendored copy of
[everystate](https://github.com/mattzcarey/everystate) (MIT, copyright (c)
2026 Matt Carey; see `NOTICE`).

A quickstart you can run, the limits of a green result, the GitHub Action and the
guide to migrate from v2 are in the
[repository](https://github.com/IsraelAraujo70/anabasis).

MIT licensed.
