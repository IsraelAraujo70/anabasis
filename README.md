<img src="assets/icon.svg" width="64" height="64" alt="">

# anabasis

**Say what your backend does and what must never happen. anabasis tries every order of events, and then holds the running service to it.**

For teams whose backend has a flow that must not go wrong: money, stock,
bookings, permissions. Races, missing guards and duplicated effects seldom show
up in tests written one request at a time. The service can be in any language:
anabasis talks to it over HTTP, and to its database, cache and queues. It is one
binary, with the model checker inside.

This is a flow file, in TypeScript. It is read and never run, so your service
does not have to be in TypeScript:

<!-- The same as examples/python-wallet/anabasis/flows/double-click.ts, which crates/anabasis/tests/docs.rs checks. -->
```ts
import { type Each, expect, flow, GET, many, mutant, never, one, POST, readFrom, refused, regression, service, swap, together } from 'anabasis'

// What there is, and how it starts.
const wallet = one('Wallet', { available: 10 })
const txs = many('Tx', ['t1', 't2'], { status: ['NONE', 'PROCESSING'], debits: 0 })
const isNew = (tx: Each<typeof txs>) => tx.status === 'NONE'

// What a request does.
const open = flow('open', txs, async (tx) => {
  await POST('/tx/open', { tx })
  if (!isNew(tx) || wallet.available < 4) return refused()
  wallet.available -= 4
  tx.status = 'PROCESSING'
  tx.debits += 1
})

// What must never happen, and a defect that this rule has to catch.
never('debited twice', () => txs.some((tx) => tx.debits > 1))
mutant('does not look at whether it is new', 'debited twice', swap(isNew, () => true))

// A path to make against the service.
regression('a double click debits once', async () => {
  await together(open('t1'), open('t1'))
  expect(wallet.available).toBe(6)
})

// Where to read these fields in the service.
service('wallet')
readFrom(wallet, GET('/state'))
readFrom(txs, GET('/state'), '{field}.{id}')
```

Try it on the wallet of [`examples/python-wallet`](examples/python-wallet), a service in
one Python file, with a second configuration that starts it with a race. You
need Python 3 and Node.js.

```sh
npm install -g anabasis
git clone --depth 1 https://github.com/IsraelAraujo70/anabasis
cd anabasis/examples/python-wallet
```

<!-- Every command of the blocks marked "quickstart" is run by crates/anabasis/tests/docs.rs, with the exit code it shows. -->
<!-- quickstart -->
```sh
# The design: every order of the requests, and whether the rule catches the defect.
anabasis check anabasis/flows/double-click.ts

# The service: the same double click, for real. With the race, it debits twice.
anabasis run anabasis/flows/double-click.ts
anabasis --config anabasis-buggy.yaml run anabasis/flows/double-click.ts      # exit 1
```

The last one says what happened, with the line of the file:

```
✗ a double click debits once — FAILED  (anabasis/flows/double-click.ts:22)
    anabasis/flows/double-click.ts:23  await together(open('t1'), open('t1'))
    never 'debited twice' (anabasis/flows/double-click.ts:18) happened
      txs[t1].debits = 2  ← GET /state → debits.t1
```

