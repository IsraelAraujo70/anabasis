# Migrating from v2 to v3

v2 could say that a service conforms when it does something the model forbids.
Most of the changes below close those cases, so expect some specs that passed to
fail: each failure is a step nobody observed, or a bug. The rest is a smaller
command line.

`version: 2` in `anabasis.yaml` stays as it is. So do the exit codes and the
names of the fields in `suite.json`, `mutant_suite.json` and `explore.json`. What was
added is listed at the end.

Suggested order:

1. Rename the [commands](#commands) in scripts and CI.
2. Run `anabasis validate <specs>`. It starts nothing, and finds most of what has
   to change in the specs.
3. Run `anabasis check` on each model, for what the [engine](#models-the-checker-refuses) now refuses.
4. Convert the [action maps](#action-maps-calls-internal-simulated).
5. Run the specs, and read each new failure before you change anything.

The old and new snippets of this guide are run by
`crates/anabasis/tests/docs.rs`.

## Commands

A removed command exits with `3` and prints the command to run instead, with the
arguments it was given. Nothing runs.

| v2 | v3 |
|---|---|
| `anabasis setup --agents both --mcp` | `anabasis init --agents both --mcp` |
| `anabasis suite specs --parallel 2 --out out` | `anabasis run specs --parallel 2 --out out` |
| `anabasis mutant-suite specs --mutants mutants --min-score 80` | `anabasis mutant specs --mutant mutants --min-score 80` |

The error:

```text
anabasis: 'suite' was removed in v3: `run` takes a spec or a folder of specs. Run:

    anabasis run specs --parallel 2 --out out
```

- `run <file>` and `mutant <file> --mutant <patch>` work as before. With a folder
  they do what `suite` and `mutant-suite` did, with the same exit codes and the
  same `suite.json` and `mutant_suite.json`.
- `init` now does what `setup` did: it looks at the repository, and also writes
  the agent skill and a line in `.gitignore`. For the old `init`, use
  `--agents none`. Its JSON is the one of `setup`: `config` is now `config_path`,
  and `example_spec` is now `spec_path`.
- Run `anabasis init --agents <target> --force` to replace an old `SKILL.md`,
  which teaches the old commands. `--force` also rewrites `anabasis.yaml`, so
  keep yours, or delete the old `SKILL.md` and run it without `--force`.

### GitHub Action

`command: suite` is now `command: run`, which is also the default, and
`command: mutant-suite` is now `command: mutant`, with `--mutant` instead of
`--mutants` in `args`. The old names fail the step with exit code `3` and an
annotation that says this. The outputs are the same.

### MCP

`anabasis mcp` and the entry in `.mcp.json` do not change. The server now has six
tools: `anabasis_check`, `anabasis_explore`, `anabasis_validate`,
`anabasis_run`, `anabasis_pair` and `anabasis_down`. A removed tool answers with
the error `-32602` and what to use:

| Removed tool | Use |
|---|---|
| `anabasis_suite` | the tool `anabasis_run`, with the folder in `spec` instead of `dir` |
| `anabasis_setup` | `anabasis init` in a shell |
| `anabasis_doctor`, `anabasis_synthesize`, `anabasis_pr_proof` | the command of the same name, in a shell |
| `anabasis_mutant`, `anabasis_mutant_suite` | `anabasis mutant` in a shell |

## Every step has to be observed

v2 let the checker insert up to 4 steps that nobody saw before each observation.
A refund of a payment that nobody approved passed, because the checker assumed
the approval. `formal.hidden` is now `0`.

A spec that skips a step of the model:

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit, params: [t1] }
  - type: http
    name: approve
    service: wallet
    method: POST
    path: /tx/approve
    body: { tx: t1 }
    expect: { status: 200 }
  - type: http
    name: refund
    service: wallet
    method: POST
    path: /tx/refund
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: Refund, params: [t1] }
```

now fails (exit `1`):

```text
formal mismatch: Refund cannot happen here
```

Observe the step that was skipped:

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit, params: [t1] }
  - type: http
    name: approve
    service: wallet
    method: POST
    path: /tx/approve
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: Approve, params: [t1] }
  - type: http
    name: refund
    service: wallet
    method: POST
    path: /tx/refund
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: Refund, params: [t1] }
```

If the action is internal, and no request, job or webhook shows it, name it:
`hidden: 1` and `hidden_actions: [ReadBalance]` in `formal`. If neither is true,
the service did something the model forbids. That is a bug.

## An observation without an action is not a step

In v2, `observe: {}` matched a step of any action. A request that was refused, or that
only renamed something, could stand for a payment that nobody saw.

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit, params: [t1] }
  - type: http
    name: approve
    service: wallet
    method: POST
    path: /tx/approve
    body: { tx: t1 }
    expect: { status: 200 }
    observe: {}
