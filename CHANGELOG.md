# Changelog

What changed in anabasis, newest first, grouped by milestone, with its pull
request. The contract is in [`docs/contract.md`](docs/contract.md); historical v0/v1 docs
(`formats.md`, `ir.md`, `model.md`, etc.) are archived on branch
[`legacy/v1`](https://github.com/IsraelAraujo70/anabasis/tree/legacy/v1) and
tag [`v1.2.0`](https://github.com/IsraelAraujo70/anabasis/tree/v1.2.0).

## Unreleased

**Fixed**

- **`explore` does not take the right refusal of a burst of three requests for a bug.** It expects every request of a burst to work when the model allows them in any order, and it only looked at two of the six orders. With money for one debit, "debit t1, reverse t2, debit t3" works in that order and in the opposite one, and the service has to refuse a debit when both come before the reversal. Every order is looked at now, and such a burst accepts a refusal.

## 4.0.0 - 2026-12-25

Two things. A flow can now be written in **TypeScript** instead of TLA+: one file says what the
backend does and what must never happen, `check` tries every order of events, and `run` makes its
scenarios against the service. It is **experimental**, and nobody has to use it. And a command that
**did not find an answer** is not green any more, which is why this is a major version.

**What may turn red when you update.** Specs, action maps, `anabasis.yaml` and commands work as they are.
Three commands that ended with `0` may now end with `2`, which means "nobody knows":

| Command | When | What to do |
|---|---|---|
| `explore` | A walk gave no answer: a limit, the environment | See `unanswered` in `explore.md`, which says why and what helps. To accept a few, `--allow-unanswered 5%` |
| `explore` | It could not ask for something that the model forbids | See `forbidden_skipped` in `explore.md`. If that call need not be asked, write `try_forbidden: false` on it in the action map |
| `synthesize` | It stopped at `--max-states` or `--max-depth` before the end | Raise them. `--mode counterexample` did not respect them and now does |
| `pr-proof --explore` | Its `explore.json` has walks without an answer | The same as for `explore`, and make the report again |

A formal check that ended in `limit` may now have an answer, and that answer may be a `mismatch`: a bug that was there and was not seen.

`clock`, `sqs`, `dynamodb` and the `aws` configuration did not change.

**Changed (breaking)**

- **`explore` exits `2`, not `0`, when a walk gave no answer and no bug was found.** It was `2` only when nothing passed, so an exploration in which the checker gave up on half of the walks was green. If a job turns red, `unanswered` in `explore.json` and a table in `explore.md` say how many walks, the cause (`limit`, `environment`, `spec` or `product`), the reason and what to do. `--allow-unanswered <N|P%>` (MCP: `allow_unanswered`) accepts a few, such as `1` or `5%`; the reports still say how many there were. It never accepts a walk with cause `product`, such as one that took the service down. A bug is still `1`, and `2` outranks the `4` of `--require`.
- **`explore` exits `2`, not `0`, when it passed over the forbidden calls of an action and no walk asked for one.** `forbidden_skipped` in `explore.json` and a table in `explore.md` say which and why. `try_forbidden: false` on the call says that it need not be asked.
- **`synthesize` exits `2`, not `0`, when a search stopped at `--max-states` or `--max-depth`** (`budget_exceeded`): not found there does not mean that there is nothing to find.
- `pr-proof --explore` does not take an `explore.json` with walks without an answer as a pass, unless `explore` accepted them.
- Library: `ExploreOptions.allow_unanswered`; `ExploreReport` has `status`, `unanswered`, `allow_unanswered`, `repeated_walks`, `empty_walks` and `forbidden_skipped`.

**Fixed**

- **A trace with many unobserved steps is answered more often, in every command.** When the search with `formal.hidden` steps (16 in an action map) passes `formal.limit`, the checker searches again with fewer. If those explain the trace, it conforms, because the same behavior is allowed with more. If not, it is still `limit`, never a mismatch, and the message says how far it searched. On a wallet that also delivers to three channels unseen, 19 of 25 walks had no answer, and now none, in the same time. The defaults are the same.
- **`explore` asks for what the model forbids also when the service does many things by itself.** With more than 256 states to be in after its internal actions, it made no forbidden call and did not say so: a planted refund without approval was green. It now looks only at the internal actions that can change whether the call is allowed, and when those are too many, makes the call last and lets the checker judge the answer.
- **Internal actions that cannot make a difference do not count toward `formal.limit`.** When the search passes the limit, the ones that change nothing observed, checked or read by another action are left out. The answer is the same as with them, so a bug behind such a limit is now found (`mismatch`), in every command.
- **`explore` makes a walk again, once, when the environment cut it short**, and says so in `repeated_walks`.
- The startup error of an `explore` whose environment never came up is in the reports.
- **`synthesize --mode counterexample` respects `--max-states` and `--max-depth`.** It looked at the whole model whatever they said (8.5 million states with `--max-states 1000`). The defaults, 50,000 states and depth 20, now hold too: a large model whose counterexample is further away needs higher ones, and gets exit `2` until then.

### Flow files (experimental)

What they do not do yet: `explore`, `pair`, `mutant` and `validate` do not take them, `init` does not write
one, and `setup` takes rows and variables but makes no request. The configuration of the project is still `anabasis.yaml`.

**Added**

- **Flow files (experimental): `anabasis check flows/wallet.ts`.** One TypeScript file says what each request does (`flow`), what must never happen (`never`) and the defects that the rules have to catch (`mutant`), in the place of a `.tla`, its `.cfg` files and the entries of a manifest. The binary reads it, without Node, and a violation is told with the lines of the file. What is outside the subset is an error with its line. `checks.yaml` takes both kinds. `explore` does not read these files. Section 6.4.1 of the contract.
- **`anabasis run flows/wallet.ts` makes the scenarios against the service.** Each `scenario` and `regression` sends its requests, the service is read where `readFrom` says (a route, or the tables of Postgres), and `expect`, `until` and every `never` are held to what was read. A failure has the line of the file, what was expected, what was found and the calls. What nothing could read is said, and a scenario of which nothing was read is never green. The two requests of a `together` go through every single switch of their commands when there is a Postgres to order them, and by chance otherwise, which the result says. `flow-run.json` has each sentence with its line, whether it was seen in the service, what was read and where the evidence is. A rule is `held` only when some scenario came close to breaking it. It is `not_tried` when none did, and `not_checked` when it could not be read in one of them, whatever the others say; the output ends with this list. New options `--name`, `--tries` and `--until-s`. An `until` that needs longer says so itself: `await until(() => ..., { within: '90s' })`. Section 6.4.2.
- **A scenario that did not pass keeps the logs of its services** beside its evidence, redacted, and the output says where (`logs` in `flow-run.json`).
- **`run` answers for the providers.** The binary serves `providers/<name>.ts`. `await bank.called()` waits until the service asks, with the call held, and `await bank.answers('refused')` lets it go on, so a test looks at the service in the middle. `fake('bank')` reads how many times each answer was given.
- **An `until` that gives up while a stand-in holds a call says so,** with the call: an instance that takes one message at a time takes no other until it is answered. `mutant`, `pair` and `validate` say that they do not take a flow file, and what to use.
- **`trigger` makes a flow begin that no request starts:** a webhook (`POST(...)`), an operation in the database (`sql('...')`), or a job or message (`command('node', 'job.mjs', '{id}')`). `clock('10 minutes')` moves the `clock` of `anabasis.yaml` by itself. A flow that nothing makes begin is not run, never green, and the output has the line to write.
- **`limits({ states: 40_000_000, memoryMb: 16_000 })`** in the file lets `check` search a large design further than the default of 10,000,000 states and 4096 MB, without a flag in each command.
- **Flows that wait** (`commit`, `until`, `provider`, `oneOf`, `maybe`, `clock`, `webhook`, `someone`, `crashes`, `quiet`, `running`, `atOnce`): at each `await` any other flow may get in, a provider gives any of its answers, and the process may die. A violation says which run took each step and what the provider answered.
- **Queues:** `topic`, `consumer` with `retries` and `onDeadLetter`, `defer`, `lastTry`, `throw`, and `for...of` over the rows of a `many`. `finding` is a mutant for a bug that is known and still open, and `combined` turns several on together.
- **A `scenario` says how it ends**, with `await until(() => ...)` or `expect(...).toBe(...)`, and may say what a provider answers (`await bank.answers('refused')`). An `expect` holds in every order of events that gets to its line, and the order that finds something else is told step by step. An end that the design never gets to is a failure with the line where it stops, and a scenario without an end is a warning. `providers/<name>.ts` says, as data, what stands for a provider.
- **A flow file does not stay green when a guard is taken out.** A mutant that also changes data counts only if the design holds with those data and without the defect. A mutant that changes nothing a flow does is refused. The report warns about a `return refused()` that never happens in any order of events, and about functions and constants that nothing uses.
- **`check --max-memory-mb <MB>`** stops a check that takes more memory than that, with exit `2`. Off by default for a `.tla`, 4096 for a flow file. MCP `anabasis_check` takes `max_memory_mb`.

Library: `tla_check::Check` has `model`, `Limits` and `CheckOptions` have a memory limit, `BudgetKind` has `MaxMemory`, and `Entry.expect` is an `Option`.

## 3.2.0 - 2026-12-25

Suites finish sooner. A run can stay under the rate limit of its services without paying a fixed
delay on every request, and with several workers the specs that wait longest start first. The spec
format and the reports do not change.

**Added**

- **`http_rate_limit: { max, per_ms }`** keeps the requests of a run under the rate limit of the services, per route, and waits only when a route is full. It replaces an `http_delay_ms` that was there for that reason and paid for every request. Off by default. Library: `ProjectConfig.http_rate_limit`.

**Changed**

- With `--parallel` above 1, a suite starts first the specs that may wait longest (`sleep` seconds and `wait_until` timeouts), so that a spec that waits for minutes does not start when the others are about to finish. With `lifecycle.reuse_environment` the environments with most left to wait start first. With one worker the order is the same as before.

## 3.1.0 - 2026-12-24

Nothing in the command line, the spec format or the reports changes for what you already run: every
addition below is off until you ask for it. Three things are new. `explore` can fail a night run
that never saw the actions you require, and spend a time budget. A suite can keep its services
between specs and empty the message broker in its own hook, and `explore` and `interleave` use
that too. And `suite.json` lists the actions no spec covers, the ones whose errors cost more first.

If you use anabasis as a Rust library (the crate), two things break: `group_by_environment` is gone and
`execute_queue_ordered` takes the environment of each spec instead of an order (details under
*Reusing the environment*). The command line does not change.

**Added**

- **`formal.priority_models`:** marks the TLA+ specs whose errors cost more (money leaving, say). The uncovered actions of a marked model rank with their score counted twice in `uncovered_by_risk`, and say so in their `reason`; the model has `priority: true` in `formal_coverage`. Never above an action that cannot be covered now, and with no mark the order is the same. A mark on a spec no search root has is refused by `validate` and `run` (exit `3`). Coverage, verdicts and gates do not change.

- **`suite.json` and `suite.md` order the uncovered actions by risk** (`uncovered_by_risk`, `risk` of each model). The risk of an action is the sum of the weights of the invariants that read a variable it changes, told from the model itself; an invariant weighs the share of the model's actions that do not change anything it reads, so a type check that every action touches weighs nothing. Nothing is declared by hand, and `basis` lists the invariants, the variables each reads and its weight. Each action says why it is where it is and what to do next (write a spec, observe a value, make the service do it, raise the witness budget, or review the model). An action the model cannot fire never ranks above one that can be covered. `suite.md` lists the first 15 that can be covered now. It only orders: coverage, verdicts and gates do not change. Library: `compute_model_coverage_and_risk`, `risk_of_report`, `FormalModelCoverage.risk`, `SuiteOutput.uncovered_by_risk`.

- `scripts/tlc-diff.sh` compares `anabasis check` with TLC 1.7.4 on every check of a manifest: the verdict, the property violated and the number of distinct states. CI runs it on a small corpus (`crates/anabasis/tests/fixtures/tlc`).

### Exploring every night

**Added**

- **`explore --require <ACTION>` (repeatable) is a gate.** If no bug was found but a required action was never seen done by the service (inferred and simulated do not count), the exit code is the new `4` (it was `0`), `explore.json` has `required_actions` and `missing_required` with the reason `gaps` gives for each, and `explore.md` says `NOT GREEN`. A bug is still `1`, and a run in which nothing passed is still `2`. A name that the model lacks, or that no run of the map could see done, is refused with exit `3` before a service starts. `pr-proof --explore` does not take such an `explore.json` as a pass.
- **`explore --swarm`:** each walk turns on only a random half of the actions the test does; internal actions and required ones not yet seen stay on. The same `--seed` gives the same walks, and a repro stands alone as without it. Off by default: on 20 action maps it reached more transitions on 7, fewer on 8 and about the same (within 1%) on 5, so it is an option and not a better default (numbers in the pull request).
- **`explore --budget-min <M>`:** no walk starts after `M` minutes (`stopped_by_budget` in `explore.json`).
- **`explore --dry-run`:** makes the walks of `--iterations` and prints the actions, steps, states and transitions they reach, without starting a service.
- MCP `anabasis_explore` takes `swarm`, `require` and `budget_min`.

### Reusing the environment

**Added**

- **`lifecycle.reset_reused`:** runs instead of `lifecycle.reset` when the services were kept from the run before (`reuse_environment`). A `reset` that removes a broker for `up` to start another one left kept services without any, because `up` does not run for them: they stayed healthy and consumed nothing, and specs that wait for a message failed on their first attempt. The new hook empties the broker and leaves it running. The database is dropped before it and made again after it, so nothing of the last run is published or written meanwhile. If the hook fails, a new environment is started, with a `warning`. Without it nothing changes.
- **`explore` and the schedules of `interleave` reuse the environment** when `lifecycle.reuse_environment` is on. A search starts its own environment, repeats its first schedule on the kept services, and goes on with them only if they send the same commands. What does not pass on kept services is repeated on new ones, and a failure that only the kept ones show is `Inconclusive` with cause `product`, never `Pass` or `Fail`. `pair` and `mutant` still never reuse.
- `examples/warm-environment` has a message broker and shows both hooks.

**Changed**

- With `--parallel`, each worker of a suite that reuses the environment stays on one group of specs instead of sharing every group, so fewer environments are started. The order in which a spec lists its services no longer makes it another environment.
- The logs of kept services are emptied after the database is recreated, not before, so what a service logs about losing its connections is not taken for the next spec's.
- Library: `group_by_environment` is gone, and `execute_queue_ordered` takes the environment of each spec instead of an order; `LifecycleConfig` has `reset_reused`, and `RunOnceOptions` has `confirm_reused` and `reuse_between_schedules`.

## 3.0.0 - 2026-12-22

The TLA+ model is now the center: `anabasis check` finds the bug in the design, and `run` and
`explore` compare the running service with the same model. Every step of the model has to be observed
or listed as internal, so a service that does something the model forbids no longer passes because
the checker filled in the missing step. Expect specs that were green in v2 to need changes, and some
of them to have been hiding something.

How to move from v2, with each error and what to do: [`docs/migrating-to-v3.md`](docs/migrating-to-v3.md).

### One command per idea

**Changed (breaking)**

- **`setup`, `suite` and `mutant-suite` were removed.** `init` does what `setup` did, `run` takes a spec or a folder of specs, and `mutant` takes a spec or a folder and a patch or a folder of patches, in `--mutant`. A removed name exits `3` with the command to run instead, with the arguments it was given. Exit codes and reports are the same, except that the JSON of `init` is the one `setup` had.
- **The MCP server has 6 tools instead of 13:** `anabasis_check`, `anabasis_explore`, `anabasis_validate`, `anabasis_run` (a file or a folder), `anabasis_pair` and `anabasis_down`. A removed tool answers with the tool or the command to use.
- **GitHub Action:** `command: run` (now the default) and `command: mutant` replace `suite` and `mutant-suite`, which fail with exit code `3` and say so.
- Library: the module `setup` is now `init`, and `run_mutant` takes an output directory.

**Changed**

- **`pr-proof` no longer promises what it does not do.** It is a hash and not a signature: whoever edits a `suite.json` and builds it again gets `VERIFIED`. The README, `--help`, the Action, the packages and the report say what it does guarantee: that nothing changed since the bundle was built.
- `pr-proof` and the `chaos` and `clock` steps are frozen: they work as before, with no further development planned.
- `anabasis --help` groups the commands by the order of the work.
- The README is about the cycle of the model, and says what a green result does not prove. A test runs its commands and the snippets of the migration guide.
- The skill that `init` writes teaches the same cycle.
- `docs/v2-contract.md` is now `docs/contract.md`.

**Added**

- `mutant --out` with one spec and one patch, and `command: mutant` in the Action.

### Unobserved steps no longer hide bugs

**Changed (breaking)**

- **`formal.hidden` defaults to `0`, and above `0` it requires `formal.hidden_actions`.** The checker used to insert any 4 unobserved steps before each observation, so a transition the model forbids could conform: a refund of a transaction nobody approved passed with an inferred approval. Now only the listed actions may go unobserved. `validate` refuses `hidden` or `default_hidden` above `0` without the list, and names the model does not have (exit `3`).
  - To migrate, remove `default_hidden` from `anabasis.yaml` and run the specs. For each mismatch, the hint names the action that went unobserved: observe it, list it in `hidden_actions` if it is internal, or fix the bug.
- **A name in `formal.hidden_actions`, or under `internal` in a map, has to stand for one action.** `System == (\E i \in 1..Len(q) : Post(i)) \/ (paid > 5 /\ ...)` gives its own name to both steps, so listing `System` let a posting nobody observed go by. `validate` now refuses the name of a group (exit `3`) and says what is inside, as it did only for `Next`. Section 5.1 of the contract has the rule.
  - To migrate, give each step an operator, with the `\E` inside it, and list the internal ones.
- **An observation without an action is no longer a step.** After the first one, `observe: {}` or an `observe` with only `state` used to match one step of any action, also with `hidden: 0`: an approval that was refused with a 401 passed for the approval, and counted as covered. Now it matches the state unchanged (`stutter`) or steps of `hidden_actions`, which are inferred. The mismatch names the action that would explain what was read.
  - To migrate, write that action in `observe.action`, or list it if it is internal. `stutter: false` with nothing listed is refused by `validate`.
- **A read has to show the action it names.** A `GET`, a `sql` or a `wait_until` with `observe.action` passed when nothing it read had to do with the action. Now the run is inconclusive (`trace-error`, exit `2`), unless the action is in `hidden_actions`.
- **`observe.action` is refused on a request whose `expect` accepts a 2xx and another status, or a 5xx.** A `409` counted as the action having happened. `validate` shows the `burst` to write. In an action map, a call with such a list has to say in `refused` which statuses are refusals.
- **An observation says all the parameters of its action.** With `observe: { action: Approve }` the checker took the transaction that made the trace conform. `validate` also refuses parameters that the action does not take, which used to fail at the end of the run. `params: [{ from: probe.race.winner }]` says who won a race.
- **A spec whose steps read nothing is refused**, as a map already was.
- **`observe.burst` for `http_concurrent` steps.** It names the action of each request. Any subset of them, in any order, may lead to the observed state, in that step only. `explore` and `synthesize` write it instead of raising `hidden` for the whole trace.
- **Coverage counts observed steps only.** Inferred actions are listed apart in `inferred_actions` (`formal.json`, `suite.json`, `suite.md`, replay, `pr-proof`) and count as uncovered. Percentages go down, so `pr-proof --baseline-suite` needs a baseline made with this version.

**Added**

- The refusal of a name that is in the model but is not the name of a step (`Post` above) says which name its steps have, and why.
- `validate` warns, in `formal_models[].model.warnings`, about the actions whose name stands for several: to observe one does not tell which happened, and coverage counts them as one.
- A corpus of planted bugs (`tests/corpus.rs`) with the answer each command has to give.
- Section 5.1 of the contract says, in one place, what counts as observed.
- `validate` reports everything wrong with a spec at once, each with its step, and with it what the model says of the observations.

**Fixed**

- A longer `hidden_actions`, or a larger `hidden`, no longer makes a trace fail. A read that names a listed action looked for one that already happened only when no other way fit, so listing a second action could hide the first. A test checks it on random models.
- An answer that does not tell whether the action happened (a 5xx, a 2xx with `effect_optional`) no longer covers it, unless a value read shows it. An action named in `formal.initial` is reported as simulated: the fixtures did it.

### Missing guards and untrue answers

**Changed (breaking)**

- **The answer to a request is tied to its action in `observe.burst`.** A 2xx means that the action happened, a refusal (any 4xx, or the statuses in `refused`) that it did not. Two `200`s with one effect used to conform, and so did a `409` for a request that took effect. The message names the request.
  - To migrate, add `effect_optional: true` to the entry, or to the action in the action map, when a 2xx may come without the effect: an idempotent replay, or a `202` answered before the work is done.
- **`observe` on an `http_concurrent` step requires `burst`, with one entry per request.** With `observe: {}` or `observe.action`, two `200`s with one effect conformed and the correct service failed. `validate` and `run` now refuse it (exit `3`), and the message shows the `burst` to write.
  - A request that is no action of the model, such as a read, has the entry `null`.
- **`explore` asks for what the model forbids.** Between the steps of a walk it calls actions that are not enabled there, and expects a refusal and an unchanged state. A state that changes, a 2xx or a 5xx is a bug, reported with the state, the guard that is false and what the API did.
  - To migrate, set `try_forbidden: false` on an action that the model disables only to stay small.

**Added**

- `effect_optional`, `refused` and `try_forbidden` for each action of the action map, and `forbidden_calls` in `explore.json`.
- `observe.burst` with one entry on `http` steps, and status classes in `one_of` (`4xx`).

### Action maps say how each action happens

**Changed (breaking)**

- **An action map has three sections instead of `actions`:** `calls` (the test asks the service), `internal` (the service does it by itself, with the read that shows it, if any) and `simulated` (the test does it, in place of a provider, a person or the clock). See section 5.4 of the contract.
  - To migrate, run any command with the old map: it is refused (exit `3`) with the section each action goes to. Then drop `observe.action` and `observe.params`, which the map now fills in.
- **An action that only reads is refused.** A `SELECT` under the name of an action used to count it as covered, and a service that never did it passed.
- **`internal` is the only list of what may go unobserved.** It becomes `formal.hidden_actions` in the generated specs, and `formal.hidden_actions` in a map is refused.
- **Coverage counts what the service was seen to do.** An action observed on a `sql_write`, a clock step or a request to a provider goes to the new `simulated_actions`. One named by a step that only reads counts when a value read shows what it did, and is in `inferred_actions` otherwise. Both stay uncovered in `suite.json`, `explore.json` and `pr-proof`, so percentages go down and `--baseline-suite` needs a baseline made with this version.
- Every step made from a map is observed, reading what `formal.initial` reads, unless it has an `observe` of its own. A map in which nothing reads the state is refused. A map can no longer have an `Init` action, and a name that the model does not have is refused.

**Added**

- `base` in a map: it starts from the `requires` and `formal` of a reproduction spec, instead of repeating them.
- A short form for the steps of a map: `POST: api/orders`, `expect: 201`, `sql: SELECT ...`, `sql_write: ...` and `wait: { ... }`. `name` and `id_prefix` have defaults.
- `gaps` in `explore.json` and `explore.md`: why each uncovered action is uncovered, and how many times it was called and refused. `not_driven` for each spec of `synthesize`.
- `explore` takes into account that the service may have done some of its internal actions by itself: it does not ask for a forbidden action they may allow, and accepts the refusal of a call they may have disabled. A refusal that nothing explains is a bug.
- `refused_when_disabled` in `observe.burst`: a refusal is right only if the model may have had the action disabled since the previous observation.
- Errors in a map are all reported at once, with the action each one is in, before a service starts.

**Fixed**

- An internal action that happens between a request and its observation, or before the read that names it, is no longer a mismatch.
- A map with a `clock` step, or an `exec` that reads a file, produced a spec that could not be read back.

### The suite spends its time testing, and says whose fault a failure is

**Added**

- **`cause` on every result that did not pass:** `product` (a proof assertion or formal conformance failed), `environment` (services, ports, health, fake providers, containers, database, a refused `up`), `spec` (a fixture, SQL, or projection the database or checker rejected, an undefined variable, a stale precondition), or `limit` (formal bounds, `--budget-min`). It is in `run`, `suite.json`, `suite.md` (which now opens with the count per cause), `replay.json`/`replay.md`/`replay.html`, and `pr-proof` (`suite.causes`). Exit codes do not change: an environment failure is never a `Pass`, and a product failure is never blamed on the environment. A transport error in an HTTP step is `product` when the service that was healthy is down right after the request (process gone or healthcheck silent), `environment` when it is still healthy or cannot be checked (the message says which); a `setup` request or persona login answered with a 5xx is `product`, other setup mismatches stay `spec`.
- **Time per phase:** `run` and every `suite.json` item carry `phases` (`teardown_ms`, `database_ms`, `startup_ms`, `steps_ms`, `probes_ms`, `formal_ms`), and `suite.json` the total per phase in `phase_totals`.
- **Transient environment errors are retried with a bounded wait** (`lifecycle.transient_retry_s`, default 20 s, `0` turns it off): a port still held by the previous owner, an `EADDRINUSE` from `up`, a slow service. A fake provider's port is reused only after the previous process died and closed its socket. A recovered error shows up as a `warning`; one that does not recover ends `Inconclusive` with cause `environment`.
- **`lifecycle.reuse_environment` (off by default) and `requires.fresh_environment`:** services and per-run containers stay up between consecutive specs of a folder that ask for exactly the same environment. Database, Redis, service logs, `lifecycle.reset`, and fake providers still go back to clean between specs; memory and caches inside the services do not. A spec that does not pass on a reused environment is repeated on a new one as its second attempt; `Fail` (or `Inconclusive` with cause `product`) followed by `Pass` is `Flaky`, exit 1, never `Pass`, and the summary says the failure is either intermittent behavior or state left by another spec (`requires.fresh_environment: true` rules the latter out). `pair` and `mutant` never reuse. `examples/warm-environment`: a service that takes 3 s to boot, 5 specs, 16.7 s without reuse and 3.4 s with it.

**Changed**

- **`run <DIR>`: an inconclusive first attempt that blamed the product, followed by a pass, is `Flaky` (exit 1) instead of `Pass` with a warning.** A request that took the service down, or a `setup` step that got a 5xx, is a product bug that showed once. Inconclusive attempts blamed on the environment, the spec, or a limit keep the `Pass` with a warning.
- Library: `RunResult`, `SuiteItem`, `SuiteOutput`, `ReplayExecution`, `Attempt`, and `RunOnceOptions` have new fields (`cause`, `phases`, `warning`, `causes`, `phase_totals`, `warm`, `fresh_environment`, `reused_environment`); the closure of `execute_queue_ordered` also receives whether it runs the repeat of a failed first attempt.

### `anabasis check`: TLA+ model checking on the built-in checker

**Added**

- **`anabasis check` (`tla_check/`):** checks a TLA+ model on the embedded `everystate` and prints the counterexample step by step (`check <MODEL.tla> [--cfg <FILE>]`), or runs a `checks.yaml` manifest of `{ name, spec, cfg, tags, expect }` entries where `expect` is `pass` or `{ violates: <Invariant> }`. A model expected to be violated that passes, or is violated by another invariant, is a failure: it lost the ability to catch its bug.
  - Selection by `--name` (exact or `*`), `--tag`, `--exclude-tag` and `--dir`; deterministic `--shard K/N`; `--jobs N`; per-check `--timeout-s` and `--max-states`, and a total `--budget-min`.
  - Exit codes as the other commands: `0` as expected, `1` a result differs, `2` a limit stopped a check (never a pass), `3` invalid input. `check.json` on stdout, `check.json` + `check.md` with `--out`, both redacted.
  - Also the `anabasis_check` MCP tool and `command: check` in `action.yml`.
  - `examples/python-wallet/checks.yaml`: one model that holds and one that is caught, run in CI.
- **A check uses every core.** `--workers N` sets the workers in all (default: the cores of the machine) and the checks that `--jobs` runs at the same time share them; `workers` in `checks.yaml` caps one model. The number of workers changes the duration only: the violated name, the counterexample and the state counts are the same with any number. Time and state limits stop a search with several workers too, with exit `2`.
  - The Linux binaries (musl) use the mimalloc allocator: musl's own takes one lock for all threads.

**Changed**

- **The embedded TLA+ engine is everystate 0.4.13** (it was 0.4.6). Large models take less time and memory. Verdicts that change, all to TLC's:
  - Violations that 0.4.6 missed: two different sets, sequences or functions of integers could get the same fingerprint, so states were skipped; and an `INSTANCE` that substitutes a variable for a constant of mutually recursive operators.
  - Specs that TLC refuses and 0.4.6 checked are now invalid input: a name used before its declaration, an operator that calls itself without `RECURSIVE`, a configuration keyword given twice or a configuration without `INIT`/`NEXT`/`SPECIFICATION`.
  - An `ALIAS` that the spec does not define is invalid input again.
- **A recorded run that violates an action property of the configuration (`PROPERTY [][A]_v`) no longer conforms.** It is reported like a violated invariant, with the name of the property. An invariant broken in one of the states a trace allows is also reported once a later observation rules the others out.
- `--max-states N` lets a model with exactly N states finish, and a check that goes past N has no verdict even when a violation was found beyond it.

### Races in Postgres on purpose

**Added**

- **`interleave` on `http_concurrent` steps (`interleave/`):** a loopback Postgres proxy between the services and the database holds each command of a concurrent burst and lets one go at a time. `interleave: { schedules: N }` tries up to N orders, each in a clean run, fewest switches first; `interleave: { order: [1, 2, 2, 1] }` repeats one. A command that waits for a lock lets the request that holds it go on.
  - The result has `interleave` with the order, and the summary of a failure too. A burst whose order was not controlled (a pool of size 1, TLS, a timeout the hold may have caused) is never a pass: exit `2`, with the reason.
  - A race is `Fail` with cause `product`, in both attempts of a suite. What leaves nothing to control has cause `spec`, and an answer that the hold may have caused has cause `environment`; a search tries that schedule once more and leaves a `warning`.
  - With `lifecycle.reuse_environment`, a spec with `interleave` always gets a fresh environment and does not pass it on.
  - **A cron that sends the same SQL as a request does not let the request go unheld.** With an ORM both send the same words, so the words do not tell whose a command is. It waits, and the connection and what the request does next tell: a worker's passes, and in doubt it is held. Before, one such `SELECT` freed the whole transaction of the request, and a race could pass with nothing in the report. Section 4.7 of the contract says what is still not told apart.
  - `anabasis explore --interleave N` does it for every burst, and the repro carries the order.
  - Nothing changes for specs without it: no proxy is started.
  - `examples/pg-race`: a Node service with two races and no sleep.
  - **A green says how far the search went.** A request may have dozens of commands, and a small `schedules` switches only at the first ones (a login, a permission check), never at the write. A passing search that did not try every single switch now says `only 5 of 54 single switches were tried` and what to do (more `schedules`, or another `seed`), in the `summary` and in the `warning` (so a suite shows it). If some request has not run first, the total is `at least`. Nothing is said when all were tried, or on a failure. `interleave.reach` in the result has `switches_tried` and `switches_total` for each step, and `explore.json` adds them over all runs; reports from before have no `reach`. The order of the search does not change.
  - Only the switches before a request is answered are counted: what the service sends after it answered is in `order`, but a switch there hands over only because that request is done. `before_answer` in each burst has, for each request, how many commands went before its answer. They are still tried.
  - **An `order` whose interruption did not happen passes with a `warning`.** An `order` interrupts a request when it moves to another one and asks for it again later. If that request was already answered at that point (`before_answer`), the requests ran one after the other, and a pass says little: the `warning` names the request, the command of the interruption and the one it was answered after, and says to search again with `schedules` and write down the new order. Commands left over at the end of a stretch, and runs in which a command waited for a lock (`lock_waits`), do not warn. The result and the exit code are the same.
  - Action maps: the contract (Section 5.4) names two false alarms that come from the map, an id that the server gives and a fixture that fixes a choice the model leaves open.

## 2.2.2 - 2026-12-18

### Static Validation for Multi-Statement SQL & `sleep` Step `role`

**Fixed**

- **Multi-Statement SQL Rejection in `anabasis validate` (`spec/sql.rs`, `spec/validate_steps.rs`, `spec/validate.rs`, #255):**
  - Added a PostgreSQL-aware SQL statement counter (`count_sql_statements`) handling single-quoted strings, `E'...'` escape strings, double-quoted identifiers, dollar-quoted blocks (`$$...$$` / `$tag$...$tag$`), line comments, nested block comments, and trailing semicolons.
  - `anabasis validate` now rejects empty/comment-only or multi-statement SQL in `Step::SqlWrite`, `Step::Sql` (including inside `wait_until`), and `FormalProbe::Sql` with exit code `3` and an actionable message to split into separate steps/probes, while keeping `requires.fixtures[].sql` multi-statement support untouched.
- **Explicit `sleep` `role` Diagnostic (`spec/steps.rs`, #255):**
  - Rejecting `role` on a `sleep` step now emits a clear message explaining that `sleep` is always a `setup` step and `role` should be removed, instead of a generic unknown-field serde error.

## 2.2.1 - 2026-12-18

### Repository-Aware `anabasis setup` Skill Generation

**Added**

- **Detected Repository Layout in `anabasis setup` (`setup.rs`, #254):**
  - Added `DetectedLayout` with symlink-safe probing restricted to the repository root to detect existing `anabasis.yaml` / `anabasis.yml`, specs directories (`qa/anabasis/specs`, `anabasis/formal`, `anabasis/specs`, `specs`), action maps (`qa/anabasis/action-maps`, `anabasis/action-maps`, `action-maps`, `action-map.yaml`, `action_map.yaml`), mutants directories (`qa/anabasis/mutants`, `anabasis/mutants`, `mutants`), and TLA+ models under `formal/` (recursive up to depth 2, sorted lexicographically).
  - Tailored generated `.agents/skills/anabasis/SKILL.md` and `.claude/skills/anabasis/SKILL.md` via `render_skill_md(&DetectedLayout)` to reference real detected repository paths (falling back to clean defaults `specs/health.yaml`, `action-map.yaml`, `mutants/`, `formal/Model.tla` for new repos), while preserving YAML frontmatter and v2.2 guidance (`formal.observe_defaults`, `explore`, `pr-proof`, `mutant-suite`, `mcp`).
  - Exposed `detected_layout` in `SetupSummary` JSON output and preserved existing `anabasis.yaml` and real specs when running `anabasis setup --agents <target>` (or `--mcp`) in already-configured repositories without `--force`.

## 2.2.0 - 2026-12-18

### Anabasis v2.2: Chaos Proxy & Virtual Clock, Model-Guided Concurrency Fuzzer (`explore`), Formal Mutation Score (`mutant-suite`), Proof-Carrying PR Bundles (`pr-proof`), Native MCP Server & Agent Onboarding (`setup`), and `observe_defaults`

**Added**

- **Built-in HTTP Chaos Proxy & Virtual Clock (`chaos/`, `runner/chaos_clock.rs`, #245):**
  - Loopback-only (`127.0.0.1`) HTTP/1.1 chaos/mock providers (`chaos_providers:` in `anabasis.yaml` and `requires.chaos_providers`) with zero external scripts, RAII `Drop` cleanup, programmable faults (`normal`, `status`, `delay`, `timeout_after_accept`, `drop`, `duplicate`, `reorder`), loopback webhook callbacks (`{{request.body.<path>}}`, `{{call_index}}`), and `type: chaos` steps (`set_fault`, `reset`, `deliver`, `flush`, `inspect`).
  - Deterministic virtual clock support (`clock:` config for `http` or atomic `file` targets) and `type: clock` steps (`advance`, `set`, `reset`).
- **Model-Guided Concurrency Fuzzer with Auto-Shrinking (`anabasis explore`, `explore/`, #248):**
  - Drives coverage-guided sequential and concurrent (`http_concurrent`, commuting & competing bursts) traces directly from TLA+ `.tla`/`.cfg` models via `everystate` using a deterministic SplitMix64 PRNG (`--seed`, `--iterations`, `--max-depth`, `--concurrency`, `--max-bugs`, `--shrink-budget`).
  - Automatically shrinks any real failure (`FormalStatus::Invariant`, `FormalStatus::Mismatch`, or concrete proof failure) via model-grounded delta debugging down to minimal `repro-<n>.yaml` specs plus dual-track `repro-<n>-replay.{html,md}`, `explore.json`, and `explore.md`.
- **Formal Mutation Score (`anabasis mutant-suite`, `mutant_suite/`, #244):**
  - Evaluates a directory of `*.diff` mutant patches against a spec or spec directory (preserving U1–U5 safety guarantees and total pre-validation before touching any slot), separating **concrete kills** from **formal TLA+ kills** (`KilledByBoth`, `KilledByFormalOnly`, `KilledByConcreteOnly`, `Survived`, `Flaky`, `Inconclusive`, `NotRun`).
  - Computes `combined_score_pct`, `concrete_score_pct`, and `formal_score_pct`, enforces `--min-formal-score` / `--min-score` gates, and writes redacted `mutant_suite.json` and `mutant_suite.md`.
- **Tamper-Evident Proof-Carrying PR Bundles (`anabasis pr-proof`, `pr_proof/`, #246, #249):**
  - Compiles `suite.json` (plus optional `--baseline-suite` per-model TLA+ coverage deltas and `--no-formal-regression` gate), `pair.json`, `mutant.json`, `mutant_suite.json`, and `explore.json` into SHA-256 signed `pr-proof.json` (with `manifest` and canonical `bundle_sha256`) and GitHub-safe `pr-proof.md` (`<= 60,000` chars).
  - Runs an automatic secret-leak redaction audit (JWTs, PEM private keys, Authorization Bearer tokens) and supports independent verification via `anabasis pr-proof --verify <PATH>`.
- **Native MCP Server & Instant Agent Onboarding (`anabasis mcp`, `anabasis setup`, `mcp.rs`, `setup.rs`, #249):**
  - Pure-Rust stdio JSON-RPC 2.0 MCP server (`anabasis mcp`) supporting newline-delimited and LSP `Content-Length` framing and exposing 12 in-process redacted `anabasis_*` tools (`anabasis_doctor`, `anabasis_validate`, `anabasis_setup`, `anabasis_run`, `anabasis_suite`, `anabasis_pair`, `anabasis_mutant`, `anabasis_mutant_suite`, `anabasis_synthesize`, `anabasis_explore`, `anabasis_pr_proof`, `anabasis_down`).
  - `anabasis setup [--agents auto|agents|claude|both|none] [--mcp]` auto-detects project stacks, generates tailored `anabasis.yaml` + starter spec, updates `.gitignore`, installs the embedded `SKILL.md` into `.agents/skills/anabasis/` and/or `.claude/skills/anabasis/`, and merges `.mcp.json`.
- **Reusable `formal.observe_defaults` State Projection (`spec/formal.rs`, `formal/`, `synthesize/`, `explore/`, #250):**
  - Eliminates repetitive `probes:` and `state:` boilerplate across `formal.initial` and `steps[*].observe` via recursive field-level merging and compaction in `synthesize` and `explore`.
- **`examples/python-wallet/` Concurrency-Race Showcase & GitHub Action v2.2:**
  - Added opt-in `--buggy-race` (`WALLET_BUGGY_RACE=1`) TOCTOU double-debit race mode to `examples/python-wallet/server.py`, plus `action-map.yaml` (using `formal.observe_defaults`) and `anabasis-buggy.yaml` so `anabasis explore` discovers and auto-shrinks the concurrency violation in seconds.
  - Extended `action.yml`, `.github/workflows/action.yml`, and `.github/workflows/ci.yml` to support and verify `pr-proof`, `explore`, `mutant-suite`, and `doctor` (writing Markdown summaries to `$GITHUB_STEP_SUMMARY` and uploading proof/explore artifacts).

**Changed**

- **Module Architecture Refactoring (#251, #252):** Split the 10 largest modules (`spec`, `runner`, `lifecycle`, `formal`, `chaos`, `suite`, `synthesize`, `explore`, `mutant_suite`, `pr_proof`) into focused, cohesive submodules with zero behavioral regressions.
- **Documentation & Cleanup (#247):** Removed legacy v0/v1 docs from `docs/` (archived on `legacy/v1` / `v1.2.0`), updated `docs/v2-contract.md`, `README.md`, `crates/anabasis/README.md`, and `npm/README.md` for v2.2, and bumped workspace/crate/npm packages to `2.2.0`.

**Fixed**

- **Test Stability (`mutant_suite_e2e`):** Hardened `down.mjs` / `up.mjs` hooks to wait for full server PID termination before reusing ports, increased healthcheck timeout margin, and moved test ports outside Linux's ephemeral port range (`24100` / `24600`) to eliminate transient timing flakes under parallel test load.

## 2.1.0 - 2026-12-18

### Anabasis v2.1: TLA+ Synthesis, Isolated Containers, Exec/DynamoDB/SQS, Tags, Doctor & Real-World Hardening

**Added**

- **TLA+ YAML Spec Synthesizer (`anabasis synthesize`, `synthesize.rs`, #242):**
  - Synthesizes validated reproduction YAML specs directly from TLA+ models via `action_map.yaml` across three modes: `--mode counterexample` (via `everystate::checker::Checker`), `--mode action --target-action <ACTION>` (bounded BFS witness), and `--mode suite-uncovered --suite <suite.json>` (coverage gap synthesis).
  - Supports `--concurrent` / `concurrency.same_action_groups` merging into `http_concurrent`, `{{param.N}}` / `{{state.<var>}}` interpolation, and `suite-uncovered` resilience (skipping uncovered witnesses containing unmapped actions into `skipped` with a clear reason while synthesizing remaining mappable actions).
- **Isolated Docker Containers, Compose & Native AWS/LocalStack (`containers.rs`, `aws.rs`, #241):**
  - Declarative `containers:` (strict `127.0.0.1` port binding, `anabasis.managed=true` labels, `pull: missing | never | always`, HTTP/TCP readiness, `setup` hook, RAII `Drop` cleanup) and `compose:` isolated per slot/run.
  - Container `scope: run | suite`: `scope: suite` starts managed containers once per suite worker/slot, verifies health and re-runs `setup` with a fresh `{{random_uuid}}` per spec, and removes them via `Drop` when the worker finishes.
  - Native SigV4 HTTP JSON-RPC `aws:` config plus `dynamodb` and `sqs` steps and read-only `FormalProbe::Dynamodb` / `FormalProbe::Sqs` probes (zero extra crates).
- **Local `exec` Step, Spec Tags & `doctor` (`spec.rs`, `runner.rs`, `suite.rs`, `cli.rs`, #241):**
  - `type: exec` step and `FormalProbe::Exec` with `env_clear()`, minimal inherited env, `dead_proxy`, timeout enforcement, `parse_json: stdout | { file: ... }`, and numeric condition operators (`gt`, `gte`, `lt`, `lte`).
  - Spec `tags:` with `anabasis suite --tag <TAG>` filtering and `anabasis suite --list`.
  - Read-only `anabasis doctor` diagnostics checking config, git repo, Docker daemon/images/compose, loopback ports, and service health.
- **Fast Mutant Preparation (`mutant.copy_from_clean`):**
  - Copies configured build/dependency paths (e.g. `node_modules`, `dist`) from the clean worktree into the mutant worktree via CoW reflink (`cp -a --reflink=auto` on Linux, cross-platform recursive fallback elsewhere), skipping any path touched by the mutant patch and leaving the clean worktree untouched.
- **Exact Synthetic Credential Literals (`env_guard.synthetic_literals`):**
  - Added `env_guard.synthetic_literals` (default `["local", "test"]`) so synthetic local credentials like `"test"` (the `aws.access_key_id` default) and `"local"` pass credential and secret-header checks alongside `synthetic_prefixes`.

**Fixed**

- **Absolute Path Normalization (`cli.rs`, `lifecycle.rs`, `runner.rs`):** Canonicalized/absolutized `config_dir`, `workdir`, `repo`, and `worktree` across both Level 1 and Level 2 so `{{workdir}}` and `{{worktree}}` never expand to `"."` or `"./.anabasis/..."`.
- **Container Setup Env Isolation (`containers.rs`):** `containers.<name>.setup` now uses `env_clear()` + minimal OS env (`PATH`, `HOME`, `TMPDIR`, `USER`) + declared `container.env`/`setup.env` + `dead_proxy`, preventing parent `AWS_PROFILE`/`AWS_SESSION_TOKEN` leakage.
- **Cold-Cache `lifecycle.prepare` (`lifecycle.rs`):** `lifecycle.prepare` no longer receives `dead_proxy` by default so dependency installation works on cold caches, while `build`/`up`/`reset`/`exec`/services/providers continue enforcing `dead_proxy`.
- **Flexible `http_concurrent.expect.counts` Keys (`spec.rs`):** Accepts both integer (`201: 1`) and numeric string (`"201": 1`) status keys in YAML while rejecting non-numeric, out-of-range (`100..=599`), or duplicate keys.
- **Dependencies & Examples:** Updated `serde` in `Cargo.lock` off yanked release, synced `examples/moneria-api/anabasis.yaml` with verified `/account/connect` & `/collaborator/connect` (`expect_status: 201`), `fixtures.publicApi.*`/`fixtures.backoffice.*`, and `mutant.copy_from_clean`, and bumped workspace/npm packages to `2.1.0`.

## 2.0.0 - 2026-12-17

### Anabasis v2: Declarative Black-Box Verification & TLA+ Trace Conformance Harness

> Breaking major release replacing the v1 TypeScript/Prisma static extractor with a language-agnostic declarative E2E and TLA+ trace conformance harness. Anabasis v1.x remains archived at git tag `v1.2.0` and branch `legacy/v1`.

**Added**

- **CLI & Contract (`docs/v2-contract.md`):** Unified `anabasis` v2 CLI (`init`, `validate`, `run`, `pair`, `mutant`, `suite`, `replay`, `down`) with strict `deny_unknown_fields` parsing for `anabasis.yaml` and data-only YAML reproduction specs, plus consistent exit codes (`0` pass/valid, `1` failure, `2` inconclusive/env error, `3` invalid input/config/refused).
- **Core Verification Engine (`redact`, `json_match`, `env_guard`, `redis`, `provider`, `runner`):**
  - Declarative step execution across `http`, `http_concurrent` (barrier-synchronized), `sql` (`READ ONLY`), `sql_write`, `redis` (`key`, `keys`, BullMQ `queue`), `redis_write` (`set`, `hset`, `delete`, `delete_pattern`), `compute` (`hmac`, `totp`, `basic`), `log`, `sleep`, and `wait_until`.
  - Loopback-only fake provider orchestration, persona authentication (`http_login`, `static_header`, `bearer`, `basic`, `script`), `dead_proxy` and `env_guard` isolation, and single-exit secret redaction (`steps.jsonl` final rewrite, JWT scrubbing, `no_truncation_outside_redact` invariant).
- **Level 1 & Level 2 Lifecycle (`lifecycle`):** Plug-and-play local URL/process execution (`start` + `port` + `healthcheck` + `reset`) alongside full Level 2 git worktrees, `flock`-locked concurrent slots with deterministic port offsets, lifecycle hooks (`prepare`, `build`, `template`, `up`, `down`, `reset`, `teardown`), and Postgres template DB cloning with an unprivileged SQL role (`NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS`).
- **In-Process TLA+ Conformance & Model Coverage (`formal`, `anabasis-everystate`):**
  - Direct `everystate::conform` bridge (zero JVM) supporting `.tla`/`.cfg`/inline overrides, read-only `probes` (`sql`/`http`/`redis`), partial JSON state projections (`"..."` / `REST_KEY`), `strict` and `advisory` modes, and concrete `BehaviorStep` witnesses.
  - Suite-level TLA+ action coverage (`formal_coverage`) reporting `covered_actions`, `uncovered_actions`, and minimal `Init -> ... -> UncoveredAction` witnesses.
- **Regression & Mutation Proofs (`pair`, `mutant`):**
  - `anabasis pair`: 2× before / 2× after commit verification with verdict matrix (`Valid`, `DoesNotFailBefore`, `DoesNotPassAfter`, `Flaky`, `Inconclusive`) and `card.md`.
  - `anabasis mutant`: Strict git diff + `git apply` double-check against `MutantPolicy`, isolated mutant worktree execution (`allow_create: false`), and kills on either concrete assertion failures or formal TLA+ conformance violations.
- **Parallel Suite & Dual-Track Offline Replays (`suite`, `replay`):**
  - Folder validation, retry-once policy, parallel multi-slot scheduling, budget timer, `suite.json`, `suite.md`, and failed replay collection.
  - Self-contained CSP-locked `replay.html` and GitHub-safe `replay.md` (`<= 60,000` chars) displaying synchronized concrete steps and formal TLA+ trace tracks side by side.
- **Examples, Live Integration CI & GitHub Action:**
  - Zero-dependency Python 3 stdlib example (`examples/python-wallet/`) with `WalletLedger.tla` and 2 formal-checked specs, plus Level 2 reference template (`examples/moneria-api/anabasis.yaml`).
  - Real Postgres 18 + Redis 7 integration test (`crates/anabasis/tests/live_pg_redis.rs`) and CI `integration` job.
  - Rewritten composite GitHub Action (`action.yml`) for `validate`, `run`, and `suite` with automatic `replay.html` / `replays/` artifact upload.

**Changed**

- Bumped workspace, `anabasis-everystate`, `anabasis`, and npm packages to `2.0.0`.

## 1.2.0 - 2026-12-08

### `anabasis tla` performance parity with upstream `everystate` 0.4.6

**Changed**

- Matched upstream `everystate 0.4.6` release performance in `anabasis tla` by switching `crates/everystate` to mimalloc v2 (`v3` feature disabled), enabling fat LTO (`lto = "fat"`, `codegen-units = 1`) in `[profile.release]`, and replacing per-state atomic cancel loads with a fast-path cancel check in the BFS loop.
- Verified musl release binary within 0.93x–1.09x of `everystate 0.4.6` across 13 real TLA+ specs with full TLC parity.

### Real-codebase `anabasis check`: declared `[transactions]`/`[trust]`, fail-fast on huge models, and NestJS extraction precision

**Changed**

- Obeyed declared `[transactions].wrappers` and `[trust]` under H2 instead of forcing pessimistic havocs on `runTransaction` wrappers and trusted package calls.
- Added fail-fast guardrails for oversized model-checking specs so huge models report clearly instead of hanging or exhausting memory, and compacted out-of-scope listings in text reports.
- Improved NestJS + Prisma extraction precision (barrel/re-export resolution, Swagger decorator metadata, enum mapping, plain-data object spreads, and no-op loop `afterCommit` modeling) to produce clean closed verdicts on real production entity slices.

## 1.1.0 - 2026-12-07

### Created-row binding, guard/transition precision, and `Decimal`/logical-link promises (#225)

**Added**

- Bound created rows (`Op::Create` `bind`) through extraction, model lowering, and TLA+ generation so downstream writes and related-row creates referencing a newly created row's ID retain exact parent identity.
- Added support for `Decimal` `.sum()` related-row promises, logical-link string filters on related-row queries, finite status transition table lookup splitting, early-return / `typeof` narrowing guards, and local mutable object / `.sort(...)` precision while failing closed on virtual/overridden dispatch.
- Added clean-origin integration suite `crates/anabasis/tests/create_bind_and_precision.rs`.

### Release automation: npm OIDC trusted publishing (#224)

**Changed**

- Switched `.github/workflows/release.yml` (`publish-npm`) from static `NPM_TOKEN` authentication to GitHub Actions OIDC trusted publishing (`npm >= 11.5.1`, `--provenance`).

### Extractor data-flow precision, local array builders, and C-style `for` loops (#223)

**Added**

- Modeled local array builders (`arr.push(...)` fed into `createMany`) and C-style `for` loops in the extractor with fail-closed checks on abstract, subclassed, or DI-overridden callees.

### Row-lock casts, ambient helper precision, and Regime 2 alias soundness (#221)

**Added**

- Parsed scalar SQL type casts (`::uuid`, `::text`, `::varchar`) and plain column projections in `SELECT ... FOR UPDATE` queries with unquoted identifier folding and `@map` enum safety checks.
- Improved helper precision (`||`/`!` simplification, `Number(x)` numeric/Decimal preservation, awaited single-promise catch wrappers, detached `void asyncFn().catch(...)`, outside-tx `AsyncLocalStorage.getStore()`, and Regime 2 alias soundness).

### Explicit soundness contract (H1–H3), package-level `[trust]`, `assumptions` reporting, and secondary database driver detection (#222)

**Added**

- Documented explicit soundness assumptions **H1** (single configured data-access client), **H2** (honest developer writing idiomatic TypeScript; out-of-model metaprogramming documented in `crates/anabasis/tests/fixtures/out-of-model-trust`), and **H3** (honest declared types under `[trust]`) in `README.md` and `docs/model.md`.
- Added `[trust].packages` in `anabasis.toml` (`crates/anabasis/src/config.rs`, `crates/anabasis/src/extract/inject.rs`) to trust injected external-package types (e.g. `ioredis`, `@nestjs/microservices`) when the DI graph does not bind their token to a project class or database-reaching provider. Visible DI contradictions fail with an explicit configuration error (exit 2), callbacks touching the database still emit havoc + `uncovered`, and relied-on assumptions are surfaced in `assumptions` across IR, text/JSON reports, and SARIF (`assumption` rule, `level: "note"`).
- Added secondary database driver detection (`pg`, `knex`, `typeorm`, `kysely`, `drizzle-orm`, `pg-boss`, `sequelize`, `mikro-orm`, etc.): imports/requires in loaded files emit `uncovered` (and calls through their bindings emit havoc), and listing them in `[trust].packages` is rejected as a configuration error.
- Added clean-origin corpus case `corpus/cases/222-order-trusted-cache/` and integration tests in `crates/anabasis/tests/trust.rs`.

**Formats**

- `ir`: 18 -> 19 (added optional top-level `assumptions` array).
- `check`: 12 -> 13 (added optional top-level `assumptions` array).

### `[project].exclude` monorepo filtering and real-world `no_dynamic_writes` ambient-wrapper support

**Added**

- Added `[project].exclude` glob filtering in `crates/anabasis/src/config.rs`, `crates/anabasis/src/project.rs`, and `crates/anabasis/src/lib.rs` to exclude sibling apps or test/CLI harnesses in a monorepo (`*`, `**`, `?` over `/` segments). Rejects empty, absolute, backslash, `..`, duplicate, or unmatched patterns; omits matching files from `Project::files` and `watch` inputs (value imports into excluded files fail closed as external, while side-effect-only imports into excluded files are omitted per explicit user opt-in); and discloses active `[project].exclude` patterns in `report.notes` across `check`, `check_entities`, and `check_changed`.

**Fixed**

- Fixed type-only `IdentifierReference` handling (`!reference.is_value()`) in `AmbientMethodWriteAudit`, `RuntimeDynamicLoadAudit`, and `PureNoMutationAudit` (`crates/anabasis/src/extract/interp/member.rs`) so TypeScript type annotations such as `Set<string>`, `RegExp`, `Object`, `Function`, and `TemplateStringsArray` do not trigger false failures.
- Extended ambient-wrapper auditing in `crates/anabasis/src/extract/interp/member.rs`:
  - Added NestJS `useFactory` + `inject: [..., Class, ...]` global enhancer provider verification (`APP_GUARD`/`APP_INTERCEPTOR`/`APP_FILTER`/`APP_PIPE`), read-only `Class.name`, `class Sub extends TrackedHolder`, transitive `@Module` class auditing, standard NestJS/Swagger/Microservices/Schedule/Throttler/BullMQ/ecosystem decorators, and project-defined `SetMetadata` / `createParamDecorator` / `applyDecorators` decorators.
  - Added a Regime 2 `no_dynamic_writes` holder-integrity audit (`audit_tracked_holders_no_dynamic_writes`, `HolderFieldIntegrityAudit`) when the project has zero un-scoped dynamic writes, zero static writes/accessors to the wrapper method or reflection/proxy/ALS/Prisma methods, and passes `audit_ambient_class_body`, `audit_runtime_base_imports`, and `AmbientMethodWriteAudit` — rejecting holder field constructor/initializer/destructured writes, custom DI overrides (`{ provide: Tracked, useValue/useFactory }`, including computed/spread provider keys), and custom mutating project decorators while allowing benign read-only builtins (`globalThis.fetch`, `Reflect.getMetadata`/`hasMetadata`/`getMetadataKeys`, proven Symbol `Object.defineProperty` / `Object.getOwnPropertyDescriptor`, `Object.prototype.hasOwnProperty.call` / `toString.call`, `Object.getPrototypeOf(x) === Object.prototype`, `Object(x)`, const-string/Symbol destructuring, non-escaping non-empty lookup object literals, and non-global `<obj>.eval(...)` when no non-class `this` exists).
- Added integration tests in `crates/anabasis/tests/project_exclude.rs` and expanded `crates/anabasis/tests/ambient_context_wrapper.rs`. No IR (`18`) or check report (`12`) version bump.

### Scoped `WriteSet` precision for fresh targets and `no_dynamic_writes` ambient-wrapper fast path (#219)

**Fixed**

- Tightened `crates/anabasis/src/extract/writes.rs` to avoid false `WriteSet.dynamic` / `WriteSet.any_field` triggers on provably fresh or read-only real-world write patterns while preserving soundness:
  - Classified fresh function/arrow expressions, `structuredClone(...)` (when `!symbol_tampered`), object-rest destructuring bindings (`const { a, ...rest } = obj`), non-exported reassigned `let` bindings initialized/written only with `FreshPlain` or `null`/`undefined`, non-exported same-file helper parameters passed exclusively `FreshPlain` arguments, plain-parent subclasses returning fresh `this`, and `Object.assign(fresh, ...spreads)` as `TargetKind::FreshPlain` / `TargetKind::FreshClass` (while keeping configured `[transactions].ambient` classes out of `resolve_safe_class`).
  - Resolved unmutated `const` string-literal computed keys (`static_key_name_with_sem`), scoped read-only `this` arguments passed to resolved helpers (`is_read_only_this_call`), scoped verified read-only `new Proxy(this, { get })` in configured ambient client subclass constructors to `this_any` on that class (preserving `SafeProxyGetAudit`), and extended safe non-exported literal/enum key arrays (`Object.values(SafeEnum)`, `array_binding_refs_read_only`, `enum_binding_is_read_only_across_project`, blocking write/length/3rd-arg callback/namespace escapes).
  - Hardened `symbol_global_may_be_tampered` to also watch `Proxy`, `Function`, `eval`, `structuredClone`, `Array`, `Buffer`, `Set`, and `RegExp`, and checked enum member names against `Object.prototype` keys to guard numeric TS enum reverse mappings.
- Added a sound `no_dynamic_writes` path in `ambient_wrapper_method_unwritten_static` (`crates/anabasis/src/extract/interp/member.rs`) that always runs the full transitive holder closure (`collect_tracked_holders`), `safe_ambient_class_ref`, `is_safe_module_class_ref`, `audit_runtime_base_imports`, `audit_ambient_instances_in_file`, `HolderClassAudit`, and `AmbientMethodWriteAudit` (enforcing all reflection, `Reflect`, global-root, prototype, `.constructor`, and blocked-receiver checks), relaxing only benign `Object` (`getOwnPropertyNames`, `create(null)`, already-audited `assign`) and `instanceof Set`/`RegExp` checks (still rejecting `Set`/`RegExp` aliasing) when `!writes_dynamic`, `!writes_field(key)`, `!accessor(key)`, `!symbol_tampered`, no `this_fields` write on `key`, and no writes/accessors to runtime/proxy/ALS/Prisma/Set/RegExp methods or global constructors exist; extended `RuntimeDynamicLoadAudit` to reject `eval`/`Function`/`with`, and allowed `.resolve(...)`-only `createRequire` imports from `node:module` that never invoke `require(...)`.
- Added precision and adversarial fail-closed tests in `crates/anabasis/tests/writes_precision_and_soundness.rs`. No IR (`18`) or check report (`12`) version bump.

### Real-world ambient wrapper, `TxContext.tx`, barrel re-exports, and NestJS mixin hardening (#218)

**Fixed**

- Modeled reading a verified `GetClient` static getter on an `AsyncLocalStorage` store helper class (e.g. `TxContext.tx`) directly in `crates/anabasis/src/extract/interp/member.rs` (`static_member`) and `crates/anabasis/src/extract/interp/ambient.rs` (`ambient_store_get_client`): returns `Handle::Tx(tx_id)` inside the matching active ambient transaction, `Value::Undefined` outside any transaction (when not summarizing and the store + runtime base imports are verified sound), and `Value::Reaching` otherwise (including inside non-ambient `$transaction(cb)`), allowing read-only `TxContext.tx` usage across repositories without dropping writes.
- Allowed source-ordered `export *` barrels (`export * from './local'; export * from '@pkg/external';`) in `crates/anabasis/src/extract/interp/resolve.rs` (`exported_declaration`, `ExportLookup`) to resolve local bindings provided before a trailing external package `export *` (matching ESM ambiguity rules and TypeScript/SWC/esbuild CJS `__exportStar` precedence, while keeping external-before-local `export *`, trailing `export * as Ns`, explicit non-local exports, and shadowing conflicts fail-closed).
- Extended and hardened `crates/anabasis/src/extract/interp/member.rs`:
  - Recognized NestJS mapped-type and Passport mixins (`PartialType`, `OmitType`, `PickType`, `IntersectionType` from `@nestjs/swagger` / `@nestjs/mapped-types`, `AuthGuard` / `PassportStrategy` from `@nestjs/passport`, including nested calls, only when unresolved externally) in `descends` and `collect_tracked_holders`.
  - Fixed a lattice-widening infinite loop in `collect_tracked_holders` (`Some(existing) if existing.is_some() && *existing != *target`), added O(N) subclass precomputation, cycle-safe `visited` tracking in `type_matches_tracked`, memoized `declaration_through_barrels`, and cached the static project-wide ambient audit (`ambient_static_audit_cache`).
  - Extended `SafeProxyGetAudit` so every branch of the `Proxy` `get` trap is positively audited (no skipped branches): verified same-file raw-query forwarding helpers (`rawFromTransaction`), verified pure throw-or-forward guards (`rawOutsideTransaction`, via provenance-aware `PureNoMutationAudit` requiring proven `RegExp`/string/narrowed-array receivers, verified external `Prisma.sql` imports, and zero project-wide writes/accessors to every built-in method called on verified unmutated literal `Set`s), verified `$transaction` forwarding helpers (`transactionFromContext` delegating callbacks to the configured wrapper and non-callbacks to verified `PrismaClient.prototype.$transaction.call` or sequential array awaits), strict `===`/`!==` comparisons, global `Set`/`RegExp` tamper checks, read-only `PrismaClient.prototype.<method>`, and `TxContext.tx ?? this.db` in `is_safe_ambient_instance_use`.
  - Hardened `audit_runtime_base_imports` with a closed positive allowlist of non-metaprogramming Node builtins (rejecting `node:vm`, `node:module`, `node:inspector`, `node:v8`, `node:repl`, `node:worker_threads`, unknown `node:*`, and `default`/`namespace` imports of `node:async_hooks`, `node:process`, and `@prisma/client`), `new AsyncLocalStorage()` prototype/alias escapes (`is_safe_als_new_use`, `AlsThisPropAudit`), `.constructor` reads outside `.constructor.name` / `class-validator`'s `registerDecorator`, computed member access on literals/builtins, and dynamic/builtin loader channels (`RuntimeDynamicLoadAudit`: `require`, `import()`, `createRequire`, `process.getBuiltinModule` / `mainModule` / `binding` / `_linkedBinding` / `dlopen`, `module.constructor._load`, and `process`/`module`/`globalThis` aliasing or computed access).
- Updated `crates/anabasis/tests/ambient_context_wrapper.rs` with precision and adversarial fail-closed tests for all new shapes and bypass channels. No IR (`18`) or check report (`12`) version bump.

### Symbol-keyed data `Object.defineProperty` no longer poisons `WriteSet` (#217)

**Fixed**

- Stopped `Object.defineProperty(target, symKey, dataDesc)` and `Reflect.defineProperty(...)` calls with a proven `Symbol(...)` / `Symbol.for(...)` key (inline or unmutated `const`, including cross-file named imports) and a plain data descriptor containing an own `value` property (no `get`/`set`/`__proto__`, spreads, or computed keys) from setting `WriteSet.dynamic`, `WriteSet.dynamic_accessor`, or `pre_define_any` in `crates/anabasis/src/extract/writes.rs`, backed by a whole-project `Symbol`/`Object`/`Reflect`/`globalThis` tamper audit (`symbol_global_may_be_tampered`). Documented analyzer boundary: dynamic runtime code generation (e.g. `Function` reached via dynamic indexing, `vm.runInThisContext`, or string timers) and CommonJS/cyclic namespace export rebinding remain outside static `WriteSet` visibility, matching the base analyzer.
- Added precision and adversarial fail-closed tests in `crates/anabasis/tests/symbol_define_property.rs`. No IR (`18`) or check report (`12`) version bump.

### Proxy-backed ambient client subclass wrappers and `TxContext` helpers (#213)

**Added**

- Resolved configured `[transactions] wrappers` methods on `[transactions] ambient` `PrismaClient` subclasses in `crates/anabasis/src/extract/interp/member.rs` (`client_subclass_member` + `ambient_wrapper_method_unwritten`) even when the subclass constructor returns a verified read-only `new Proxy(this, { get })` or unrelated project code performs dynamic writes (`headers[key] = value`), backed by a whole-project positive-allowlist soundness audit covering the proxy `get` trap, class body, transitive DI holders and their decorators, `@Module` metadata, `PrismaClient`/`AsyncLocalStorage` imports, and global reflection/prototype surfaces.
- Extended `crates/anabasis/src/extract/interp/ambient.rs` to model private same-class `super.$transaction`/`this.$transaction` forwarding helpers (e.g. `private openTransaction`), encapsulated static `AsyncLocalStorage` helper classes (`getStore`, `get tx`, `hasTransaction`, `run`, `afterCommit`), post-work snapshot queues (`let afterCommit = []; ... afterCommit = [...TxContext.getStore()!.afterCommit];`), and callbacks passed with `()` or `(tx)` bound to the same `Handle::Tx(id)`.
- Added clean-origin corpus case `corpus/cases/213-order-ambient-context-wrapper/` (verified on `everystate`, TLC 1.7.4, and Postgres 18 + M5 conformance) and 99 precision + adversarial fail-closed scenarios in `crates/anabasis/tests/ambient_context_wrapper.rs`. No IR (`18`) or check report (`12`) version bump.

### Validated DTO and scalar-object nested-write havoc narrowing (#57)

**Changed**

- Added sound key-set analysis (`crates/anabasis/src/adapter/table/dto.rs`,
  wired into `nested_writes_in` in `crates/anabasis/src/adapter/table/calls.rs`)
  so opaque top-level and nested Prisma write payloads (`create`, `update`,
  `upsert`, and nested relation writes) no longer emit spurious
  `may write related <Model> rows` havocs when every runtime key is provably
  disjoint from the target model's relation fields:
  - Concrete NestJS HTTP `@Body()` DTO classes (and nested DTO properties
    annotated with unique `@ValidateNested({ each })` + `@Type(() => NestedDto)`)
    under an inline `ValidationPipe({ whitelist: true })` proved to run as the
    final pipe (auditing `tsconfig.json` `experimentalDecorators` and
    `emitDecoratorMetadata`, non-type-only value imports, side-effect-free
    `class-validator` allowlist, reversed `@UsePipes` order, straight-line
    `NestFactory.create` bootstraps, and all `APP_PIPE` references).
  - Unescaped internal scalar domain models (`new SomeModel(...)`, auditing the
    full constructor chain, `super(...)`, and bounded `Object.assign(this, ...)`),
    closed object literals, `Object.assign({}, ...)`, and pure
    `.map`/`.filter`/`.slice` projections.
- Kept every adversarial and unverified channel 100% fail-closed to full
  `havoc` + `uncovered` across two clean-context soundness reviews (Gemini 4
  Neon): missing/unsafe/conditional/post-init `ValidationPipe`, extra or
  stacked pipes, declared/inherited relations, index signatures, getters,
  opaque heritage, `@Transform`/`@Validate`/`@ValidateIf`, `import type` /
  `export type`, shallow-copy/container/computed/sliced/cross-frame escapes,
  `.call`/`.apply`/`.bind` parameter shifts, `instanceof`, and meta-programming
  (`eval`, `Function`, `Proxy`, `Reflect`, `with`, `globalThis`, `.constructor`,
  prototype/property tampering).
- Added clean-origin corpus case `57-order-dto-nested-write` (verified on
  `everystate`, TLC 1.7.4, and real Postgres + M5 conformance) and regression
  suite `crates/anabasis/tests/nested_write_dto.rs` with 8 compiling mutation
  proofs (`rc=101`).

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Provably read-only `Promise.all`, batch `$transaction([...])`, and `try`/`catch`/`finally` (#60)

**Changed**

- Added a shared read-only verification gate (`with_read_only_check`,
  `is_read_only_ops`, `classify_visited`) in
  `crates/anabasis/src/extract/interp/call.rs` that checks for zero writes,
  creates, deletes, locks, claims, nested transactions, havocs, provider asks,
  counted calls, untracked writes, `moved_keys`, `lost_queues`, `after_commit`
  hooks, `uncovered` entries, raw SQL/unknown visited DB call sites, and
  detached `void` summaries.
- Updated `concurrent_call` (`crates/anabasis/src/extract/interp/call.rs`) so
  provably read-only `Promise.all([...])` (up to 3 single-statement active read
  branches, emitting all `k!` permutations to preserve reverse-order
  interleavings with external writers, bumping `self.clock`, and returning
  `Value::Array`) and `Promise.allSettled([...])` (keeping only synchronous
  non-DB control flow, bumping `self.clock`, and returning `Value::Unknown` or
  `Value::SummaryArg`) no longer emit concurrency havoc, while non-read-only
  `Promise.allSettled` fails closed at `limit = 1` and `Promise.race`,
  `Promise.any`, spreads, `>= 4` branches, multi-statement concurrent read
  branches, raw SQL, and detached `void` summaries stay fail-closed with havoc.
- Updated batch `$transaction([...], opts?)`
  (`crates/anabasis/src/adapter/table/calls.rs`) to emit sequential reads in
  array order, bump `self.clock`, and return `Value::Array` when called on the
  plain client outside any transaction/ambient wrapper with `<= 2` arguments, no
  spreads/elisions, side-effect-free options, and provably read-only elements.
- Updated `try`/`catch`/`finally` (`crates/anabasis/src/extract/interp/control.rs`)
  to follow non-nested read-only DB-touching `finally` blocks without early
  exits, `var`, or throws/exits in `finally` (evaluating `catch` before
  `finally`) and to emit read-only throw/exit-free `try` blocks with an empty
  `catch` directly without wrapping them in dead `Block` exits.
- Added clean-origin corpus case `60-order-readonly-batch-promise-all` (`buggy`
  and `fixed`, `expected.toml`, hand-written `expected-ir.json`, real Postgres
  `scenario.test.ts` with M5 trace conformance) and focused precision/fail-closed
  regression suite `crates/anabasis/tests/readonly_constructs.rs` verified with
  10 compiling mutation proofs (`rc=101`) and two clean-context soundness
  reviews (Gemini 4 Neon).

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Unknown-call `Value::OneOf` taint isolation (#209)

**Fixed**

- Stopped the generic fallback loop of `taint_unknown_call_targets` in
  `crates/anabasis/src/extract/interp/bind.rs` from routing `Value::OneOf`
  containing `Unknown | SummaryArg | Name | Row` into `taint_target_object`
  (which flipped global `self.shared_db.any_prop = true` and flooded unrelated
  controllers and pure mappers with spurious defined-getter havoc across the
  fixpoint pass). Each `Value::OneOf` alternative is now handled consistently
  with top-level arguments (`taint_unknown_call_arg`): `Instance` / `Class`
  taint only their class fields, `Mutable` / `Reaching` / `SummaryArg` promote
  conservatively inside detached summaries without leaking outside summaries or
  on receiver-only calls, and `Unknown | SummaryArg | Name | Row | Cond` taint
  the argument expression target via `taint_expr_target`.
- Hardened `taint_expr_target`, `taint_builtin_target_arg`, and
  `record_binding_db_write` for compound target expressions (`cond ? a : b`,
  `a ?? b`, `a || b`, `a && b`, sequence/assignment/await/optional-chain/spread
  expressions, bare `this`, destructuring/parameter defaults, local/closure
  aliases, inlined helper parameters, `@Optional()`/nested DI holders, and
  namespace imports) while skipping DB-handle roots (`this.prisma`, module
  `prisma`, `ns.modulePrisma`) and preserving sound `taint_target_object`
  handling for explicit property-mutating built-ins (`Object.assign`,
  `Object.defineProperty`, `Reflect.defineProperty`, `Reflect.set`,
  `Object.defineProperties`, `Object.setPrototypeOf`,
  `Reflect.setPrototypeOf`).
- Added regression suite `crates/anabasis/tests/unknown_call_oneof_taint.rs`
  with isolated detached-summary checks and compiling mutation proofs.

### Ordinary-method `this` scoping (#130)

**Changed**

- Extended `WriteSet::of` in `crates/anabasis/src/extract/writes.rs` with a
  whole-project soundness audit (`OrdinaryThisAudit`) so `this` written by
  dynamic key (`Object.assign(this, init)`, `this[k] = v`), written by static
  field (`this.x = v`), or handed to a call (`onModuleInit() {
  this.bus.subscribe(this.handle.bind(this)); }`, `register(this)`,
  `new Helper(this)`) in an ordinary instance method of an eligible class
  scopes to that class's hierarchy (`this_any`/`this_fields`) instead of
  poisoning `PrismaClient` subclass transaction wrappers and unrelated
  `row.status` / `Date` reads project-wide.
- Kept all soundness-critical channels fail-closed across two clean-context
  adversarial reviews (Gemini 4 Neon): rebinders, `thisArg` and
  `JSON.{stringify,parse}` channels, global aliasing (`Reflect`, `Proxy`,
  `Object`, `JSON`, `Array`, TypedArrays), `super.<otherMethod>` forwarding,
  prototype manipulation (`__proto__`/`prototype`/`constructor`/
  `setPrototypeOf`/`Object.create`), custom class/member/rest-parameter
  decorators, returning-constructor subclasses and unknown global heritage,
  H1/H2/H3 invalidation (including `#private` fields, static blocks, and
  own-key enumeration/spread on proxies), extensible `Object.create(null)` and
  cross-file exported tables, direct getter/method installation on non-fresh
  objects, and reflective `this` writes (`defineProperty`/`Reflect.set`/
  static-literal `this['lit'] = v`).
- Added focused precision and adversarial soundness suite
  `crates/anabasis/tests/ordinary_method_this.rs`, positive ordinary-method
  coverage in `crates/anabasis/tests/aliases.rs`, and compiling mutation proofs
  (`rc=101`).

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Plain catch leading catch place (#117)

**Fixed**

- Aligned the plain catch form of `route` in `crates/anabasis/src/extract/ops.rs`
  with #115's `once` form by emitting a leading catch place in `Router::body`
  before any leading `If`, `ForEach`, or `Block` in a `try` body (skipping
  redundant wrapping only on a leading `Throw`, an existing `is_place`, or a
  plain-rollback `Tx`), closing the soundness bug where a catch write inside a
  row-locked transaction falsely passed `transition-is-guarded` when throwing
  code preceded a leading status `if`.
- Ensured every non-plain-rollback `Tx` (one containing a `Havoc`, such as a
  halting `CountHavoc`) gets a preceding catch place inside `Router::block`,
  tightened `is_place` / `is_plain_rollback` to match `(site.at, site.via)`,
  accounted for leading and havoc-`Tx` places in `exceeds_inline_places`, and
  raised `MAX_INLINE_CATCH_PLACES` from `4` to `5` so corpus case
  `99-order-consumer-catch` stays inline with its added leading catch place
  (updating `corpus/cases/99-order-consumer-catch/{buggy,fixed}/expected-ir.json`
  with unchanged verdicts and exact `everystate == TLC` parity).
- Added unit tests in `crates/anabasis/src/extract/ops.rs` and end-to-end
  `everystate == TLC` regression tests in `crates/anabasis/tests/plain_catch.rs`.

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Framework-mode class taint and detached summary isolation (#205)

**Fixed**

- Scoped `Value::Class` constructor taint to detached write-summary passes
  (`include_classes_in_ctx`) while keeping static-DB classes
  (`class_static_reaches_db_inner`), inline `ClassExpression`s (including
  factory-returned ones), `new <callee>(...)` scans, and process-local
  class-bearing containers (`process_db.class_containers`) sound outside
  detached summaries, so NestJS framework-mode (`mode = "framework"`) module
  metadata, dynamic `@Module` `forRoot()` factories, decorators, and DI
  provider helpers no longer poison global `shared_db.any_prop` /
  `shared_db.props` or emit spurious havoc/uncovered on unrelated controllers
  and pure DTOs.
- Isolated `shared_db` and rolled back temporary Pass 1 taint/summary/module
  caches (`fn_taint`, `class_taint`, `class_taint_with_classes`,
  `class_static_taint`, `summary_module_values`, `summaries`) during detached
  `void` write-summary runs (`summary.rs`), promoting only genuine non-class DB
  writes to shared state, caller arguments, escaped mutables, and dynamic
  `this.<field>` writes via a second probe pass (`summary_shared_probe`).
- Added regression suite `crates/anabasis/tests/framework_class_taint.rs`
  covering NestJS DI metadata/dynamic modules, unrelated controller/DTO
  cleanliness, detached summary shared-DB propagation, wrapped/factory
  `ClassExpression`s, static/instance DB class dispatch, and compiling mutation
  proofs.

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Stateful havoc-only process equivalence reduction (#61)

**Changed**

- Extended havoc-only process collapsing (`Collapse` / `HavocShape` in
  `crates/anabasis/src/check/model/compile.rs`, documented with a full soundness
  proof in `docs/model.md`) across three sound tiers so real slices dominated by
  equivalent havoc-only processes stay constant in process count and state space
  with exact `everystate == TLC` parity:
  - **Tier 1 (`Stateless`):** strips no-op `Micro::IterStart` and clears
    `in_loop = false` on canonical `idle -> idle` actions so outside-transaction
    `for_each { havoc }` collapses with plain outside-tx havocs.
  - **Tier 2a (`CanonicalInTx`):** on single-row models without parent/lease,
    collapses lock-free single-transaction havoc-only processes (even with
    heterogeneous havoc counts) by `(atomic, can_commit, can_rollback)` into one
    minimal representative preserving all `Havoc` and `Commit` `Place`s.
  - **Tier 2b (`StatefulExact`):** on single-row models without parent/lease,
    collapses in-transaction havoc-only processes with `LockRow`/`LockKey` by
    BFS-canonicalized CFG under either a common scalar mutex (`has_common_mutex`,
    exact 1-to-1 strong bisimulation even for `instances = 1`) or single-row
    single-transaction invariance (`is_single_row_single_tx` with throwing
    `LockRow`).
- Kept multi-row (`rows > 1`), parent-row, lease, non-throwing `LockRow`,
  row-parameterized `LockKey`, `havoc`-before-`LockKey`, distinct lock
  keys/orders/isolation/`needs_born`, mixed precise+havoc, `conform`, and
  lock/uncommitted-reading refinement models conservatively uncollapsed.
- Added clean-origin corpus case `corpus/cases/61-order-havoc-symmetry`
  (real-Postgres `scenario.test.ts` + M5 conformance, 6 equivalent in-tx
  cleanups collapsing `9 -> 4` processes, `756` states matching 1 cleanup
  identically on `everystate` and `TLC`), reduced-vs-unreduced parity tests in
  `compile.rs`, and integration/soundness tests in `crates/anabasis/tests/model.rs`.

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Per-target in-memory write distrust (#65)

**Changed**

- Scoped in-memory write distrust per target object in `extract/writes.rs` and
  `extract/interp/{bind,call,compare,control,expr,member,mod}.rs` so unrelated
  in-memory mutations no longer turn every `row.status` test, `Date` lease
  check, closed `data` literal, or client subclass method in the project opaque:
  - Classified write targets into `TargetKind::{FreshPlain, FreshClass, Any}` so
    writes into freshly allocated local objects/filters/DTOs (`const where = {};
    where.status = status`), arrays/buffers/typed arrays/maps (`header[10] = 0`,
    `counts[k] = ...`), owned nested fresh containers (`result.bySource[k] = ...`,
    prototype-pollution-safe `config[method][field] = state`), fresh safe class
    instances (`Object.assign(new ResponseDto(), ...)` scoped to `this_fields` /
    `this_any` of that class hierarchy), and known-key `Object.assign` /
    `Reflect.set` / `Object.defineProperty` / `__defineGetter__` calls
    (`Object.assign(target, { exported: true })`) do not poison unrelated reads.
  - Preserved and hardened fail-closed soundness across direct/alias/container
    writes, prototype pollution and aliased `Object.prototype` accessors, custom
    class decorators and non-`this`-returning constructors, direct `eval`,
    optional/non-null `delete` chains, dynamic computed method calls and
    `Date.prototype` overwrites, side-effecting class field initializers and
    tagged templates, spread-tail/`.apply`/recursive/rest/`arguments` calls,
    non-DB `try/finally` blocks, large `for..of` arrays, and opaque
    array/object/conditional merges.
- Added clean-origin corpus case `corpus/cases/65-order-filter-status-write`
  (real-Postgres `scenario.test.ts` + M5 conformance, `everystate == tlc`
  parity) and adversarial precision/soundness suite
  `crates/anabasis/tests/per_object_writes.rs` (plus 15 compiling mutation
  proofs at `rc=101`).

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Configurable entry-point decorators (`[entry_points] decorators`, #59)

**Added**

- Extended `[entry_points]` in `anabasis.toml` (`config.rs`) with
  `decorators = [...]` (validated at load time: rejects empty strings, leading
  `@`, whitespace, non-identifiers, and duplicates) so methods decorated with
  configured library decorators (e.g. webhook handlers, event listeners,
  intervals) are extracted as concurrent `Trigger::Message` processes
  (`transport = Some(decorator_name)`, `channel` from the first string/`{ name }`
  argument, argument text, or method name) in `adapter/framework.rs`.
- Preserved built-in NestJS decorator precedence on collisions, NestJS DI
  provider resolution, `[scope]` matching, and fail-closed `uncovered`
  reporting for unconfigured, member-expression, default-imported, and
  decorated-field forms.
- Added clean-origin corpus case `corpus/cases/59-payment-webhook-decorator`
  (real-Postgres `scenario.test.ts` + M5 conformance) and integration/unit
  tests in `crates/anabasis/tests/entry_decorators.rs` and
  `crates/anabasis/src/adapter/tests.rs`.

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Precise write summaries for non-argument unfollowed calls in `void` hooks (#131)

**Changed**

- Restored field-level write summaries on `void`-started / fire-and-forget hooks
  in `extract/` (`value.rs`, `mod.rs`, `writes.rs`, `summary.rs`, `taint.rs`,
  `interp/{mod,resolve,call,member,expr,bind,compare,control}.rs`) when hooks
  call unfollowed external/library/HTTP/logger/SDK code (such as `fetch`,
  `res.json()`, `response.text()`, `res.headers.get()`, injected library
  loggers, or statically resolved non-argument dispatch), instead of collapsing
  every unfollowed call to havoc of every entity:
  - Tracked argument-derived values (`Value::SummaryArg`) across detached
    summary execution (`run_detached`), mutable container aliases
    (`summary_arg_containers`), module bindings (`summary_arg_globals`), class
    fields (`summary_arg_fields`), spreads, destructuring, defaults, logical
    ops, and value-preserving built-ins, while preserving pure data methods
    (`PURE_DATA_METHODS`) on `SummaryArg` only when no project code writes,
    accesses, or defines a method/non-primitive property of that name
    (`WriteSet::defines_method`).
  - Preserved and hardened all `#125` Round-2 soundness guarantees with
    `value_reaches_db_or_class`, `class_reaches_db_or_class` (isolated
    `class_taint_with_classes` and `summary_module_values` caches),
    unconditional class property/arrow-field/static-block scanning,
    `stmt_summary_risk` / `value_has_risky_func` for unmodeled statements and
    unfollowed callbacks (`import()`, `eval`, `Function`, `Reflect`, `Proxy`,
    callback built-ins), project namespace import export scanning, and
    non-plain-data logical/spread guards.
- Added clean-origin corpus case `corpus/cases/131-order-hook-summary`
  (real-Postgres `scenario.test.ts` + M5 conformance, `everystate == tlc`
  parity) and soundness/precision regression suite
  `crates/anabasis/tests/hook_write_summaries.rs` (118 scenarios + 12 compiling
  mutation proofs).

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Back-relation exclusion in nested writes and scalar-only bulk writes (#127)

**Changed**

- Added table-driven nested-write and bulk-write precision in `adapter/`
  (`crates/anabasis/src/adapter/prisma/{schema.rs,table.toml}`,
  `table/{mod.rs,calls.rs}`, documented in `docs/data-access-table.md`):
  - Unified token-aware `@relation` parsing (`RelationName`, `Schema::inverse_relation`)
    resolving unique inverse relations across 1:N, 1:1, implicit M:N, multiple
    named `@relation("...")`, and named self-relations, failing closed on
    unnamed self-relations, malformed FK ownership, or unparseable syntax.
  - Added fail-closed-by-default table knobs (`nested.excludes_back_relation`,
    `nested.payloads[].create_only`, `nested.rekeys_from_non_fk`,
    `nested.deletes`, and `model.<m>.nested_writes`, validated in
    `Table::check()`) so Prisma nested writes do not backtrack across the
    omitted inverse field and scalar-only bulk writes (`createMany`,
    `createManyAndReturn`, `updateMany`, `updateManyAndReturn`, plus nested
    `createMany`/`updateMany`) skip nested relation walks.
  - Upgraded `reachable_entities` to a 3-state non-backtracking visit lattice
    (`Unvisited -> Except(skip) -> All`) with reverse-FK cascade propagation
    for non-`create_only` payloads; expanded transitive `ON UPDATE CASCADE`
    (`parent_rekeyed_at` across 1+ hops, relation-input FK writes, `@updatedAt`,
    and non-FK-side `connect`/`disconnect`/`set`/`connectOrCreate`), added
    `cascade_delete` for top-level and nested `delete`/`deleteMany`, and
    hardened `or_whole` nested updates when the related model has a scalar
    `data` field.
- Added clean-origin corpus case `corpus/cases/127-order-nested-lines`
  (real-Postgres `scenario.test.ts` + M5 conformance) and soundness regression
  suite `crates/anabasis/tests/nested_writes.rs`.

**Formats**

- No IR (`18`), check (`12`), mutate (`2`), conform (`1`), watch (`4`),
  baseline (`1`), or SARIF format version changes.

### Closed-key-set preservation for conditional object spreads (#200)

**Changed**

- Preserved closed key sets (`opaque: false`) in `extract/interp/` (`expr.rs`,
  `call.rs`, `member.rs`, `bind.rs`) when `Value::CondObj` exceeds
  `MAX_COND_LEAVES` (= 8) or `expand_model_call`'s expansion budget, or when
  `...(cond && { ... })` / `...(cond ? { ... } : {})` conditional spreads carry
  non-clean expressions such as helper-computed untainted `Value::Mutable` bags,
  eliminating false related-entity havocs on partial-update `data` builders
  without changing IR (`ir` v18) or check report (`check` v12) formats.
- Kept sound fail-closed collapse for `||`/`??`, opaque branches, computed
  keys, accessors, `__proto__`, and DB/SQL/code property values in conditional
  spreads, preserved `To::Unknown` for conditionally written `status` and
  nested-write havocs when relation keys appear in a spread branch, and unified
  dynamic-property/computed-destructuring taint fallback (`dynamic_prop_fallback`)
  across `member.rs` and `bind.rs`.
- Added clean-origin corpus case `200-order-partial-update-spreads` (`Order` +
  `Shipment` + `Warehouse` + `Batch`, 7 conditional spreads + mutable JSON
  metadata helper) verified on `everystate`, TLC 1.7.4, and real Postgres
  vitest + M5 trace conformance, plus targeted regression tests and 7 compiling
  mutation proofs in `crates/anabasis/tests/conditional_spread_keys.rs`.

## 1.0.0 - 2026-12-04

First major release: prebuilt binaries on GitHub Releases,
`cargo install anabasis --locked` (`anabasis-everystate` and `anabasis` on
crates.io), and `npm install -D anabasis` (with the five
`@israelaraujo70/anabasis-*` platform packages on npm). Everything below
this heading down to `0.7.2` is in `1.0.0`.

**Highlights**

- **Built-in TLA+ runtime (`anabasis tla`)**: the model checker
  (`anabasis-everystate`, vendored from everystate 0.4.6 in
  `crates/everystate`) is compiled into the `anabasis` binary with no
  separate install or JVM needed. Runs hand-written `.tla` + `.cfg` specs
  with TLC flags, output, and exit statuses (133/149 `tlaplus/Examples`
  agree with TLC, 16 refused by name, 0 differ; every corpus model agrees;
  0 known differences), embedding 5 TLAPS modules and 15 CommunityModules
  modules (48 compared native operators), `ALIAS`, `POSTCONDITION`,
  `TLCGet("level")`, `TLCGet("config")`, safe TLC registers, SANY scope
  checking, and TLC string-ordering parity.
- **Bug hunter (`anabasis check`, `watch`, `conform`, SARIF, baselines)**:
  extracts NestJS + Prisma + Postgres backends (plus framework-agnostic
  exported entry points via `[entry_points] mode = "generic"` and
  table-driven data access) into TLA+ models and checks the five built-in
  status promises alongside user promises (`promise`, `step`, `ever`,
  `lease`, `provider`/`assume`, `Decimal`, related rows, unique keys,
  lookup tables, outbox/calls, CEGAR refinement, declared `[scope]`,
  budgets, and steady-memory `watch`), with DI/callback/function-value call
  resolution, sound CFG/havoc/DAG/IR reductions, and real-Postgres trace
  conformance (`anabasis conform`).
- **Hand-written `.tla` refinement checking (`[[refinements]]`)**: maps
  extracted entity models to hand-written TLA+ specifications of intent via
  `INSTANCE ... WITH`, checking `Init => Abs!Init`, `[][Abs!Next]_absVars`,
  and named invariants/properties with `everystate` == TLC parity and
  concrete TypeScript counterexample traces across text, JSON, and SARIF
  ([`docs/refinement.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/refinement.md)).
- **Stryker for TLA+ (`anabasis mutate`)**: plants concurrency bugs across
  10 table-driven mutation operators (`drop-status-guard`,
  `relax-conditional-update`, `drop-row-lock`, `unwrap-transaction`,
  `drop-status-check`, `drop-count-check`, `widen-status-list`,
  `change-lock-key`, `drop-idempotency-marker`, `move-write-after-commit`)
  in memory without modifying project files, scoring built-in promises,
  user promises, and hand-written `.tla` refinements with `--min-score`,
  opt-in per-mutant `tsc --noEmit` (`--typecheck`), cheap `--entity`
  filtering, over-budget slice skipping, and exact uncovered lock-outside-tx
  omissions ([`docs/stryker.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/stryker.md)).

**Formats**

- Output format versions in `1.0.0` ([`docs/formats.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/formats.md)):
  `ir` **18**, `check` **12**, `mutate` **2**, `conform` **1**, `watch`
  **4**, `baseline` **1**, and SARIF 2.1.0.

### Exact not-covered omissions for transaction-scoped locks outside transactions (#164)

**Changed**

- Added structural `exact: bool` (`#[serde(default, skip_serializing_if = "std::ops::Not::not")]`)
  to `ir::Uncovered` (`crates/anabasis/src/ir.rs`), marking only pure
  single-statement transaction-scoped locks (`SELECT pg_advisory_xact_lock(...)`
  and `SELECT ... FROM [public.]<table> WHERE <unique_col> = $n FOR [NO KEY] UPDATE`)
  taken on the plain client outside any transaction as `exact: true` via a
  strict positive Postgres allowlist (`Database::is_exact_lock_outside_tx`,
  `ExactRowLock`, fail-closed `strict_tokenize`, and cooked tagged-template
  quasis in `extract/interp/expr.rs`); every other `Uncovered` site stays
  `exact: false`.
- Updated `anabasis mutate` (`crates/anabasis/src/mutate/run.rs`),
  `baseline.rs`, and `check/sarif.rs` to ignore `exact: true` omissions when
  deciding `not_modeled` and `opaque` (while keeping every non-exact or havoc
  `Uncovered` entry `not_modeled` before `killed`, including mixed
  exact-plus-non-exact mutants). Across all 57 corpus fixed twins, all 24
  exact-lock `unwrap-transaction` mutants move from `not_modeled` to `killed`
  (`232 -> 256` killed, `34 -> 10` not modeled; score `81.4% -> 82.8%`,
  covered `84.7% -> 85.9%`).
- Added unit, integration, and adversarial soundness regression tests in
  `crates/anabasis/tests/exact_uncovered.rs`, `adapter/postgres.rs`, and
  `mutate/run.rs`.

**Formats**

- Bumped `ir` JSON format from `17` to `18` and `check` report JSON format
  from `11` to `12` (`docs/formats.md`, `docs/ir.md`, pinned in
  `crates/anabasis/tests/fixtures/formats/{ir-v18,check-v12}.keys`):
  `uncovered[]` entries may now include `"exact": true` (omitted when
  `false`). `mutate` (v2), `conform` (v1), `watch` (v4), SARIF, and baseline
  (v1) are unchanged.

### Hand-written `.tla` refinement scoring in `anabasis mutate` (#165)

**Added**

- Wired `[[refinements]]` (#25, `check::refine::{slices_of, RefinementSlice, check_slice}`)
  into `anabasis mutate` so teams can score TypeScript code mutations directly
  against hand-written `.tla` specifications of intent alongside built-in and
  user promises (`docs/stryker.md`, `docs/refinement.md`).
- Only re-checks refinement slices whose concrete slice changed between the
  original and mutant; skips over-budget or already-violated original
  refinements without re-running the checker (reporting `unknown` when changed
  and not killed elsewhere so single-counterexample short-circuiting cannot
  produce BFS-reordering false kills or masked false survivors).
- Extended `--entity` validation and IR dependency filtering
  (`ir_diff_may_affect_entities`) to refinement-targeted entities (including
  entities without a `status` enum or `anabasis.promises.ts`), never compiling
  or checking unselected refinements while preserving the `not_covered` vs
  `unknown` distinction.
- Enforced full-trace opaque detection (`not_modeled` before `killed`) for
  refinement findings (catching direct havocs, in-transaction opaque writes
  committed on later steps, liveness lassos, and provider-prefixed havocs) and
  narrowed `RefinementSlice::eq` to primary/referenced entities plus
  cross-entity decimal metadata so unrelated entity metadata changes never
  falsely mark a refinement changed or taint unrelated mutants when over budget.
- Added end-to-end refinement mutation tests in
  `crates/anabasis/tests/mutate_refine.rs` and work-tracking unit tests in
  `crates/anabasis/src/mutate/run.rs` (strong vs weak `.tla` discrimination,
  refinement-only entities, pre-existing refinement violations, havoc/opaque
  mutants, over-budget skip, `--entity` scoping, and fail-closed config/baseline
  checks). Tracked deferred `lower-isolation-level` operator in #196.

**Formats**

- Bumped `mutate` report JSON format from `1` to `2` (`docs/formats.md`,
  pinned in `crates/anabasis/tests/fixtures/mutate-v2.keys`): `covered_by` and
  `original.too_large` now include refinement slice keys
  (`<Entity>: refinement/<name>`), and `mutants[].killed_by[]` now supports
  refinement kills carrying `promise: "refinement/<name>"`, `entity`, `file`,
  `function`, `kind` (`"init"`, `"step"`, `"invariant"`, or `"property"`), and
  `property` (never serializing `opaque` or `reason`). IR (v17), check report
  (v11), conform (v1), watch (v4), SARIF, and baseline (v1, still failing
  closed on `promise = "refinement/..."`) are unchanged.

### Bounded `extract/` IR size, nesting depth, and memory on nested `try/catch` and multi-entity havocs (#192)

**Performance**

- Bounded `try/catch` IR size, nesting depth, and handler duplication in
  `crates/anabasis/src/extract/ops.rs`: capped sequential tail-absorbing
  `copy_tails` nesting at `MAX_COPY_TAIL_DEPTH = 8` before emitting a flat
  `IOp::Block { catch_body: false }`; forced `once = true` in `route_to_catch`
  when `op_count(handler) > MAX_INLINE_HANDLER_OPS (2)` or catch places exceed
  `MAX_INLINE_CATCH_PLACES (4)`; tagged inner `try` bodies with an internal
  `catch_body: true` flag so enclosing `Router::block` and `rollback_kept`
  place one catch point at inner `catch` entry (preserving it before `Tx`
  rollbacks with havocs via `plain_rollback`) instead of multiplying catch
  points across nesting layers; and grouped contiguous same-site distinct-entity
  `IOp::Havoc` runs under one catch place before and after the group.
- Added sound IR compaction and linear-time loop pruning in
  `crates/anabasis/src/extract/finalize.rs`: replaced `prune`'s cloning
  `ForEach` pre-scan with read-only `has_effect` (resetting `after = false` on
  dead `IOp::Exit`), deduplicated adjacent same-target `if (opaque) { Exit(t) }`
  and redundant opaque exits before unconditional `Exit(t)`, truncated
  unreachable ops after `IOp::Exit(t)`, stripped trailing block exits /
  collapsed directly tail-nested blocks / unwrapped unused blocks, and coalesced
  duplicate `IOp::Havoc` ops strictly within a contiguous same-site `(at, via)`
  run.
- Cleared per-process `ProcessDbState` at the end of `run_entry` in
  `crates/anabasis/src/extract/mod.rs` so pinned `Rc<Func>` handles and mutable
  container maps are released immediately between entry points.
- Added synthetic blowup reproducers and soundness regression tests in
  `crates/anabasis/tests/extract_ir_blowup.rs` (plus unit tests in
  `extract/{ops,finalize}.rs`). All 114 corpus projects produce byte-identical
  IRs with unchanged `everystate` and TLC verdicts.

**Formats**

- No IR (v17), check report (v11), mutate report (v1), SARIF, or baseline format version changed.

### Refinement checking against hand-written TLA+ specs (#25)

**Added**

- Declared `[[refinements]]` in `anabasis.toml` (`name`, `spec`, `entity` or
  one-element `entities`, optional `fields`, complete 1-to-1 `mapping` for
  every abstract `VARIABLE`, optional `constants` for every abstract
  `CONSTANT`, `init`/`next`/`vars` defaults or `spec_op`, optional
  `invariants`/`properties`) to verify that an extracted TypeScript backend
  entity model refines a hand-written `.tla` specification of intent
  ([`docs/refinement.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/refinement.md)).
- Generated wrapper TLA+ modules (`AnabasisAbs == INSTANCE <AbstractModule> WITH ...`)
  with stable committed-state aliases (`committed`, `cvals`, `row`), checking
  `Init => Abs!Init`, `[][Abs!Next]_absVars`, named invariants, and temporal
  properties identically on both `everystate` and TLC, with counterexamples
  translated back to concrete TypeScript `file:line` traces.
- Added structured refinement reporting in `check` JSON (`Report::refinements`,
  omitted when empty), text output, and SARIF (`refinement/<name>` rule with
  `relatedLocations` pointing at the `.tla` spec and concrete `codeFlows`),
  plus `--entity` and `--changed` support and the public Rust API
  `check::refine::{slices, RefinementSlice, check_slice, check_all}` ready for
  `anabasis mutate` (#165).
- Fail-closed validation rejecting missing `.tla` files, path traversal outside
  the project root, module-name mismatches, syntax errors, duplicate or
  sanitized-name-colliding refinements, unknown entities or untrackable/unknown
  fields, incomplete or extra variable/constant mappings, higher-order
  `CONSTANT Op(_)`, `ASSUME` statements, `LOCAL` operators or `THEOREM`s named
  as obligations, primed/temporal/internal/module-qualified/injected `mapping`
  or `constants` expressions, local module shadowing, unsupported or
  TLC-divergent TLA+ operators (including transitively across `EXTENDS`,
  `INSTANCE`, and bundled CommunityModules), and `promise = "refinement/..."`
  baseline entries (because stopping at the first counterexample makes
  baselining refinements unsound).
- Added clean-origin end-to-end refinement and TLC parity suites
  (`crates/anabasis/tests/refine.rs` with `refine-escrow` and `refine-ledger`
  fixtures).

**Formats**

- Bumped `check` report JSON format from `10` to `11` (`docs/formats.md`,
  pinned in `crates/anabasis/tests/fixtures/formats/check-v11.keys`): added
  optional top-level `refinements` array (omitted when empty, keeping
  non-refinement reports unchanged except for `"check": 11`). IR (v17),
  mutate (v1), conform (v4), watch (v1), and baseline (v1) versions are
  unchanged.

### `anabasis tla`: final SANY edge cases (#172), `VIEW` + `PROPERTY` limit (#159), and #153 parity completion

**Added**

- Parsed and scope-checked `THEOREM ... PROOF` bodies and top-level `USE`/`HIDE`
  units in `crates/everystate/src/{ast,parser,modules}.rs` (step-level nesting,
  `DEFINE`, `TAKE`, `PICK`, `ASSUME ... PROVE`, `SUFFICES`, `HAVE`, `WITNESS`,
  `CASE`, `BY`, `USE`/`HIDE`, `INSTANCE` with `WITH` target validation, and
  `QED`), exiting 150 on proof-body shadowing as TLC 1.7.4 and 1.8.0 do.
- Added `check_extends_conflicts` in `crates/anabasis/src/tla.rs` to refuse by
  name (status 255) cross-class `EXTENDS` symbol conflicts (e.g. `THEOREM T`
  vs `T == 1`, where TLC 1.7.4 exits 0/75 and TLC 1.8.0 exits 150) and
  shadowed `EXTENDS` declarations referenced inside the shadowed module.
- Added direct TLC 1.7.4 and TLC 1.8.0+lib regression tests in
  `crates/anabasis/tests/tla.rs` for proof-body scoping, `EXTENDS` shadowing
  and cross-class conflicts, and `VIEW` + `PROPERTY`/`PROPERTIES` refusal.

**Fixed**

- Fixed `EXTENDS` declaration precedence in `crates/everystate/src/modules.rs`
  so `consts`, `vars`, and `ext_decls` follow first-`EXTENDS`-wins, matching
  TLC 1.7.4 and 1.8.0 on unreferenced `VARIABLE` vs `CONSTANT` shadowing
  (exit 0 / 151 instead of a spurious unassigned-constant setup failure).

**Documented**

- Closed `#159` as a documented limit (keeping `VIEW` + `PROPERTY`/`PROPERTIES`
  refused by name) after measuring non-deterministic single-worker TLC 1.8.0+lib
  lasso lengths (4, 5, and 6 states across 8 consecutive runs on
  `FiniteMonotonic/MCDistributedReplicatedLog.cfg`, `tlaplus/tlaplus#1045`).
- Recorded the `#159`, `#172`, and `#153` parity completion decisions in
  `docs/tla-parity.md`, `docs/plan.md`, `docs/roadmap.md`, `README.md`,
  `crates/everystate/UPSTREAM.md`, and issue `#33` (133/149 `tlaplus/Examples`
  agree, 16 refused by name, 0 differ; 130/130 corpus models agree; 0 known
  differences).

**Formats**

- No IR (v17), check report (v10), mutate report (v1), SARIF, or baseline format version changed.

### `anabasis tla`: TLA+ CommunityModules parity (#157)

**Added**

- Lifted 31 of the 38 previously uncompared native operators across the 9
  embedded CommunityModules into `LIBRARY` (`Functions!FoldFunction`,
  `FiniteSetsExt!{FoldSet, Quantify, SumSet, ProductSet}`, 22 `SequencesExt`
  operators, `UndirectedGraphs!{SimplePath, AreConnectedIn}`, and
  `Bitwise!{Not, shiftR}`), verified value-by-value, on failing inputs, and
  in state-space models against pinned TLC 1.8.0 + CommunityModules jar
  (`202612012002`).
- Embedded 6 additional CommunityModules byte-for-byte into
  `crates/everystate/lib/` (`Graphs`, `Combinatorics`, `DyadicRationals`,
  `VectorClocks`, `SVG`, `IOUtils`) and lifted their verified pure subsets
  (`Graphs!{SimplePath, AreConnectedIn, IsStronglyConnected}` + plain ops,
  `Combinatorics!choose`, `DyadicRationals` + `LOCAL Reduce`,
  `VectorClocks!IsCausalOrder`, `SVG` builders + `NodeOfRingNetwork`, and
  `IOUtils!{atoi, zeroPadN}` — 48 compared native operators across 15
  embedded CommunityModules total).
- Added explicit per-operator refusal tables `JAVA_ONLY_LIBRARY_OPS`
  (`Combinatorics!factorial`, `SVG!NodesOfDirectedMultiGraph`) and
  `EXTERNAL_EFFECT_LIBRARY_OPS` (all 9 `IOUtils` file/env/process operators,
  refused directly and transitively through `SVG!SVGSerialize`), while keeping
  divergent operators (`BagsExt!FoldBag`, `Functions!IsInjective`,
  `FiniteSetsExt!kSubset`, `SequencesExt!{LongestCommonPrefix,
  ReplaceFirstSubSeq, ReplaceAllSubSeqs}`, `Folds!MapThenFoldSet`,
  `VectorClocks!CausalOrder`, `SVG!{SVGElemToString, PointOnLine}`) and
  unembedded modules (`CSV`, `Json`, `Statistics`) refused by name.

**Fixed**

- Localized `everystate` parity fixes in `crates/everystate/src/{stdlib.rs,
  community.rs}`: forcing finite `Value::LazyFcn` arguments in lifted
  sequence/graph/rational overrides; indexing `Graphs`/`UndirectedGraphs`
  nodes by `bsearch` position (instead of non-canonical `fmt(v)`) with
  short-circuiting matching TLC; empty-string handling in `SequencesExt!Reverse`
  and `IsSuffix` plus backward element comparison in `IsSuffix`; `gcd == 2^31`
  overflow error in `DyadicRationals!Reduce`; early overflow exit inside
  `Combinatorics!choose`; and BMP Unicode `Nd` decimal digit parsing in
  `IOUtils!atoi` matching Java `Integer.parseInt`.
- Fixed `crates/anabasis/src/tla.rs` call-graph collection so user-defined
  priming operators sharing a library/standard name (e.g. `Reduce(a) == a'`)
  still propagate `may_prime` to `TLCGet("level")`.

**Formats**

- No IR (v17), check report (v10), mutate report (v1), SARIF, or baseline format version changed.

### Linear-time `extract/` DAG memoization and `shared_db` class index (#185)

**Performance**

- Eliminated exponential `Rc` value-DAG re-traversals in `crates/anabasis/src/extract/`
  by adding per-query ABA-proof, cycle-safe, and frame-context-safe negative memoization
  (`with_taint_memo` / `memo_taint_false` with `taint_pinned`, `taint_min_cycle`, and
  1-based `taint_min_frame` tracking in `lookup_in`) across `value_reaches_db*` and
  non-cacheable `func_reaches_db_inner`, plus pointer-identity memoization across
  `mark_value_sites` (with `marked_funcs_pinned`), `value_contains`,
  `collect_mutable_ids`, `forget_random`, `nesting`, `object_may_change`,
  `make_dirty`, `split_first_cond`, `unwrap_cond_leaves`, `collapse_cond_to_unknown`,
  `Value::same`, `plain_data`, `plain`, and `eval_logical` (`Reaching` dedup).
- Eliminated `O(F^2)` full-project AST node scans in `class_field_db_written_exact`,
  `class_field_db_written`, `implementations`, `any_instance`, and
  `client_subclass_member` by indexing classes once per extraction (`Rc<ClassIndex>`)
  and sharing immutable `Rc<ClassIndex>` and `Rc<WriteSet>` across `extract_once`
  fixed-point passes (while keeping `ModuleGraph` rebuilt per pass).
- Added clean-origin regression and soundness tests in
  `crates/anabasis/tests/extract_perf.rs`. All 114 corpus projects produce
  byte-identical IRs with unchanged `everystate` and TLC verdicts.

**Formats**

- No IR (v17), check report (v10), mutate report (v1), SARIF, or baseline format version changed.

### Model-level state-space reductions (#93)

**Changed**

- Canonical havoc-only collapsing and intra-process deduplication (`HavocKey`,
  `check/model/compile.rs`): havoc-only processes sharing the same distinct
  `(StmtKind, parent)` set collapse to one stateless `idle -> idle` action per
  distinct key while preserving every original `Place`.
- User-promise `single_active_run` under subsumed havoc (`Model::single_active`,
  `check/model/compile.rs`, `check/tla.rs`, `check/report.rs`): enabled for
  user promises when `collapse && havoc.is_some() && providers.is_empty() &&
  !has_rewritten && set_later.is_empty() && has_stateful`, dynamically gated on
  `follow == values` so CEGAR refinement falls back to full multi-run checking.
- Dominated lock-free `in_tx` idle read bypass, read/lock-only process
  elimination (`drop_read_only_proc`), and live-statement pruning (`live_stmts`,
  `check/model/reduce.rs`, `check/model/compile.rs`): folds dominated guarded
  reads inside transactions (with explicit guards for `decimal` JS/SQL `NaN`
  semantics, `PCond::Elapsed`, and multi-row `needs_born`/`required_slot`),
  drops pure read/lock-only non-atomic non-lease processes, and drops unused
  transaction/born/set-later flags when no live action references them.
- Row-locked transaction prefix merging (`merge_row_locked_steps`,
  `check/model/reduce.rs`, `check/tla.rs`, `check/report.rs`): fuses
  non-mutating `LockRow` prefixes with mergeable continuations (bounded at
  `MAX_PRODUCT = 16`) into multi-`Micro::Run` actions when `rowLock = me`
  freezes all shared variables, enabling `all_txs_single_step` folding.
- Added `tests/state_space_reduction.rs` covering R1–R4, soundness guards, and
  `everystate` == TLC parity, with explicit soundness proofs and Cloud Run
  interleaved A/B benchmarks in `docs/model.md`.

**Formats**

- No IR (v17), check report (v10), mutate report (v1), SARIF, or baseline format version changed.

### Precision on common write shapes: conditional spreads, casts in `where`, and sync row helpers (#100)

**Added**

- Bounded conditional-object tracking (`Value::CondObj`, `MAX_COND_LEAVES = 8`)
  for conditional spreads in `data` and `where` (`...(cond ? { status: S } : {})`,
  `...(cond && { status: S })`, nested/multi-field spreads, and `cond ? { set: ... } : null`),
  collapsing non-model-sensitive spread keys without multiplying branches and
  falling back soundly to `to: "unknown"` / `havoc` + `uncovered` on unknown
  branches, computed keys, accessors, `__proto__`, mutated containers, or
  budget overflow.
- Cast/assertion unwrapping (`as`, `as const`, `<T>`, `!`, `satisfies`, type
  instantiations) across escape analysis, narrowing, and lookup paths, plus
  lifting of unambiguous non-opaque top-level `AND` compare-and-set and
  positive parent-relation filters onto `where` (never lifting `OR`/`NOT`,
  opaque `where`, or unsafe casts).
- Synchronous row-helper precision in `detach_unawaited`: pure `for..of` loops
  over already-fetched rows (zero DB statements) called without `await` no
  longer trigger false unawaited-DB `havoc` + `uncovered`, while unawaited
  `async` helpers (including sync wrappers returning them and `Promise.all`
  elements) drop fake synchronous `throw` guards and DB-reaching unawaited
  helpers stay `havoc` + `uncovered`.
- Three clean-origin corpus cases (`100a-order-conditional-spread`,
  `100b-payment-cast-where`, `100c-order-sync-row-helper`) with hand-written
  IRs, `everystate`/TLC parity, and real Postgres vitest + conformance
  scenarios, plus soundness negative suites in `tests/unrecognized.rs` and
  `tests/write_shapes.rs`.

**Formats**

- No IR (v17), check report (v10), mutate report (v1), SARIF, or baseline format version changed.

### `anabasis tla`: `POSTCONDITION`, `TLCGet("level")`, `TLCGet("config")`, and TLC registers (#158)

**Added**

- `anabasis tla` now runs `POSTCONDITION` / `POSTCONDITIONS` with TLC 1.8.0
  semantics: deferred postcondition validation (all configured postconditions
  validated before evaluation), constant-folding detection (skipping dynamic
  TLC operators, including through `LET INSTANCE`), variable-as-postcondition
  handling, and exact exit statuses across passing runs (0 / 10 / 255),
  non-finite liveness violations (1 on invalid postcondition, 13 otherwise),
  initial-state invariant/property violations (151 on invalid postcondition),
  and non-initial safety/deadlock/finite-liveness violations (12 / 11).
- `TLCGet("config")` now runs against TLC 1.8.0 on the deterministic BFS
  fields `.mode`, `.deadlock`, and `.worker` (preserving `-workers N` instead
  of dropping back to 1 worker); `.worker` under `-workers auto`,
  non-deterministic/machine-specific fields (`.seed`, `.fingerprint`,
  `.install`, bare record), and `SYMMETRY` uses stay refused by name.
- `TLCGet("level")` now runs with TLC 1.8.0 semantics (including primed
  `TLCGet("level")'` in `ALIAS`, `ENABLED`, and liveness, with trivial
  `LE::Bool(true)` tableaux matching TLC's lasso length) on specs that use
  TLC 1.8.0 features (embedded library modules, `ALIAS`, `POSTCONDITION`,
  `TLCGet("config")`), and on version-invariant positions of plain specs
  (`ASSUME`, `Init`, unprimed `Next`/`SPEC`/`ACTION_CONSTRAINT` without
  `PROPERTY`, single worker), while keeping version-divergent plain-spec
  positions and multi-worker search uses refused by name.
- Call-graph reachability in `crates/anabasis/src/tla.rs` (handling named
  `ASSUME`/`AXIOM`, `EXTENDS` vs `INSTANCE`-only modules, non-root `LOCAL`
  definitions, implicit `INSTANCE` substitutions, `!` subexpression selectors,
  and call-by-name priming through parameters/`LAMBDA`/parameterized
  `INSTANCE`) now ignores unreachable definitions (lifting
  `DieHard/MCDieHardest.cfg` to 133/149 `tlaplus/Examples` agreeing, 16
  refused, 0 differing), runs read-only `ASSUME` registers everywhere except
  `SYMMETRY`/`CONSTANT` substitutions, and runs mutable registers in
  `INVARIANT`/`CONSTRAINT`/`ACTION_CONSTRAINT`/`POSTCONDITION` with one
  worker while refusing mutable registers in `Init`/`Next`/`VIEW`/`PROPERTY`/
  `ALIAS`, under `-workers > 1` / `auto`, and `TLCGet("distinct")` in
  `INVARIANT` under `-workers > 1` / `auto`.

**Formats**

- No IR (v17), check report (v10), mutate report (v1), SARIF, or baseline format version changed.

### Declared scope: keep `set_later` fields whose setters remain reachable in scope (#107)

**Changed**

- Under a declared `[scope]` where an excluded entry point writes an entity,
  `anabasis check` now keeps each `set_later` field `f` when no excluded entry
  point can set `f` (via `write` `sets` or `havoc`) and some admitted
  unique-row `write` sets `f` along a proven-reachable zero-`set_later`-dependency
  path within the in-scope status graph (`crates/anabasis/src/check/scope.rs`,
  `docs/model.md`).
- Fields whose setters are out of scope, circular (self or mutual), dependent
  on a `set_later` lookup, dependent on an excluded status/field writer, or
  guarded by unverified control flow (`delivery`, `callback`, `related`,
  `match`, `cmp`/`outcome`, rolled-back/locked/`serializable` multi-step
  transactions, multi-bind `if`, bulk `Row::All` writes, or throwing
  unique-keyed child creates) are conservatively dropped, and the report note
  names only the dropped fields.

**Formats**

- No IR (v17), check report (v10), mutate report (v1), SARIF, or baseline format version changed.

### Trace conformance on rolled-back transactions (#89)

**Fixed**

- `anabasis conform` no longer skips `failed` events when reporting unmapped or
  no-step queries (`outside`), so a query inside a transaction rolled back by
  an unmodeled failure (Prisma error or forced crash `57P01`) that matches no
  IR statement or slice step is still reported as outside the IR while
  remaining excluded from projected steps and commit pauses.
- `Tracked::new` and `observe::rows` now skip `failed` events and isolate
  uncommitted transaction writes (flushing on `Commit` and discarding on
  `Rollback` or unclosed transactions), preventing rolled-back writes to unique
  lookup fields from polluting row attribution across transactions.

### Soundness for delegates in object properties and transaction-escaping closures (#73)

**Fixed**

- Database writes made through delegates stored in object properties, array elements, class fields, mutable containers/collections (`Map`/`Set`/`Array`), module globals (including cross-file and `export *` barrel namespace imports), or outer variables — as well as closures escaping `$transaction` or ambient `runInTx` — now emit `havoc` + `uncovered` instead of silently vanishing (Risk 1).
- Closed sibling silent-drop paths found in two clean-context soundness reviews: inactive ambient-context reads, non-parameter-property and side-effecting `new` constructors/field initializers, computed destructuring keys/rests, numeric object keys, overwritten read-only DB closures, side-effecting object/class/`Object.defineProperty` getters and setters (including inside `try`/`while`), detached `void` summaries that stash handles into caller arguments, `try/finally` using handles stored in `try`, and `??`/default handling on uninitialized non-container instances.

**Formats**

- No IR (v17), check report (v10), mutate report (v1), SARIF, or baseline format version changed.

### Table-driven mutation site discovery (part of #165)

**Changed**

- `anabasis mutate` now discovers and mutates write, read, count-returning,
  `unique_where`, transaction, raw-query (`raw_template` and `raw_text`),
  options (`where`, `data`, `skip_duplicates`), filter (`in`, `and`/`or`/
  `negate`), write (`set`), and result-count (`[results] count`) sites from
  the project's data-access table (`TableAccess`) instead of hardcoded Prisma
  spellings, keeping SQL/Postgres lock syntax (`SELECT ... FOR UPDATE`,
  `pg_advisory_xact_lock`) clearly separated as database-level syntax.
- For Prisma projects, this also picks up table-modeled `updateManyAndReturn`,
  `$queryRawUnsafe`, and `$executeRawUnsafe` sites while preserving exact
  mutants and verdicts across every corpus twin.

**Added**

- `anabasis::mutate::{generate_with_data, check_mutants_with_data, mutate_project_with_data}`
  so callers and tests can run `mutate` against any `TableAccess` without
  ORM-specific code in `mutate/`.

### `anabasis tla` string-ordering parity with TLC (#156)

**Fixed**

- The built-in checker (`crates/everystate`) now reproduces SANY's two-phase
  `EXTENDS`-first DFS token interning order before unquoting string literals
  in post-order topological dependency order: SANY pre-module built-ins and
  parser internals, lexed numeric/operator/quoted tokens (preserving exact
  `---- MODULE` whitespace without interning `MODULE` separately), native
  standard modules (`Naturals`, `Integers`, `Sequences`, `FiniteSets`, `TLC`,
  `Bags`), and TLC's post-SANY startup strings.
- Plain specs (and `anabasis check` models) follow TLC 1.7.4's interning
  order; specs that load embedded library modules or use `ALIAS` enable
  TLC 1.8.0's `_TLCTrace` / `TLCExt` interning order, matching TLC 1.7.4
  and TLC 1.8.0+lib across `CHOOSE`, `AntiFunction`, `FoldFunctionOnSet`,
  and `-workers` runs with 0 regressions on the corpus and `tlaplus/Examples`
  (132/149 agree, 17 refused, 0 differ).

### Sound CFG and checker reductions for `try/catch`-heavy entities (#113)

**Changed**

- Added sound local CFG and action reductions in `anabasis check` (`docs/model.md`):
  exact pruning of statically impossible post-outcome branches and empty `known`
  narrowings, backward/forward `known`-reset tightening when every future write
  filter is covered, unobserved non-narrowing read bypass with precision guards,
  strong-bisimulation PC merging, idle-subsumed PC collapse, and folding of
  single-step committing transactions so `committed`/`rowLock` are omitted when
  no transaction stays open across steps or rolls back a write in the same step.
- Processes whose every action transitions `idle -> idle` with no retained local
  state are emitted as stateless actions without `p{pid}` variables or `Sym`
  permutations, preserving `model.procs` action order in `Next`.
- Built-in status models with subsumed `Havoc` and no providers use a single
  active stateful run (`active` + single-record `p{pid}`), replacing the
  exponential Cartesian product across stateful entry points with linear
  `O(sum L_i)` exploration.
- On Cloud Run (`--type large`, 9 vCPU, release builds, default 60 s budget,
  5–7 interleaved A/B trials, 0 errors, exact `everystate`/TLC parity on
  states, verdicts, and findings):
  - `.github/scripts/catch-project.py` issue shape (`--services 1 --throws 2 --depth 1 --tries 1`):
    `M = 3` dropped from `1,728` to `5` states (`0.585 → 0.011 s`, 53.0× faster,
    identical verdicts/findings); `M = 8` moved from `too-large` (>60 s) to
    real verdicts in `0.020 s` (`18` states; TLC `1.095 s`), and `M = 40`
    finished in `0.060 s` (`66` states; TLC `1.377 s`).
  - `.github/scripts/catch-project.py` default shape (`--services 1 --throws 6 --depth 2 --tries 2`):
    `M = 1` dropped from `2,264` to `838` states (`0.522 → 0.137 s`, 3.81×
    faster, identical verdicts/findings); `M = 8` moved from `too-large` (>60 s)
    to real verdicts in `0.465 s` (`1,098` states; TLC `2.638 s`).
- All 108 corpus projects (54 fixed + 54 buggy, including #98 and #99) keep
  identical verdicts, findings, and traces on `everystate` and TLC.

**Formats**

- No IR (v17), check report (v10), SARIF, or baseline format version changed.

### Mutate report v1, score threshold, cheap `--entity` filtering, and per-mutant `tsc` (part of #165)

**Added**

- Score threshold for `anabasis mutate` exit status via `--min-score <PERCENT>`
  and `[mutate] min_score` in `anabasis.toml` (CLI overrides config; percentage
  in `[0, 100]`, rejected at boundary with exit `2`). Adds an optional
  `threshold` object (`min_score` in `[0.0, 1.0]`, `met: true | false | null`)
  in JSON and a `Threshold:` line in text output; keeps default behavior
  unchanged when omitted.
- Opt-in per-mutant TypeScript type checking via `--typecheck[=off|auto|on]`
  and `[mutate] typecheck` in `anabasis.toml` (default `off`). Discovers
  `node_modules/.bin/tsc` walking up ancestors (or `tsc` on `PATH`), verifies
  the unmutated project first, runs `tsc --noEmit` inside a temporary overlay
  outside the user's source tree (never modifying user files on disk), and
  classifies type-broken mutants as `invalid`.

**Changed**

- Under `--entity`, `anabasis mutate` no longer builds or budgets unselected
  entities in its over-budget slice cache, skips compiling selected models when
  an IR-level dependency check proves a mutant cannot affect any selected
  entity, and classifies mutants whose IR diff cannot be read by any excluded
  entity either as `not_covered` (while preserving `unknown` whenever an
  excluded entity may read the mutated code).

**Formats**

- `mutate`: `0` -> `1`. Promoted `anabasis mutate --format json` to a versioned
  format in [`docs/formats.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/formats.md#mutate-report) with pinned key
  paths (`tests/fixtures/mutate-v1.keys`) and optional top-level `threshold`
  (`min_score`, `met`).

### NestJS DI providers and callback arguments (#66)

**Added**

- NestJS dependency-injection module-graph resolution for `@Module({ providers, imports, exports })` (including re-exported modules, single-token re-exports, and `@Global()`), `useClass`, `useExisting` (scoped to the declaring module), safe `useValue` instances, and pure `useFactory` expressions (constructing safe instances, returning closures, or branching over injected providers), with custom `@Inject(TOKEN)` tokens (string, symbol, const, and abstract classes) capped at `MAX_CALLEES = 8`.
- Resolution of callbacks and closures passed as arguments (preserving captured lexical environments, `fn.bind` receivers across `.call`/`.apply`, closed options objects with safe methods, and known tuple spreads) within the 8-target budget.
- Two clean-origin corpus cases (`43-order-di-tokens` and `45-job-callback`) with buggy/fixed twins verified on everystate, TLC, and Postgres 18 (`expectConformance`).

**Changed**

- Dynamic or incomplete DI graphs, DI `useValue` object-literal singletons, overloaded or non-trivial constructors, late-bound or escaping callbacks, spread-tail `.call`/`.apply`, and choices exceeding 8 targets stay `havoc` + `uncovered` so no call is silently dropped.

### Next concurrency mutation operators and over-budget slice skip (part of #165)

**Added**

- Six concurrency mutation operators in `anabasis mutate`:
  `drop-status-check` (removes early-exit status `if` guards),
  `drop-count-check` (removes or unguards `count` checks after
  `updateMany`/`createMany`), `widen-status-list` (adds a missing enum
  status to `status: { in: [...] }`), `change-lock-key` (diverges an
  advisory lock key), `drop-idempotency-marker` (removes a
  `skipDuplicates` deduplication marker and its paired check), and
  `move-write-after-commit` (moves an awaited write inside an ambient
  transaction wrapper into its `afterCommit` callback).
- `unwrap-transaction` now also unwraps transaction calls opened through
  configured and ambient `[transactions] wrappers`.

**Changed**

- `anabasis mutate` no longer re-checks models that already went over their
  budget on the unmutated original project; affected mutants still report
  `unknown` with the same reason while in-budget models of the same mutant
  still run.

### `anabasis tla` pre-check and parsing parity with TLC (#160)

**Fixed**

- SANY textual-order scope checking in the built-in checker now rejects
  duplicate or shadowed declarations, definitions, operator/instance
  parameters, bound variables, `LAMBDA`/`\EE` bindings, `LET` definitions,
  `RECURSIVE` declarations (missing, trailing, or arity mismatch), fixed
  TLA+ operator redefinitions/declarations, and colliding unnamed `INSTANCE`
  imports with TLC's semantic error exit status (`150`) instead of giving a
  verdict.
- Lexing now stops at the closing `====` of the first top-level module so
  trailing notes or unbalanced quotes after `====` are ignored as in TLC
  instead of failing with `"Unterminated string"` (`150`).
- Pure constant-level `INVARIANT` definitions evaluating to `FALSE` (or
  non-boolean configuration constants / non-literal constant expressions)
  now stop during setup with `"The invariant of <name> is equal to <val>"`
  (exit `151`), matching TLC 1.7.4 and 1.8.0 instead of reporting a state
  violation (`12`) or passing on an empty `Init`.
- `anabasis tla` now refuses local `.tla` files named like TLC built-in
  Java-overridden modules (`AnySet`, `TransitiveClosure`, `_TLCTrace`,
  `_JsonTrace`, and unused `TLCExt.tla`/`_TLCTrace.tla` next to a spec),
  while keeping root `TransitiveClosure.tla` specs without `Warshall`
  running as on TLC.

### Collapsed havoc-only scaling and shared slice processes (#110)

**Changed**

- Collapsed havoc-only processes no longer emit `Places(at)` / `Expand(evs)`
  in TLA+: the model raises each step's compact place token (`*<pid>.<stmt>`)
  directly, and Rust expands tokens back to every distinct place when reading
  checker output, keeping the first trace per `(kind, at, from, to)` event.
  Generated `.tla` modules and checker step cost stay constant as the number
  of collapsed havoc-only processes K grows.
- `check::Slice` shares kept processes across slices via `Arc<Process>`
  instead of cloning every kept process whole into each slice, materializing
  `Ir` lazily only for callers of `Slice::ir` / `Slice::processes`.
- On Cloud Run (`--type large`, 9 vCPU, release builds, 5–7 interleaved A/B
  trials, 0 errors, identical verdicts/states/findings/places):
  - Non-subsumed collapsed havoc-only `Payment` built-in verdicts (`M = 6`,
    1 in-transaction havoc, `instances = 1`, 2,688 states): `Payment` model
    time stayed flat at 1.357 / 1.401 / 1.459 s across `K = 1 / 20 / 100`
    (vs 1.357 / 5.055 / 25.882 s on `origin/main`, 17.7× faster at `K = 100`).
  - Large-IR `check --entity Payment` (`M = 8`, 3 slices): peak RSS dropped
    from 246.1 to 154.8 MB (−37.1%) at `K = 430` and from 463.5 to 280.0 MB
    (−39.6%) at `K = 860`.
- Corpus and `havoc-places` verdicts, state counts, findings, and traces are
  unchanged on both `everystate` and TLC.

**Formats**

- No IR, check report (v10), SARIF, or baseline format version changed.

### Generic entry-point shapes recovered (#150)

**Added**

- Generic mode (`[entry_points] mode = "generic"`) now extracts six real-world
  TypeScript entry-point shapes that #136's review collapsed to `uncovered`/havoc:
  1. Method shorthands in exported objects (`export const h = { async go() {} }`),
     keeping `this` and `super` as havoc.
  2. Nested exported objects (`{ sub: { go: () => ... } }`), local object
     aliases, and `Object.freeze(...)`.
  3. Functions handed to pure pass-through or external non-data-access wrapper
     calls (`export const h = asyncHandler(async (...) => ...)` and curried
     wrappers with inert literal arguments).
  4. Exported class expressions and aliases of them.
  5. Aliases of overloaded functions and public class fields holding functions
     (`cancel = doCancel`).
  6. Parameters typed as a union holding classes (with optional nullish) or a
     destructured object type holding classes, resolved member-by-member while
     keeping `any`, untyped, merged interfaces, `...rest`, non-destructured
     object types, and unresolvable defaults as havoc.
- Six clean-origin corpus cases (`150a-booking-object-shorthand` through
  `150f-payout-union-destructured`) with buggy/fixed twins verified on both
  everystate and TLC.

**Formats**

- No IR or report format version changed (IR stays v17).

### Fail-fast `init`, starter `anabasis.toml`, and entity suggestions (#49, #51, #52)

**Added**

- `anabasis init` writes a starter `anabasis.toml` when absent, with a
  commented section per model that has a `status` enum listing its statuses
  (nothing guessed as terminal), prints it with the other `wrote` lines, and
  leaves an existing `anabasis.toml` untouched (#52). The README quickstart's
  step 3 uncomments the terminal statuses in that file.

**Changed**

- `anabasis init` refuses a directory without `prisma/schema.prisma` (or a
  non-directory path) before writing anything, exiting 1 with a message naming
  the project root (#49).
- An unknown entity in `anabasis.toml` lists the models in
  `prisma/schema.prisma` that have a `status` enum (or says none does) and
  suggests `did you mean <Model>?` when one is close (#51).

### `anabasis check` says when there is nothing to check (#50)

**Changed**

- When a check report has no entity and no promise (and no slices skipped by
  `--changed` or `--entity`), the text report prints one line explaining that
  nothing was checked: no model with a `status` enum field, and no promise in
  `anabasis.promises.ts`. Exit code stays 0, `--changed` empty runs keep their
  `Unchanged ..., not checked` message, and JSON and SARIF formats are
  unchanged.

### Stryker for TLA+: the design and a first prototype (#147)

**Added**

- `anabasis mutate <project>`, a prototype: it plants one small
  concurrency bug at a time in the project's TypeScript, checks the
  promises on each mutant with the built-in checker, and reports the score
  and every mutant no promise noticed. Four operators: `drop-status-guard`
  (the status condition of a conditional write), `relax-conditional-update`
  (another condition of it), `drop-row-lock` (a `FOR UPDATE` or advisory
  lock statement) and `unwrap-transaction` (a `$transaction` callback run
  on the plain client). `--operator` and `--entity` narrow a run,
  `--format json` prints the report. Nothing is written to the project: a
  mutant is read from memory.
- A mutant is `killed` only by a finding the original does not have. One
  whose code the extractor does not follow is `not_modeled`, one that does
  not parse is `invalid`, one whose model went over its budget is
  `unknown`: none of the three is ever counted as killed or as survived.
- [`docs/stryker.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/stryker.md): the operators, how a mutant maps
  to the promises that cover it, the statuses, the score, the report, and
  the numbers on the corpus twins.

**Formats**

- The mutate report opens with `"mutate": 0`: a prototype's format, which
  may change without a version. No other format changed.

### `watch` holds a steady memory (#141)

**Fixed**

- The built-in checker frees what a run allocates when the run ends. It kept
  every parsed model, definition and evaluator until the process exited (it
  was written as a command that checks once), so `anabasis watch` grew about
  0.5 MB of resident memory per checker run: about 100 MB over 220 saves of
  corpus case 02, now under 1 MB, with the heap back to the same bytes after
  every check. A single `check` gave the memory back at exit and is unaffected;
  its reports and its time are unchanged. `anabasis tla`, one check per
  process, runs as before.

### What the havoc step breaks is reported once (#143)

**Formats**

- check report **v10**: in a model whose havocs run as one step, what that
  step breaks is one finding with the places it stands for, instead of one
  write finding per place with a counterexample per place and transition.
  For a built-in promise it is a finding of the new kind `havoc`, with
  `places` (each with `process`, `at`, `via`, `function` and, with a
  baseline, `baseline`: one mark per transition) and `transitions` (each
  with one `trace`, shown at the first place); for a user promise, a
  finding with `places` and one `trace` in place of `at`. Per place it
  says what v9 said: a reader repeats the transitions for each place
  ([`docs/formats.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/formats.md), "Findings of the havoc step"). A
  report with no such finding differs from v9 in its version alone.
- watch line **v4**: its `report` is a check report v10.

**Changed**

- `check` no longer builds a counterexample for every havoc place. On the
  `performance` job's large project (430 routes of 8 calls the extractor
  cannot follow, 3,440 havoc places), `check --entity Payment --format
  json` writes 4.3 MB instead of 80.2 MB, peaks at 252 MB instead of 434 MB
  and takes 4.5 s instead of 45.2 s (medians of 7 interleaved runs per
  side, release builds on 4 cores of an 8 vCPU machine; what is left is
  building and checking the three models). Both sides report the same
  3,440 places under each of the five violated promises, with the same
  96,320 transitions and counterexamples.
- The text report, the SARIF log (results, messages, code flows,
  fingerprints, `baselineState`) and `anabasis.baseline.toml` are what they
  were, byte for byte: every havoc place is still a finding of its own
  there, one per place and transition in the baseline.
- For a user of the Rust library: `check::report::Finding` has the variant
  `Havoc`, `UserFinding` is an enum (`Step`, `Havoc`), and
  `PromiseReport::per_place` and `UserReport::per_place` give one finding
  per place.

### A lock outside a transaction holds nothing (#162, #163)

**Fixed**

- A `lock` statement (`row` or `key`) outside a transaction no longer holds its
  lock for the rest of the run: it waits for the lock when the model has
  transactions and holds nothing once its step ends. Before, an `update` that
  changes nothing tracked (taken as a row lock) outside a transaction still
  serialized with concurrent transactions in the model, passing a write skew
  such as case `34-job-claim-parent-filter` without `claim`'s transaction
  (#162).
- A `lock` statement in a model with no transactions no longer emits
  undeclared lock variables or `Free` (`Unknown operator: Free`, #163), such
  as case `07-subscription-pause` with `pause`'s status filter removed.

### `anabasis tla` runs the TLAPS library, CommunityModules and `ALIAS` (#153)

**Added**

- `anabasis tla` runs specs that extend the TLAPS library (`TLAPS`,
  `NaturalsInduction`, `WellFoundedInduction`, `FiniteSetTheorems`,
  `SequenceTheorems`) and nine TLA+ CommunityModules modules (`Functions`,
  `Folds`, `FiniteSetsExt`, `SequencesExt`, `UndirectedGraphs`, `Bitwise`,
  `BagsExt`, `Relation`, `FunctionTheorems`), which the checker embeds from
  tlapm 0678a13 and CommunityModules 202612012002. Of the operators the
  checker replaces with native code, the 10 compared with TLC run; reaching
  one of the other 38 is refused by name. On tlaplus/Examples, 132 of 149
  models now give TLC's answer (was 101), 17 are refused, none differs
  ([`docs/tla-parity.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/tla-parity.md)).
- `ALIAS` runs, as on TLC 1.8.0, when it names a record written in the
  spec.
- Text after a module's closing `====` is no longer scanned (TLC ignores
  it): a decimal in a note there refused the spec.

**Changed**

- `anabasis tla` refuses a module written inside another, and a spec named
  like a standard module or a module the checker has native code for: the
  checker did not load or run them as TLC does.
- `anabasis tla` refuses four more things it gave a verdict on, each measured to
  differ from TLC: a `VIEW` together with a `PROPERTY` (another
  counterexample length), a theorem named in the configuration (TLC exits
  151), a `TLCGet` or `TLCSet` in an indented definition written after an
  invariant (it was read as part of the invariant; TLC fails to rebuild the
  counterexample), and a file named like a standard module next to the spec
  (TLC loads it, the checker does not).
- `TLCGet("level")` is refused with its own reason: TLC 1.7.4 and TLC 1.8.0
  give different levels.
- The modules `CBOR` and `GraphViz` are refused also with a file of that
  name next to the spec: TLC with the CommunityModules jar replaces their
  operators with Java.
- The checker goes on, as TLC 1.8.0, when the `ALIAS` of a configuration
  names what the spec does not define, and prints `_ALIASEvalError` with
  each state (it stopped with status 151).
### Cleanup before Stryker (#146)

No behaviour changes: every IR, generated model, verdict, trace, state
count and report is what it was, on everystate and on TLC.

**Changed**

- `extract/interp.rs` and `check/model.rs`, past 5,000 lines each, are the
  directories `extract/interp/` and `check/model/`, split along their
  seams; one-caller wrappers and duplicated walkers in them are collapsed.
- The `Framework` trait, its generic-mode wrapper and the `DataAccess`
  trait are gone: each had one implementation, and no per-framework adapter
  is planned. `adapter/framework.rs` holds one `Framework` whose NestJS
  names are a table, with generic entry points as a flag;
  `adapter/table/`'s `TableAccess` is what the extractor calls.
- For a user of the Rust library (the command line is unchanged):
  `anabasis::adapter::nestjs` is `anabasis::adapter::framework`,
  `adapter::Framework` is a struct, not a trait, and `ir::CmpOp::holds` and
  `ir::CmpOp::symbol`, which nothing used, are gone.

### Entry points without a framework adapter (#136)

**Formats**

- IR **v17**: a trigger kind `exported`, for an entry point generic mode
  found. Every v16 IR is a v17 IR; no corpus IR changed but its version.
- check report **v9**: `entry_points`, every entry point with its trigger,
  location and `found_by` (`framework` or `generic`).
- watch line **v3**: its `report` is a check report v9, with
  `entry_points`.

**Added**

- `[entry_points] mode = "generic"` in `anabasis.toml`: every exported
  function and every public method of an exported class that reaches the
  database is an entry point, with no framework adapter; NestJS stays a
  precision layer. A `[scope]` pattern `{ trigger = "exported" }` matches
  them. Corpus case 136, a plain Express app.

### Hand-written TLA+ specs on the built-in checker (#145)

**Added**

- `anabasis tla Spec.tla -config Spec.cfg [-deadlock] [-workers N]` runs a
  hand-written spec on the built-in checker with TLC's output and TLC
  1.7.4's exit statuses, a drop-in for TLC in CI (README, "Replacing TLC in
  CI"). The same verdict, distinct states and counterexample length as TLC
  on every corpus model and on 101 public specs from tlaplus/Examples
  ([`docs/tla-parity.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/tla-parity.md)); what it cannot promise
  that for (CommunityModules, TLAPS, what TLC 1.7.4 does not run such as
  `TLCExt`, `Reals`, Unicode and `ALIAS`, values that change between TLC
  runs, other TLC options) it refuses by name with status 255, never with a
  verdict.

**Changed**

- The checker exits 255, as TLC 1.7.4, for a configuration file that is
  missing or does not parse (was 151, which TLC gives for a configuration
  that names what the spec does not define), and for one it cannot read
  (was read as empty, and the run reported no error).
- `SubSeq` of a string with bounds outside it is an error, as in TLC
  (was clamped).

### Callees chosen at run time (#66, function values)

**Formats**

- check report **v8**: a top-level `calls` counts the call sites the
  extractor went through by what they ran: `one` project function, one of
  `several` chosen at run time (each followed as an alternative), or
  `havoc`. The text report prints the same line.
- watch line **v2**: its `report` is a check report v8, with `calls`.

**Added**

- A call on a value the code picks at run time among values it names
  (`cond ? this.a : this.b`, `this.x ?? this.y`, `a || b`, a factory's
  several `return`s, `STRATEGIES[key]` on a constant map of strategy
  objects) runs each target as an alternative of the IR instead of
  "anything may happen". A factory that may fall off its end gives
  `undefined`, and the call on it throws; a method call on a key the map
  lacks throws too. Corpus cases `44-payment-strategy-map` and
  `126-payout-rail-choice`, whose fixed twins were false alarms.

### The model checker in the repository (#134)

**Changed**

- everystate, the model checker, is built into anabasis: its source, from
  upstream v0.4.6 (MIT, copyright Matt Carey), is the crate
  `crates/everystate`, which `check` and `conform` call as a library.
  `check` no longer needs everystate on `PATH` or Node; every corpus report
  is the same as with the everystate 0.4.4 binary, and the same as TLC's.
  `NOTICE` carries its license.
- The npm package no longer depends on `everystate`, and the release ships
  no everystate binary; it publishes the checker crate with anabasis, as
  `anabasis-everystate`.

**Removed**

- `ANABASIS_EVERYSTATE`.

### Writes and calls that reach only what they touch (#120, #124)

**Fixed**

- A write that names no property (`target[key] = v`, a destructuring swap,
  `Object.assign`, `Reflect.set`) no longer makes every property of every
  read untrusted when its target is a local bound once to a new object,
  array or collection; `this` written so, or handed to a call, in a
  constructor, field initializer or static block of a class that extends
  nothing no longer puts in doubt the fields of every class (and every
  method of the client's subclass), only those of the classes in its line.
  In any other method it still does (#130).
- Handing a field of a read or an input to code the extractor cannot follow
  (`logger.log({ id: event.id })`) no longer drops the names of every other
  field: only what lies below that field is unknown, and the field itself
  still names a row but is no longer a number. A field of a read handed out
  (a `Decimal`, a `Date`), and the object a method the extractor does not
  follow is called on, are unknown after. Corpus case 99's `onFailure` write
  now names its row.

### Write summaries for work started with `void` (#125)

**Formats**

- IR **v16**: `havoc` takes an optional `fields`, a write summary: only
  these tracked fields of rows of the entity that exist may change. Every
  v15 IR is a v16 IR; no corpus IR changed but its version.

**Fixed**

- `void this.service.method()` outside a transaction (an after-commit hook
  that notifies, an outbox, a retry that starts the delivery again) is the
  method's write summary instead of a havoc of every entity: a promise on
  fields the work does not write is no longer broken there. Corpus case
  `125-order-after-commit-notify`, whose fixed twin was violated at the
  hook.

### `extract` on try blocks nested across calls (#115)

**Formats**

- IR **v15**: `block` and `leave` operations. Where two paths of the code
  join again (after a `return` on one side of an `if` whose other side goes
  on, after a catch), what follows is written once inside a block the
  paths leave, instead of copied into each. Every v14 IR is a v15 IR; no
  corpus IR changed but its version.

**Fixed**

- `extract` no longer blows up on `try` blocks with an early return in a
  row, nested across inlined calls, or around catches that call into more
  `try` blocks: the body and the catch of such a `try` are written once.
  On a generated project of 6 queue consumers with that shape
  (`.github/scripts/consumer-project.py`), 2007970 aborted at the 3 GB
  limit; now it extracts in tens of milliseconds. The `performance` job
  runs it next to #111's project, whose IR is 11 times smaller (peak 461 MB to 89 MB).

### `extract` on catch-heavy code (#111)

**Fixed**

- `extract` no longer blows up on `try` blocks with early returns or nested
  in one another: the catch is written once there, with the same runs, so
  the IR grows linearly with the throw points of a `try`. On a generated
  project of 320 methods (`.github/scripts/catch-project.py`), 1.5 s and
  461 MB, where #108 was killed at 60 s past 3.3 GB. The `performance` job
  runs it with a time and memory limit. No format changed, no corpus IR
  changed.

### v1.x, catch paths around database work and the client's own transaction wrapper (#99, #98)

**Added**

- A `try/catch` around database work is modeled: the catch is taken from
  every place an exception can leave the `try`, a transaction it leaves
  rolled back. Corpus case `99-order-consumer-catch`.
- A transaction wrapper that is a method of the project's `PrismaClient`
  subclass, with an after-commit queue and its async-local store in
  another module, is followed, and its hooks run after the commit. Corpus
  case `98-payment-client-subclass-tx`. No format changed.

### v1.x, a declared scope of entry points (#102)

**Formats**

- Check report **v7**: `scope` on an entity's or a user promise's report
  when `anabasis.toml` declares one: `in_scope`, `out_of_scope`, and
  `excluded`, the entry points out of scope that the model would otherwise
  keep (`process`, `trigger`, `at`, `writes`). Absent with no scope.

**Added**

- `[scope]` in `anabasis.toml`: `include` and `exclude` lists of entry
  points by `class`, `method`, `route` or `trigger` kind, applied before
  slicing. Every verdict says what it covers, and every entry point out of
  scope that touches the rows a model holds is listed, never dropped in
  silence. No scope, or an empty one, changes nothing. See
  [`model.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#declared-scope).
- Corpus case `52-payment-admin-scope`: a back-office override that sets
  any status breaks `terminal-is-final` on both twins; with the back office
  out of scope only the webhook's late failure does.

### The loader on a real monorepo (#96, #97)

**Fixed**

- The Prisma schema may hold `/* ... */` and `/** ... */` comments; they
  change nothing in the IR.
- `paths` aliases resolve, through the `tsconfig.json` that owns each file:
  solution-style roots with `references` and package configs that extend a
  base config, as in Nx workspaces. Before, no alias resolved and the code
  behind one was not covered.

### v1.x, a budget per model and a performance job (#92)

**Formats**

- Check report **v6**: the verdict `too-large`, for a promise whose model
  went over its budget before it was explored. No field changed.

**Added**

- `[check.budget]` in `anabasis.toml`: `seconds` (60) and `states`
  (5,000,000) per model, `total` (100) for the whole check, and `exit` (3),
  the exit code when a model is too large and nothing is violated. A model
  over its budget is stopped and reported as too large, not covered, never
  as a pass. See [`model.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#the-budget).
- The `performance` CI job: `check` on a generated project of 32 entities
  and 224 processes, within 120 s, with the time in the job summary and in
  [`model.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#performance).

### v1.x, liveness promises (#26)

**Added**

- Corpus case `41-payment-failed-refunded`: FAILED and its refund in two
  autocommit statements; the scenario kills the run between them on
  Postgres (`Pause.crash()` in the harness) and the provider's redelivery
  cannot repair it. No format changed.
- Liveness promises answered in [`model.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#promises-about-what-happens-later):
  with runs that may die and nothing that has to start, they are
  `promise`s on the committed row.

### v1.x, unique constraints (#41)

**Formats**

- IR **v14** (on top of #40's v13): an entity whose rows a promise counts
  or totals carries `keys` (its unique keys, without those made only of
  generated ids), and a `create` carries `on_conflict: "skip"` for
  `createMany({ skipDuplicates: true })`. See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v13-and-why).

**Added**

- The schema parser reads `@@unique([...])` and `@@id([...])`, composite
  ones included; a key of one field names a row as `@unique` does.
- `createMany` whose rows are written out is one create per row instead of
  havoc.
- A related row whose unique key is its foreign key alone is at most one
  per promise row: a second create fails (its run stops) or, with
  `skipDuplicates`, inserts nothing and goes on. Corpus case
  `32-refund-unique`.

### v1.x, locks on a parent row (#36)

**Added**

- `FOR UPDATE` of a parent row through a required foreign key read from an
  entity's row (`payout.transferId`) is kept as a lock on a key, so writes
  of a child's status that all lock its parent first are no longer reported
  as races; `conform` reads such a lock as a step of that row. Not when code
  may change the foreign key, or when it may be null. Corpus case
  `48-payout-parent-lock`. No format changed.

### v1.x, promises over related rows (#40)

**Formats**

- IR **v13** (on top of #42's v12): a count term may filter its rows
  (`where`), and a new term totals them, `{"sum": R}`, with `R` =
  `{"entity", "field", "where", "of"}`; and the code's `count` and `aggregate({ _sum })` of a tracked
  model are the new operation `aggregate`. See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v12-and-why).

**Added**

- `rows<Model>((c) => c.fk === row.id && ...)` in promises, with
  `.count()`, `.sum((c) => c.field)`, `.every(test)` and `.some(test)`,
  declared in `anabasis.d.ts`; anything outside the subset is an error at
  its file:line. The model keeps, per term, a number on the promise's row:
  creates and writes of related rows add to it without a lock on the row,
  pending until their transaction commits, in a step of its own. `conform`
  lists these promises as not checked. Corpus cases `29-ledger-double-post`,
  `30-job-batch-complete`, `31-transfer-lock-parent`.


### v1.x, write filters on a related row and fields read by `findMany` (#42)

**Formats**

- IR **v12** (on top of #45's v11): a `write` carries `related` (filters on
  a row it relates to by a foreign key); a `read_many` carries `match` and
  `exact`; a condition may be `{"some": list, "in": [...]}`; a promise's
  field term may carry `via` (a foreign key it reads through); a row `lock`
  may carry `throws`. See [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v11-and-why).

**Added**

- A write whose `where` filters on a related row (`queue: { status: ACTIVE
  }`) is followed: the model reads that row in a step of its own, at the
  statement's snapshot and without its lock, as Postgres does
  ([`model.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#a-related-row)).
- A promise may read the status of the row a required relation names:
  `promise<Job & { queue: Queue }>(name, (j) => j.status !== RUNNING ||
  j.queue.status !== PAUSED)`. The model holds that row next to the
  tracked one.
- `rows.some(...)`, `rows.filter(...).length > 0` and `rows.every(...)` over
  a `findMany`, when the predicate tests the row's status.
- An `update` of a row by id whose `data` changes nothing tracked, but
  surely sets a column, is a row lock.
- Corpus cases `33-job-queue-paused` and `34-job-claim-parent-filter`.

**Fixed**

- A write of no one row outside a transaction, in a model of several rows,
  committed every row, another transaction's uncommitted write included; it
  now commits the rows it wrote.
### v1.x, outbox causality and external calls as events (#45)

**Formats**

- IR **v11** (on top of #43's v10): a process fed by an outbox carries
  `delivery` (the outbox entity, the parameter holding the row, the filter);
  a `create` may carry `tags` (text fields a delivery filters on, set to a
  literal); new operations `claim` (an insert that skips a duplicate key,
  with the bind saying whether it inserted) and `call` (a call a promise
  counts, with the argument fields it reads); a promise term may be
  `{"count": {entity, field}}` or `{"calls": {target, row, match}}`. See
### v1.x, promises about a step and about history (#43)

**Formats**

- IR **v10** (on top of #38's v9): a promise may have `"kind": "step"` (every step that changes
  the committed row), a field term in a step names `"row": "before"` or
  `"after"`, and `holds` gains `{"ever": e}` (the row's past). `fields` also
  holds the `Int` fields a write's filter tests when the write changes what
  a promise names. See [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v9-and-why).

**Added**

- `step<Row>(name, (before, after) => ...)` and `ever(row, (r) => ...)` in
  `anabasis.promises.ts`, checked with one history boolean per `ever`, only
  in the models that use it ([how](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#steps-and-history)).
- Corpus case `35-job-step-history`.

### v1.x, `Decimal` fields in promises (#38)

**Formats**

- IR **v9**: an entry of `fields` may be a decimal, `{"name", "at",
  "type": "decimal", "scale"}`, and a value or a promise term may be a
  decimal literal, `{"dec": "10.5"}`, exact, or a sum or difference,
  `{"plus": [a, b]}` / `{"minus": [a, b]}`. See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v10-and-why).

**Added**

- `delivers(Consumer.prototype.handle, outbox<Row>(m => ...))`: the consumer
  runs only for a row of the outbox a committed transaction wrote, with
  that row's fields, at least once; a consumer with no `delivers` stays
  free ([`model.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#outbox-causality-and-calls-as-events)).
- `rows<Child>((c) => c.fk === p.id).count()` and `calls(fn, (c) => ...)` in
  promises: counts of related rows (committed with their transaction) and
  of calls to a function that leaves the process (no rollback undoes one).
- Idempotency markers: `createMany({ data: [{ key }], skipDuplicates: true })`
  on the delivered message's id waits for another run's uncommitted insert
  and inserts nothing after a committed one.
- Corpus cases `37-order-outbox-ship` and `38-job-paid-call`.
- Promises over `Decimal` fields (`w.balance.gte(0)`), checked on scaled
  integers; Decimal.js comparisons, `.plus`, `.minus`, `.negated()` and
  `new Prisma.Decimal(x)` in the code; conform reads decimals exactly and
  counts in the coarsest unit the trace allows; corpus case
  `27-wallet-decimal`.

### v1.x, several rows, foreign keys and symmetry (#39, #23)

**Formats**

- IR **v8** (on top of #36's v7): entities carry `relations` (foreign keys to other entities);
  the models a promise's relation points at, and theirs, are entities; a
  `create` and a write set relations in `set`; a `read` carries `match`
  and `exact`; a promise over two rows carries `rows`, and its field terms
  `row`. See [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v7-and-why).
- Check report **v5** (was 4, from #72): every entity and user promise
  report gains `growth` (row bound, symmetry, local states per run of each
  process). A watch line keeps `watch`: **1**; its report says `check`: **5**.

**Added**

- Promises over two different rows, `promise<SeatHold>(name, (a, b) =>
  ...)`, checked on a model of `[check] rows` rows (2 by default), with
  foreign keys, exact reads and locks on a parent row by id
  ([`model.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#several-rows)).
- Symmetry between the concurrent runs of a process, the rows and the ids,
  on by default (`[check] symmetry`); the corpus case
  `28-booking-seats` goes from 1,060,410 to 20,592 states with 3 rows.
- The report says where the states grew.
- Corpus case `28-booking-seats`.

### v1.x, constant lookup tables (#75; issue #44)

No format changes: the IR stays at its version, the split uses opaque `if`s.

**Added**

- A module-level table of plain data (`OUTCOME_STATUS[outcome]`,
  `NEXT_STEPS[step.type]`) indexed by a value the IR does not hold splits
  the rest of the block on the key, so two lookups by the same key, and a
  later test of what they returned, stay tied. A key the table may lack gets
  its own branch (`undefined`, or an `Object.prototype` member). See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#constant-tables). Corpus case `36-workflow-plan`.
- Equality of two constants is decided, and `for ... of` over a constant
  array is unrolled.

**Fixed**

- `break` and `continue` with a label reach the loop or block the label
  names; a plain `break` passes labeled blocks by.
- A default (`x = f()` in a parameter or a destructuring) runs, under an
  opaque `if`, on any value that may be `undefined`, an input included.
- An array a callback receives (`forEach`, `map`) may be changed by it:
  objects passed that way are no longer trusted.

### v1.x, the precision pack (#36)

**Formats**

- IR **v7**: an entity may list `set_later` (unique fields no row has a
  value in until a write gives one) and, in `fields`, enum fields (`enum`,
  `values`) a promise names; a write may say which of those it `sets`, and
  its `where` may be `{"same_as": bind}` (a compare-and-set against the
  status a read saw); a value may be a `{"label": ...}` of an enum field.
  Additions only: no earlier field changed meaning. See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v6-and-why).

**Added**

- A write filtered by the status a read saw is a compare-and-set; a row
  found by a field only a later write sets is found only after that write;
  `uuidv7()` and other random ids of known packages in a create's `data`
  count as generated; mapper functions and object-literal methods are
  followed, and handing a value to a project function that keeps it
  unchanged no longer makes it opaque; promises may read an enum field as a
  discriminator. Corpus cases 20 to 24.

### v0.6, first contact with real code (#12, #13, #14)

**Formats**

- Check report **v4** (3 in 0.7.0): a new field, `not_selected`, lists
  the slices `check --entity` left out (absent when empty). A watch line
  keeps `watch`: **1**; its report says `check`: **4**.

**Added**

- `check --entity NAME` (repeatable) checks only the named entities; the
  others are listed as not selected, and the exit code speaks of the
  checked ones; with a baseline, entries about the entities left out are
  not stale. With `--changed`, `--update-baseline` or `--format sarif` it
  is refused.
- [`docs/field-report.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/field-report.md): anabasis on four public
  NestJS + Prisma backends, every finding triaged, the false-alarm rate and
  its target; [`docs/field-test/`](https://github.com/IsraelAraujo70/anabasis/tree/legacy/v1/docs/field-test/) reruns it from
  scratch, and `examples/check_ir` checks an IR from a file for its
  diagnostic.

### v1.x, time and leases (#46)

**Formats**

- IR **v6** (on top of #22's v5): an entity lists the time fields a lease names (`times`); a
  `create` or `write` sets one to the clock (`{"now": true}`) or to no
  instant (`null`); a condition `{"elapsed": "<read>.<field>", "ms": n}`
  tests whether `n` milliseconds passed since the instant a read saw; a
  user promise holds either `holds` or `lease` (`field`, `ms`, `kind`:
  `after_expiry` or `fenced`). `fields` also lists every required integer
  of an entity a lease names. See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v5-and-why).

**Added**

- `lease<Row>(name, (r) => r.takenAt, ms)` in `anabasis.promises.ts`: the
  promises `<name>/after-expiry` (a run takes a row another run holds only
  once its lease ran out) and `<name>/fenced` (a run whose lease another
  run took writes the row no more), checked on an abstract clock that only
  moves forward. Corpus case `40-job-lease`.

## 0.7.2

The npm platform packages are scoped, `@israelaraujo70/anabasis-<platform>`:
npm's spam filter refused the name `anabasis-win32-x64`, so 0.7.1 never got
its `anabasis` package on npm (four of its platform packages did, unscoped,
and stay there unused). Users still run `npm install anabasis`. The release
workflow no longer checks the crates.io token against `/api/v1/me`, which
answers 403 to every scoped API token, valid or not.

## 0.7.1

The first release that reaches crates.io and npm. 0.7.0 built and was
attached to a GitHub Release, but its npm step read the tarball path as a
GitHub repository and its crates.io token was not valid, so neither
registry has it. The release workflow now runs `npm publish --dry-run` on
every tarball before any release, and checks both tokens before it
publishes.

## 0.7.0

First published release: prebuilt binaries on GitHub Releases, `cargo install
anabasis`, and `npm install anabasis`. Everything below this heading up to
the first milestone is in it. 0.x: the formats are versioned, but the
command line may still change before 1.0.

### v1.x, refinement (#24)

**Formats**

- check report **v3** (was 2, from #47): a user promise's report may carry
  `refinements`, each round of a refinement its verdict came from (`from` and
  `to`, the range computed values were followed in before and after, and
  `at`, the statements that asked for it: a violation only an uncommitted
  value outside the range raised, in the first round; where the previous
  round stopped at a value, in the next ones). Each round is also a
  note. A watch line, which holds a check report, keeps `watch`: **1**: its
  report says `check`: **3**.

**Added**

- Refinement of a user promise's model: a violation that only an
  uncommitted value outside the range raised is checked again with
  computed values followed further, at most three times, and the refined
  verdict is kept only from a model that follows every run to its end
  ([`model.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#refinement)). Corpus case
  `42-cegar-voucher-top-up` was a false alarm and now passes.

### v1.x, baseline of known findings (#47)

**Formats**

- The check report goes to **2**: write findings, unguarded writes and
  user-promise findings carry `function`, the chain of named functions that
  holds the write; with a baseline, a top-level `baseline` (`file`, `known`, `new`,
  `stale`) and a `baseline` mark (`known` or `new`) on each transition and
  finding.
- New file format, `anabasis.baseline.toml`, version **1** (`baseline`).
- SARIF: every `error` result has `partialFingerprints["anabasisFinding/v1"]`,
  its name without the line and its rank among results of that name; with a baseline, `baselineState` and an
  `external` suppression on known results.

**Added**

- `anabasis.baseline.toml` and `check --update-baseline`: `check` exits 0
  while only accepted findings remain and 1 on a new one, and the report
  still lists the known ones. A finding is named by promise, entity, file,
  function and transition, without its line. See
  [`docs/formats.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/formats.md#the-baseline-of-known-findings).

### v1.x, declared assumptions about providers (#22)

**Formats**

- IR **v5**: `providers` (each declared provider, its outcomes and whether
  it is honest), `callback` on a process, the `ask` operation, `outcome`
  conditions and provider terms in promises. Additions only: an IR with no
  provider is its v4 form. See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v4-and-why).

**Added**

- `anabasis.promises.ts` declares a provider (`provider`), the calls that
  ask it about a row (`answers`), the entry points it calls (`callback`)
  and `assume(p, 'honest')`; a promise may read what the provider did. The
  model holds that as phantom state, decided once; nothing declared stays
  adversarial ([model.md](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/model.md#providers-and-declared-assumptions)).
- Corpus case `39-payment-honest-provider`: a charge with no answer taken
  for a decline gives store credit back for a charged card.

### v1.0, stack-neutral IR (#56)

**Formats**

- IR **v4**: the IR names no framework, ORM or database. Isolation levels
  use the SQL standard's names in snake case (`read_committed`, ...,
  `unknown`); the `advisory` lock is `key`; the `kafka`, `bullmq` and
  `event` triggers are `message`, with `transport` and `channel`. Renames
  only: no corpus verdict moved. See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v3-and-why).

**Added**

- NestJS, Prisma and Postgres enter as adapters
  (`crates/anabasis/src/adapter/`).

### v1.0, stable formats and SARIF (#53; issues #20, #18)

**Formats**

- The check report (`check --format json`) carries its version in a new
  first field, `check`: **1**. Each entity's report also gives `at`, its
  status field in `schema.prisma`.
- The conform report (`conform --format json`) carries `conform`: **1**.
- Each line of `watch --format json` carries `watch`: **1** (its report
  carries `check`).
- [`docs/formats.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/formats.md) writes down when a version goes up:
  any change to a format's shape (a field added, removed, renamed or
  retyped, a value added to a closed set, a changed meaning), not the
  wording of free text.

**Added**

- `check --format sarif`: a SARIF 2.1.0 log for code scanning. Each
  violation is an error at its TypeScript line (a dead status at its line in
  `schema.prisma`) with every counterexample in the message and as a
  `codeFlow`; every not-covered entry is a warning; every note on an entity
  or a promise is a `note` result (rule `caveat`), so a pass with limits
  still shows; the whole JSON report rides in the run's properties. Paths
  start at the git repository's root (a submodule's superproject),
  percent-encoded. `--changed` with `--format sarif` is refused: code
  scanning would close the alerts of the entities not checked.
- `tests/sarif.rs` validates the log of every corpus project against the
  official schema and checks nothing of the report is missing;
  `tests/formats.rs` checks every version field against `docs/formats.md`
  and pins each format's key paths per version, so a shape change without
  a bump fails.
- `.github/workflows/sarif.yml` uploads the logs of three buggy corpus
  cases and a fixture on every pull request from this repository.

### M5, trace conformance (#34)

- `anabasis init` also writes `anabasis.trace.ts`: `traceClient(prisma)`
  records every query a test makes (call stack, transaction, what it found
  or changed) and `traceRun(fn)` marks one run.
- `anabasis conform <project> <trace>` checks with `everystate conform`
  that every recorded run is a behaviour of the models `check` builds, and
  names the first step that is not: the run, the statement's file:line, the
  call path, and what the model allowed there. Exits 0, 1 or 2.
- Every corpus scenario records the trace of both twins; CI checks each
  against its own twin's models and the buggy runs against the fixed twins'.
- Every checked row may start in any state (a test may make rows outside
  traced code); bounds are widened to fit a trace and the report says so; a
  query outside the IR that can change what a model tracks makes the trace
  not conform (outside the IR), the others are counted as ignored; a
  statement whose row the trace cannot tell makes the verdict inconclusive,
  never a pass.
- Fix: each TLC run gets its own temporary directory, so parallel runs do
  not share the standard modules TLC extracts.
- Two review rounds closed false conformances: a nested write's havoc of
  the other model, filed at the write's own place, hid the entity's own
  write; rows only an `updateMany` by id touched; stale unique-field
  history; rows another client made.

### Roadmap (#8)

- `docs/roadmap.md`: the phases after M4 (v0.5 to v2), each with what ends
  it, and a GitHub milestone per phase.

### M4, user promises and slicing (#7)

**Formats**

- IR **v3**: `promises` (the user's promises, with entity, location and
  expression), entities without a status (a model a promise names), `fields`
  (the `Int` fields a promise names), integer comparisons in conditions
  (`cmp`) and kept filters on tracked fields (`match`). See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v2-and-why).

**Added**

- `anabasis.promises.ts`: `promise<Entity>(name, row => expr)` over the
  status and `Int` fields, typed against the generated Prisma client, so
  `tsc` catches a renamed field; anything outside the expression subset is an
  error at its file:line.
- `anabasis init` writes `anabasis.d.ts` (the declarations of `promise` and
  `cut`) and a starter promises file.
- Each promise is checked on a model built from its own backward slice, with
  numbers as exact integers in `[check] values` (widened to every literal);
  the report gives the slice size and the processes it grew through.
- `cut(fn)`: a function's return value becomes any value, so reads that
  only fed it leave the slice.
- Corpus cases 08 (stock oversold by read-then-decrement) and 09 (wallet
  closed while a deposit lands), with twins and Postgres scenarios.

### M3, check again only what changed (#6)

- `anabasis watch`: checks, then again on every save, only the entities
  whose slice of the IR changed (polling size, mtime and inode every 200 ms).
- `anabasis check --changed <ref>`: only the entities whose slice differs
  from the merge base of `<ref>` and `HEAD`, uncommitted changes included,
  from a copy of the tree made through a temporary index.
- Every corpus entity checks in 0.1 to 0.4 s, extraction included.

### M2, TLA+ and model checking (#5)

**Formats**

- IR **v2**: `generated` on every entity, the unique fields drawn at random
  at creation that no create sets. See
  [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v1-and-why).

**Added**

- `anabasis check`: a TLA+ model per entity, run on everystate 0.4.4 (or
  TLC 1.7.4 with `--checker tlc`), a verdict per built-in promise and a
  counterexample per offending transition, in file:line steps. `--format
  json` with every counterexample, `--out` to keep the `.tla` and `.cfg`.
- The checker reports every violation (events, rerun until nothing is new);
  a transition is checked when its write lands; only `Serializable` is
  atomic; `[check] instances` sets the concurrent runs per process (2).
- On the corpus: every planted bug found where `expected.toml` says, every
  fixed twin passes, and TLC agrees with everystate on verdicts and state
  counts.

### M1, extraction (#4)

**Formats**

- IR **v1**: `via` is the call stack everywhere, `wrapper` on transactions,
  no `return` (early returns restructured), rows name their unique field,
  `read` has a `where`, `read_many` is a step, new `havoc` op, `uncovered`
  is `{ at, why }`. See [`ir.md`](https://github.com/IsraelAraujo70/anabasis/blob/legacy/v1/docs/ir.md#what-changed-from-v0-and-why).

**Added**

- `anabasis extract`: the IR as JSON, or a Mermaid state diagram per entity
  with `--format mermaid`. Services and helpers are inlined down to the
  status reads, writes and locks; what the extractor cannot follow becomes
  `havoc` or a not-covered entry.
- Every corpus project's hand-written `expected-ir.json` matches the
  extractor's output; `tests/unrecognized.rs` fails if an unrecognized
  pattern comes out silently.
- Own Prisma schema parser.

### Icon and logo (#3)

- `assets/icon.svg` and `assets/logo.svg`.

### Plan (#2)

- `docs/plan.md`: how anabasis decides what to model, v1 scope, stack,
  milestones with acceptance tests, risks, and the decision table.

### M0, corpus (#1)

**Formats**

- IR **v0**: a proposal in `docs/ir.md`, before any extractor existed.

**Added**

- Seven NestJS + Prisma + Postgres backends, each with a planted bug and a
  fixed twin, `expected.toml` and `anabasis.toml`, and a scenario per case
  that reproduces the bug on a real Postgres (races forced by holding one
  run after its read).
- Cargo workspace, CLI skeleton, CI.