Flow files are **experimental**: the format may change in any version. They also
have providers, webhooks, queues with retries, time and crashes. See
[a longer one](examples/python-wallet/anabasis/flows/wallet.ts) and the
[contract](docs/contract.md#641-flow-files-ts-experimental).

## With TLA+ and YAML

The stable way, and the one with `explore`, which walks the model against the
service by itself, and with `pair`, `mutant` and suites.

1. **Write the model** of one flow, in TLA+, with the things that must never
   happen as invariants.
2. **`check`** walks every state of the model. Most design mistakes show up here,
   before there is a service to run.
3. **Tie the model to the service** in an action map: for each action, the
   request that does it, or the read that shows that it happened.
4. **`explore`** walks the model against the running service. It sends requests at
   the same time, asks for what the model forbids, and compares the state after
   each step.
5. **What it finds becomes a regression**: a small YAML spec that `run` repeats
   on your machine and in CI, without the model walk.

In the same folder:

<!-- quickstart -->
```sh
# The model holds. The same model without the balance guard is caught, step by step.
anabasis check WalletLedger.tla
anabasis check WalletLedgerNoGuard.tla                                       # exit 1

# Walk the model against the service with the race. It finds a debit made twice.
anabasis --config anabasis-buggy.yaml explore --spec WalletLedger.tla --map action-map.yaml --out found   # exit 1

# What it found is a spec. It fails on the service with the race, and passes on the right one.
anabasis --config anabasis-buggy.yaml run found/repro-1.yaml                 # exit 1
anabasis run found/repro-1.yaml

# Keep it with the other specs, and run them all.
cp found/repro-1.yaml specs/
anabasis run specs --out report
```

Open `found/repro-1-replay.html` to see each request beside the state of the
model.

## In your repository

`anabasis init` looks at the repository and writes `anabasis.yaml`, a first spec
and a skill that teaches the cycle to coding agents. `--mcp` also adds the MCP
server to `.mcp.json`.

An action map says who does each action of the model:

```yaml
base: specs/withdrawal.yaml    # takes `requires` and `formal` from this spec

calls:                         # the test asks the service
  Open: { POST: "api/withdrawals", body: { amount: 1 }, expect: 201 }

internal:                      # the service does it by itself; the read shows it
  - Settle: { sql: "SELECT status FROM withdrawal", expect: [{ path: 0.status, equals: SETTLED }] }

simulated:                     # the test does it, in place of a provider, a person or the clock
  BankPays: { sql_write: "UPDATE bank_transfer SET paid = true" }
```

Also useful:

- `anabasis pair <spec> --before <ref> --after <ref>` shows that a spec fails on
  the commit with the bug and passes on the fix. `anabasis mutant` does it with a
  patch that plants the bug.
- `anabasis compare <run> <run>` holds two targets to each other after the same specs ran on both, such as
  an old system and the one that takes its place: every answer and every row.
- `explore --interleave <N>` controls the order of concurrent requests in
  the database instead of leaving it to chance. See [`examples/pg-race`](examples/pg-race).
- **Postgres or MySQL** (5.7 and 8.0): a clean database for each run, fixtures, and the rows in any step.
  [`examples/mysql-rental`](examples/mysql-rental) has an old MySQL schema, with zero dates and
  MyISAM.
- `explore --swarm` makes each walk turn on a random half of the actions, `explore --budget-min <M>`
  starts no walk after a deadline, `explore --allow-unanswered <N|P%>` accepts a few walks without
  an answer (by default one is enough for exit `2`), and `explore --dry-run` prints what the walks reach without a service.
- **Big projects in TypeScript.** A flow or a file of tests may import files of the project
  (`import { rows } from './model'`), flows may be in folders (`flows/order/index.ts`), tests in
  folders (`tests/billing/refund.ts`), and `covers('src/orders', 'libs/billing')` says which paths a file
  covers, for the CI: `anabasis validate --covers anabasis/flows` lists them. See
  [6.4.1](docs/contract.md#641-flow-files-ts-experimental).
- `anabasis check --manifest checks.yaml` runs many models with what each must
  find, so that a model that stopped catching its bug fails.

`anabasis --help` lists every command. The [contract](docs/contract.md) has the
whole configuration, the spec format and the commands, including isolation by git
worktree and one database per run.

## In CI

```yaml
- uses: actions/checkout@v7
- uses: actions/setup-node@v7
  with: { node-version: 24 }
- uses: IsraelAraujo70/anabasis@v6.1.0
  with: { command: check, target: checks.yaml }
- uses: IsraelAraujo70/anabasis@v6.1.0
  with: { command: run, target: specs }
```

The Action writes the report to the job summary and uploads the replays. Exit
codes are the same everywhere: `0` as expected, `1` the service or the model is
wrong, `2` no answer (environment or limit), also for a part of an `explore`, `3` invalid input, and `4` (only
`explore --require`) no bug but a required action was never seen done. `2` and `4` are never a
pass, and every `run` that did not pass says whose fault it is (`cause`).

## What a green does not prove

- **`check` is about the model**, with the constants you gave it. Two
  transactions that hold say nothing about a third, and nothing about the code.
- **`run` and `explore` are about the runs they made.** They are tests: other
  values and other orders were not tried. `explore` is not exhaustive. Read
  `gaps` in `explore.json` before trusting an `explore` with no bugs: it lists
  each action that no walk showed the service doing, and why. A map can pass
  green without ever running its main action. `explore --require <ACTION>` turns
  that into a gate: it exits `4`, not `0`, when a required action was never seen
  done by the service.
- **Only what you read is compared.** A wrong value in a column that no probe
  reads is not seen, and a variable of the model that no `observe` reads may have
  any value the model allows.
- **The spec is believed about the test**: that a request asks for the action
  written next to it, and that `effect_optional` and `refused` describe the API.
- **What you list as unobserved is assumed.** The checker may insert an action
  listed in `internal` (`formal.hidden_actions` in a spec) wherever it makes the
  trace fit. An action that is there by mistake hides a bug.
- **Coverage has three kinds.** Covered: the service was seen doing it.
  `inferred_actions`: the checker assumed it. `simulated_actions`: the test did
  it. Only the first counts in the percentage.
- **Races are controlled only in Postgres and MySQL**, with `interleave`. In memory,
  in Redis or in queues, a race shows up by chance. When
  `interleave` could not control the order, the result is exit `2`. A green that
  did not switch at every command of the requests says how many it tried (`only 5
  of 54 single switches`), because a request of dozens of commands needs a large
  `schedules` or another `seed`.
- **`interleave` is slow.** Each order is a clean run, with the services started
  again: 20 orders of a service that takes 10 s to start are more than 3 minutes.
  With `lifecycle.reuse_environment` the orders share the services, when these
  send the same commands to the database as new ones do.

## Frozen

These work as they are, with no further development planned: the `chaos` and
`clock` steps, and `pr-proof`. `pr-proof` puts the reports of a pull request in
one summary with the SHA-256 of each file. It is a hash, not a signature:
`--verify` says that the files have not changed since the summary was built, not
who built it or that the results are true. Whoever edits a `suite.json` and
builds it again gets `VERIFIED`.

## Install

```sh
npm install -D anabasis                 # prebuilt for Linux, macOS and Windows
cargo install anabasis --locked         # from source, Rust 1.98 or later
```

Binaries are also in the [releases](https://github.com/IsraelAraujo70/anabasis/releases).

Coming from v2? See [migrating to v3](docs/migrating-to-v3.md). The v1 extractor
for NestJS and Prisma is another product, kept at the tag
[`v1.2.0`](https://github.com/IsraelAraujo70/anabasis/tree/v1.2.0).

To work on anabasis itself, see [CONTRIBUTING.md](CONTRIBUTING.md).

## License

MIT. `anabasis` includes a vendored copy of [everystate](https://github.com/mattzcarey/everystate) by Matt Carey (MIT license, copyright (c) 2026 Matt Carey; see [`crates/everystate/UPSTREAM.md`](crates/everystate/UPSTREAM.md) and [`NOTICE`](NOTICE)).