```

It now says that nothing happened in the step, and the run fails (exit `1`):

```text
Approve(t1) would explain them. If that is what this step does, write it in observe.action.
```

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit, params: [t1] }
  - type: http
    name: approve
    service: wallet
    method: POST
    path: /tx/approve
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: Approve, params: [t1] }
```

If the action is internal, list it in `hidden_actions`. If the step does nothing,
keep `observe: {}`: a failure in a later step then says which action was never
observed. With `stutter: false`, which asks for something to happen, `validate`
refuses such an observation when `hidden_actions` is empty.

## A read has to show the action it names

In a spec that reads only the balance:

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit, params: [t1] }
  - type: http
    name: approve
    service: wallet
    method: POST
    path: /tx/approve
    body: { tx: t1 }
    expect: { status: 200 }
  - type: http
    name: look
    service: wallet
    method: GET
    path: /state
    expect: { status: 200 }
    observe: { action: Approve, params: [t1] }
```

the balance does not change with the approval, so nothing shows it. There is no
verdict (exit `2`):

```text
step 'look' only reads, and names Approve(t1), but nothing it reads shows that Approve(t1) happened
```

Read a value that the action changes:

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit, params: [t1] }
  - type: http
    name: approve
    service: wallet
    method: POST
    path: /tx/approve
    body: { tx: t1 }
    expect: { status: 200 }
  - type: http
    name: look
    service: wallet
    method: GET
    path: /state
    expect: { status: 200 }
    observe:
      action: Approve
      params: [t1]
      state: { status: { t1: { from: step.status.t1 }, "...": 0 } }
```

Or list the action in `hidden_actions`, if it is internal, or name it on the request
that asks for it.

## The answer says whether the action happened

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: { one_of: [200, 409] } }
    observe: { action: OpenAndDebit, params: [t1] }
```

A `409` counted as an opening. `validate` and `run` refuse it (exit `3`):

```text
expect accepts a 2xx and another status, and observe.action says that OpenAndDebit happened whatever the answer
```

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: { one_of: [200, 409] } }
    observe: { burst: [{ action: OpenAndDebit, params: [t1] }] }
```

An `expect` with only one kind of answer stays as it is, also when it is a `4xx` that
the model has a step for.

## An action says all of its parameters

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit }
```

The checker took the transaction that fit. `validate` refuses it (exit `3`):

```text
step 'open': OpenAndDebit has the params (t), and this gives none
```

```yaml
  - type: http
    name: open
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit, params: [t1] }
```

When the test cannot know which one it was, such as the winner of a race, a probe
says it: `params: [{ from: probe.race.winner }]`.

## A spec has to read something

A `formal` in which no observation takes a value from a probe or from an answer:

```yaml
formal:
  spec: WalletLedger.tla
  cfg: WalletLedger.cfg
```

is refused by `validate` and `run` (exit `3`), as any service would pass:

```text
nothing reads the state of the service after 'open'
```

```yaml
formal:
  spec: WalletLedger.tla
  cfg: WalletLedger.cfg
  probes:
    wallet_state: { type: http, service: wallet, method: GET, path: /state }
  observe_defaults:
    probes: [wallet_state]
    state: { available: { from: probe.wallet_state.available, as: int } }
  initial: {}
```

## `hidden` above 0 needs `hidden_actions`

```yaml
formal:
  default_hidden: 4
```

`validate` and `run` refuse the specs (exit `3`):

```text
formal.default_hidden in anabasis.yaml is 4, but formal.hidden_actions is missing
```

Take it out of `anabasis.yaml`, and let each spec that has an internal action
say so:

```yaml
formal:
  default_hidden: 0
```

## `Next` cannot be a hidden action

A step written inside `Next`, without a name of its own, is reported as `Next`.
To list it would allow every step.

```tla
Next == \/ Reserve
        \/ (held = 1 /\ held' = 0)
```

With `hidden_actions: [Next]`, `validate` answers (exit `3`):

```text
formal.hidden_actions ('internal' in an action map): 'Next' stands for every step of the model without a name of its own
```

Give the step a name, and list it with `hidden_actions: [Release]`:

```tla
Release == held = 1 /\ held' = 0

Next == \/ Reserve
        \/ Release
```

## The name of a group cannot be a hidden action

An operator that puts actions together is not one of them. Some of its steps may
be reported by its name: those written in place, and those under an `\E` over a set
that depends on the state.

```tla
Drop == held > 0 /\ held' = held - 1
System == \/ \E i \in 1..held : Drop
          \/ (held = 1 /\ held' = 5)
Next == \/ Reserve
        \/ System
```

With `hidden_actions: [System]`, `validate` answers (exit `3`):

```text
formal.hidden_actions ('internal' in an action map): 'System' groups actions: Drop, steps without a name (line 8)
```

Give each one an operator, with the `\E` inside, and list the internal ones, here
with `hidden_actions: [AnyDrop]`:

```tla
Drop == held > 0 /\ held' = held - 1
AnyDrop == \E i \in 1..held : Drop
Refill == held = 1 /\ held' = 5
System == AnyDrop \/ Refill
Next == \/ Reserve
        \/ System
```

Section 5.1 of the [contract](contract.md) has the whole rule.

## Concurrent requests say what each one does

```yaml
  - type: http_concurrent
    name: open twice
    requests:
      - { service: wallet, method: POST, path: /tx/open, body: { tx: t1 } }
      - { service: wallet, method: POST, path: /tx/open, body: { tx: t1 } }
    expect: { status: { one_of: [200, 409] } }
    observe: { action: OpenAndDebit, params: [t1] }
```

`validate` and `run` refuse it (exit `3`), and show the lines to write:

```text
observe on an http_concurrent step needs burst, with one entry per request
```

```yaml
  - type: http_concurrent
    name: open twice
    requests:
      - { service: wallet, method: POST, path: /tx/open, body: { tx: t1 } }
      - { service: wallet, method: POST, path: /tx/open, body: { tx: t1 } }
    expect: { status: { one_of: [200, 409] } }
    observe:
      burst:
        - { action: OpenAndDebit, params: [t1] }
        - { action: OpenAndDebit, params: [t1] }
```

Write `null` for a request that is no action of the model, such as a read.

Each answer is now held to its action: a `2xx` means that the action happened,
and a refusal that it did not. Two `200`s with one effect passed in v2 and are now
a mismatch: `request 2 answered 200, but its action ... did not take effect`. If
the service may rightly answer `2xx` without the effect (an idempotent replay, a
`202` sent before the work), say it in that entry with `effect_optional: true`.

## `explore` also asks for what the model forbids

Between the steps of a walk, `explore` calls actions that the model does not
allow in that state. The service has to refuse, and nothing may change. A walk
that was green can now find a missing guard, which it reports with the state and
the condition that is false there.

Two cases are not bugs, and go in the action map:

- the model forbids the action only to stay small, such as a counter with a
  maximum: `try_forbidden: false`;
- the service refuses with something else than a `4xx`: `refused: [409, 5xx]`.

## Action maps: calls, internal, simulated

A map had one list, `actions`, and an action that only read the database counted
as covered. Now each action goes in the section that says who does it.

```yaml
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: open-{{param.0}}
        service: wallet
        method: POST
        path: /tx/open
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe: { action: OpenAndDebit, params: ["{{param.0}}"] }
```

Any command that reads the map refuses it (exit `3`), and says in which section
each action goes, guessing by its steps:

```text
this action map has the format of anabasis v2 ('actions')
```

```yaml
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect: 200
```

- Leave out `observe.action` and `observe.params`. The map writes them.
- `calls`: the test asks the service. `internal`: the service does it by itself,
  with the read that shows it, if there is one. `simulated`: the test does it, in
  place of a provider, a person or the clock.
- An action whose steps only read is refused under `calls`. It goes in `internal`,
  with that read.
- `formal.hidden_actions` of a map is now the list under `internal`.
- A refusal needs a reason in the model. When an `internal` action may have
  disabled a call, `explore` accepts the refusal only if the state it reads next
  fits that. If the service rightly refuses for a reason the model does not have,
  add it to the model.
- Every error in the map is reported at once, before a service starts, so an old
  mistake in an action that no walk reached now stops `explore`.
- A map no longer has an `Init` action, and a name that the model does not have is
  refused.
- The steps can still be written in full, under `steps`. The short form above is
  optional. See [section 5.4 of the contract](contract.md#54-action-maps).

## A call that accepts a 4xx says what it means

```yaml
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect: [200, 409]
```

The map is refused when it is loaded (exit `3`):

```text
expect accepts a success and 409, and 409 can mean two things
```

In `refused`, list the statuses after which the action did not happen:

```yaml
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect: [200, 409]
    refused: [409]
```

A status that the model has a step for, such as a `422` for a withdrawal it records
as rejected, stays out of `refused`: `expect: [201, 422]` with `refused: [409]`.

## Coverage counts only what the service did

The percentage goes down in most projects, with no change in the tests. An action
is covered when the service was seen doing it. What the checker assumed is in
`inferred_actions`, and what the test did in place of a third party is in
`simulated_actions`. Both stay in `uncovered_actions`.

There is no error, except in `pr-proof --baseline-suite --no-formal-regression`,
which sees a regression if the baseline was made with v2. Make the baseline again
with v3.

## A failure that passes on the second try is `Flaky`

A folder run repeats what did not pass. In v2, a `setup` step that got a `5xx`, or
a request that took the service down, and then passed, was `Pass` with a warning.
It is now `Flaky`, with exit `1`: it is a bug that showed once.

Every `run` that did not pass has a `cause`: `product`, `environment`, `spec` or
`limit`. An `environment` cause keeps the old rule. To see what happened, open the
evidence of the first attempt.

## Models the checker refuses

The checker inside anabasis went from everystate 0.4.6 to 0.4.13. It now refuses
what TLC refuses (exit `3`).

A name used before its definition:

```tla
Next == Step
Step == n < 3 /\ n' = n + 1
```

```text
Unknown operator: `Step'.
```

```tla
Step == n < 3 /\ n' = n + 1
Next == Step
```

| Also refused | Error | What to do |
|---|---|---|
| An operator that calls itself | ``Unknown operator: `Sum'.`` | Declare it first: `RECURSIVE Sum(_)` |
| A keyword twice in the `.cfg` | `The keyword NEXT appeared twice.` | Keep one |
| A `.cfg` without `INIT` and `NEXT`, or `SPECIFICATION` | `did not specify the initial state predicate` | Add them |
| An `ALIAS` the model does not define | `The alias ... is not defined in the specification.` | Define it, or take it out |

Two verdicts can also change:

- 0.4.6 could skip states that hold sets, sequences or functions of integers. A
  model that passed may now have a real violation.
- A run that breaks an action property of the configuration (`PROPERTY [][A]_v`)
  no longer conforms. It is reported with the name of the property.

## `pr-proof` says what it is

It works as before and is frozen, with no further development planned. Its texts
no longer call it a proof or tamper-evident, because it is a hash and not a
signature. If a script looks for the text `manifest tamper detected`, it is now
`file changed since the bundle was built`. The JSON fields are the same.

## New fields in the reports

Readers that refuse unknown fields have to accept them.

| File | New |
|---|---|
| the output of `run` on a file | `cause`, `phases`, `warning`, `reused_environment`, `interleave`; `inferred_actions` and `simulated_actions` in `formal` |
| `suite.json` | `cause` and `phases` in each item; `causes`, `phase_totals`; `inferred_actions` and `simulated_actions` for each model |
| `explore.json` | `forbidden_calls`, `interleave`, `gaps`, `simulated_actions` |
| `pr-proof.json` | `suite.causes`, and `inferred_actions` and `simulated_actions` for each model |

In the Rust library, `setup` is now `init` (`init_project`, `InitOptions`,
`InitSummary`), `run_mutant` takes an output directory, and the result structs
have the fields above.
