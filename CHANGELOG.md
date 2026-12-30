# Changelog

What changed in anabasis, newest first, grouped by milestone, with its pull
request. The contract is in [`docs/contract.md`](docs/contract.md); historical v0/v1 docs
(`formats.md`, `ir.md`, `model.md`, etc.) are archived on branch
[`legacy/v1`](https://github.com/IsraelAraujo70/anabasis/tree/legacy/v1) and
tag [`v1.2.0`](https://github.com/IsraelAraujo70/anabasis/tree/v1.2.0).

## Unreleased

## 6.2.0 - 2026-12-30

The library is split into crates, flows and tests may live in several `.ts` files and in folders, and a flow says what it
covers. No command, flag or format was taken out.

**Changed**

- **The library is split into crates, with one binary.** `anabasis-core` (config, specs, redaction, matching), `anabasis-flow` (reads flow files and files of tests), `anabasis-formal` (`formal` and `tla_check`), `anabasis-interleave` (the proxy of the database that orders concurrent requests), `anabasis-env` (slots, worktrees, databases, containers, providers, Redis, AWS, chaos) and `anabasis-runner` (runs, suites, pairs, mutants, `explore`, `synthesize`, replays) are published with `anabasis`, at its version, in the order that their dependencies ask. No crate depends on one that depends on it, and none but `anabasis` reads the command line. The paths of `anabasis::config`, `anabasis::runner`, `anabasis::lifecycle`, `anabasis::tla_check` and the others are the same, and no command, flag or format changed. For a user of the library, `Workbench::run_once` is now a method of the trait `anabasis::WorkbenchRun`, which has to be in scope, and `LookHandle::get` gives an `Option`.

**Added**

- **`explore` says which refusals it never looks at.** An action that the model forbids in some state, and that is not a single request (or has `try_forbidden: false` or `refused: []`), was left out without a word. `forbidden_not_tried` in `explore.json`, and a table in `explore.md`, now say which ones and why. No result changes. Section 5.1.
- Library: `ExploreReport.forbidden_not_tried` and `NotTried`.
- **Flows and tests in several `.ts` files, and in folders.** A flow file or a file of tests may import files of its project (`import { rows } from './model'`, `export * from`, `export { a }`), read without Node and kept inside the project folder; a cycle, or a name that the file does not export, is exit `3`. An error or a counterexample says the file and the line of the module. `flows/order/index.ts` is `order` in `.dist` and in the names of the checks, `check <DIR>` takes every flow of a folder, and `tests/auth/login.ts` runs as `auth.login` (a folder with YAML is still in `skipped_subdirs`). Nothing changes for a flat file, except that a flow in a folder below `flows/` (`flows/pay/models/shop.ts`) has its model in `anabasis/.dist/pay-models-shop`, where it was next to the file. Section 6.4.1 and 6.4.3.
- **`covers('src/orders', ...)` and `validate --covers <FILE|DIR>`** say which paths of the repository a flow or a file of tests covers, in the `.ts` itself instead of a file beside it. Section 6.2.

**Fixed**

- **The release waits when crates.io says to.** Publishing the six new crates at once goes over the limit of new crates that crates.io takes in a burst (it answers `429`). `publish-crate` now waits as long as crates.io says, or 60 to 660 seconds, and tries that crate again, instead of stopping half way.

## 6.1.0 - 2026-12-26

Doing `check` again on a flow file takes seconds when its model did not change, and `pair` and `mutant` take tests in
TypeScript. No command, flag or format was taken out. One thing may turn red: a flow file with `http_rate_limit` that was
green over a `429` that anabasis itself provoked.

**Added**

- **`check` does not search again a flow file whose model did not change.** What a search of a second or more found is kept in `~/.cache/anabasis/searches`, and the next `check` of the same model, limits and program uses it. The report says when it did. `--no-reuse` searches again, and CI (`CI` in the environment) always does. A `.tla` is always searched. In 8 flow files of a real project, with 198 checks, the second run went from 407 s to 39 s, with the same reports. Editing a flow, a `never`, a mutant or the data makes another model, which is searched. Section 6.4.1.
- **`pair` and `mutant` take a file of tests**, and show that it notices a defect as they do with a YAML. `pair <FILE.ts>` takes one test, and `mutant <FILE.ts>` takes them all and always gives the scores. A patch cannot change the tests, which are read before it. Section 6.4.3.
- **`--name <ID|PATTERN>` chooses tests of a file** in `run`, `pair` and `mutant`, and `name` in the MCP tool `anabasis_pair`. A name that finds none is exit `3`, with the ids next to the names. When some tests were left out, also by `--tag`, the reports say it, and `suite.json` and `mutant_suite.json` have `out_of`.
- **A `429` in a flow file has a warning.** It counts as the refusal of the design, as any 4xx, though a rate limit in front of the service may have said it before the rule ran. The warning says which call it was and points to `http_rate_limit`. No result changes. Section 6.4.2.
- Library: `SuiteOptions.names`, `MutantSuiteOptions.names`, `SuiteOutput.out_of`, `MutantSuiteOutput.out_of`, `SuiteSummary.out_of` and `MutantSuiteSummary.tests_left_out`. `list_suite_specs` also takes the names.

**Fixed**

- **The confirmation of a secret is hidden too.** `transactionPin` was `<redacted>` in the evidence, and `transactionPinConfirmation` or `transaction_pin_confirmation`, which has the same value, was not. A secret name with `confirmation` or `confirm` after or before it, as in `confirmPin`, is now hidden, and names such as `pinned` or `orderConfirmation` still show. Section 7.
- **A flow file with `http_rate_limit` no longer gets a `429` that anabasis provoked.** With calls held at a provider, `run` could send the next one before the service had room for it. A right service failed, or the `429` passed for a refusal that the design expects.
- **A call to a provider is no longer taken for one of the next step.** When it came while `run` waited for the rate limit, the new call was told as held at the provider, and a right service failed.

## 6.0.0 - 2026-12-26

Plain tests of an API can now be written in **TypeScript**, without a model: `test`, which is
**experimental**. `check` can run one check of a flow file, and small checks take about half the time.
This is a major version because `explore` could pass without having read anything of the service, and now it says so.

**What may turn red when you update.** No command, flag or format was taken out. `explore` was green over
probes that it never read, and the first four now stop. The last is of services:

| When | Before | What to do |
|---|---|---|
| A probe of type `sql`, `http` or `redis`, or a `state`, of an action map has `{{run_id}}` or another name of the run | What needed it was left out without a word, and `explore` went on | These know only what a step saved. Write a fixed name, or `save` it in a step before. In a probe of type `exec`, `dynamodb` or `sqs` it is now read. Exit `3` |
| A probe or a `state` of an action map has a name that no step of the map saves, such as a typing mistake | The same | Fix the name, or `save` it. Exit `3`, also in `synthesize` |
| A probe, or `formal.observe_defaults`, has `{{param.0}}`, `{{state.x}}` or `{{action}}`, or a `state` takes from a probe that is not in `formal.probes` | It was left out, or no walk could be judged | They are the same for every step, so put it in the `observe` of the step. Exit `3`, also in `synthesize` |
| No walk of `explore` that passed read anything of the service | `PASS` | See the warning, and why the probes had nothing to read: most often the step that saves a name is never reached. Exit `2` |
| The `start` of a service left something running for the next run, on Linux | It stayed, and kept the port | It now ends with the service. Start what has to stay in `reset`, or outside anabasis |

A probe of type `exec`, `dynamodb` or `sqs` with `{{run_id}}` was left out too. It is now read, so `explore` may find a defect that was there.

**Added**

- **`as('admin')` in flow files.** Who asks goes in front of the request: `const admin = as('admin')`, and then `admin.POST('/pay', { tx })` or `admin.GET('/state')`. It is the same as `{ as: 'admin' }` after the body, which goes on. Section 6.4.1.
- **`test`: plain tests of an API in TypeScript, without a model (experimental).** `expect(await ana.GET('/orders/1')).toAnswer(404)`: calls, and what is expected of them, in `anabasis/tests/<name>.ts`. The file is read, never run, and each `test` becomes the steps of a spec, for the same engine. `run`, `check`, `validate` and a folder of specs take it. Section 6.4.3.
- **`anabasis validate <SPEC|DIR> --requests`** says what each spec asks: the service or provider, the method and the path of each request, in the order of its steps. A project can compare it with its routes, to see which ones no spec calls. It reads the specs and starts nothing. Without the option the output is as before. Section 6.2.
- Library: `ValidatedSpecSummary.requests` and `PlannedRequest`.
- Library: `ExploreReport.read_nothing`.
- **`check` runs some of the checks of a flow file.** `anabasis check flows/pay.ts --name '*balance*'` tries only the mutants and scenarios with that name, and `--shard 1/2` half of them. Before, both needed a manifest. The report of a selection says how many checks were left out (`only 1 of 28 checks ran`, and `out_of` in `check.json`), also with a manifest. Section 6.2.
- Library: `SaveSpec::Whole`, `WholeSave`, `Operator::Same`, `Includes`, `Operator::Undefined`, `Operator::Includes`, `Condition.same`, `Condition.undefined` and `Condition.includes`, which only a file of tests gives. No YAML has them, and what a YAML saves and compares is as before.

**Changed**

- **The generated model of a flow file names a wait by its order in the flow, and not by its line.** `Book_bank_22_paid` is now `Book_bank_3_paid`, in `anabasis/.dist` and in the `trace` of `check.json`. A line that moves is no longer another model. The `story` of a counterexample and the comments of the model still have the lines of the file. No verdict changes.
- **A service that comes up is found sooner.** While nobody answers its `healthcheck`, anabasis looks every 50 ms instead of every `interval_ms` (500 by default). From the first answer on it is `interval_ms`, so a service that says it is not ready is not asked more often. Section 3.2.
- **`check` spawns parallel worker threads only when a search grows large or long enough to use them.** Before, every check with `--workers` above `1` spawned all worker threads before `Init`, and each one parsed and compiled the model, even for small mutants and scenarios that finished in a few dozen states without a single parallel level. On 8 workers, small checks in public flow examples and synthetic 30-check flows drop 2.0x–3.4x (and roughly in half across eight real-world flows, from 26.5 s to 13.9 s), with identical verdicts, state counts, depths and counterexamples across 1, 2, 4 and 8 workers and no slowdown on large 1M–2M state designs.

**Fixed**

- **`explore` reads a probe that has a name of the run.** `{{run_id}}`, `{{slot}}` and the others were taken for names that a step had yet to save, so the probe was never read, with all of the `state` that came from it, and a service with a defect was green. Section 5.4.
- **`explore` says when it read nothing.** `read_nothing` in `explore.json` counts the walks that passed without a value of the service, and a warning says how many of how many. Another warning says when no action was seen done by the service.
- **`{log}` of a provider is a whole path.** With a relative `--out`, a fake provider got a path from the folder of the command, and it runs in the folder of the evidence. One that writes its calls there failed, and the request to it had no answer.
- **A secret in the query of a URL is no longer in the output.** `path: "/reset?token=..."` was written as it is in `steps.jsonl`, in the replays, in the reports, in messages and in the log of the service. It is now `token=<redacted>`, for each parameter with a secret name. The logs of services and providers in the evidence, which were kept as they came, go through the redaction once their process ends, so secret-named fields and JWTs in them are hidden too. The service still gets the value. If such an output of yours was published, change the secret. Section 7.
- **On Linux, what a provider started ends with it.** Of a provider that a shell or `npm run` starts, only that first process was ended, so the server stayed and kept the port, also after a run that failed. The next run said that the port was in use. Two kinds stay: a process that opened a session of its own (`setsid`, `detached: true` in Node), as the daemon of a build tool, and one whose parent ended before.
- **A provider whose port is of another program has a `warning`.** When the server of a shell died because another program took its port, and the shell went on, that program was taken for the provider without a word.
- **On Linux, what the `start` of a service started ends with it too.** With `start: npm run api`, only `npm` was ended, and the server stayed and kept the port, so the next run said that the port was in use. `down` does the same with the process of a `pid_file`, and leaves alone one that has anabasis under it. When a process does not end, as one of another user, `down` says so and keeps the `pid_file`; before, it said that the service had stopped. The same two kinds stay as for a provider. A service that `lifecycle.reuse_environment` keeps ends when its environment does, as before. If you counted on something that `start` left behind for the next run, start it in `reset` or outside of anabasis.
- **What a run that was cut short left behind is found after the clock changed.** The number of a provider is kept with the time when it started, so a machine that slept does not leave it with the port.

## 5.0.0 - 2026-12-26

The database of a service can now be **MySQL**, 5.7 or 8.0, with a clean copy for each run, fixtures,
probes, flow files and `interleave`. `compare` holds two targets to each other, such as an old system and the one that
takes its place. And `check` is faster on models with many variables. This is a major version because some
runs that went on over something wrong or not verified now stop.

**What may turn red when you update.** No command, flag or format was taken out. Six things that went on
without a word now stop a command or a run:

| When | Before | What to do |
|---|---|---|
| `database.admin_url`, or an option of `database.url` such as `?host=`, names a Postgres that is not loopback. Also by a name, such as `postgres` in CI | It was used | Use `127.0.0.1` or `localhost`. If a remote database is what you want, set `env_guard: { allow_non_loopback_services: true }` |
| The address of a Postgres has a space, `#` or `\`, an `@` or `?` out of its place, or a `;` in its options, as in a password that is written as it is | It was used, and another program could read another host in it | Write them in `%`: `@` as `%40`, `#` as `%23`, `/` as `%2F`, `?` as `%3F`, `;` as `%3B` |
| The `pid_file` of a service has the number of a process that ended, or of another user | Its environment was not looked at, and the run went on | Fix the `pid_file`, or take it out of `anabasis.yaml`. The run is `Inconclusive`, cause `environment` |
| The callback of a `chaos` fault takes a field that the request does not have | Nothing was sent, and the run went on as if it had been | Fix the field. If only one of the calls has it, give the fault its `route_path`. The run is `Inconclusive`, cause `spec` |
| `check` runs with `--jobs` above `1` and the checks together pass `--max-memory-mb` (4096 MB by default for a flow file) | Each check was counted from its own starting memory, so concurrent checks could stack past the ceiling | Raise `--max-memory-mb` (or `memoryMb` in `limits(...)`), or run with fewer `--jobs`. A stopped check ends in `budget` (exit `2`) |
| A provider listens on every address of the machine, as `listen(port)` does in Node, on a Linux without the program `ss`, such as many containers | It was taken for one on loopback, and it was open to the network during the run. With `ss`, it was already refused | Give the address: `listen(port, '127.0.0.1')`. The run is `Inconclusive`, cause `environment` |

**Added**

- **MySQL, 5.7 and 8.0: `database: { kind: mysql }`.** Each run gets a clean copy of a template database, with an unprivileged role, and fixtures, `sql`, `sql_write`, probes and the tables of a flow file work as in Postgres. When a run changed only rows, only rows are put back. `DECIMAL` is read as its exact text, `0000-00-00` as it is, and text in `utf8mb4` whatever the column has. A value that does not fit is an error, also on a server that would cut it. Section 3.3.1 of the contract has the whole list. New example `examples/mysql-rental`.
- **`interleave` in MySQL, 5.7 and 8.0**, also in `explore --interleave` and in `together` of a flow file. It finds a race by the order of the commands, and repeats that order. It needs `database.admin_url`, because the role of the services does not see who waits for a lock. A service that takes the address of the database in parts gets `{{interleave.port}}` as its port, in Postgres too. A wait for anything but a row, such as a `GET_LOCK`, is not followed: the result says so, and is never a green. Section 4.7.
- **`anabasis compare <RUN_A> <RUN_B>`** holds what two targets answered to the same specs to each other, and what each left in its database, also where no `expect` looks. It reads the evidence of two runs, with an `anabasis.yaml` for each target. Section 6.2.1.
- **`database.template` works without a `repo`**, for both databases: each command makes the template once. Before, the clone was always refused.

**Fixed**

- **`explore` does not take the right refusal of a burst of three requests for a bug.** It expects every request of a burst to work when the model allows them in any order, and it only looked at two of the six orders. With money for one debit, "debit t1, reverse t2, debit t3" works in that order and in the opposite one, and the service has to refuse a debit when both come before the reversal. Every order is looked at now, and such a burst accepts a refusal.
- **The Action uploads what a flow file leaves behind.** `run` of a `.ts` wrote `flow-run.json` and, for each scenario, its evidence, its replay and the logs of its services, and the Action uploaded none of it: a scenario that failed in CI could not be looked at. They are in the artifact now, and `report` is the path of `flow-run.json`.
- **A Postgres of another machine is refused wherever its address is written.** `database.admin_url`, the connection that drops and creates databases, was never checked, nor was a `database.url` of Level 1 with `{{` in it, nor the hosts in the options of a URL. Now every host has to be loopback, before anything connects, and so has the one that `psql` and other clients would read in the same text. The check is against a mistake, not against an address made to get around it. With `port` and `database`, a name or a password may have spaces and quotes.
- **A service whose environment cannot be read is not taken for a verified one.** With a `pid_file`, a run checks that the process has the variables of the spec and the dead proxy. When the process had ended or was of another user, the check was skipped, and the step still said that the environment was ready. When there is no process to look at, step `0` of `steps.jsonl` says what was not verified, and so does the `warning` of the result if the spec asks for variables. `explore` has the warnings of its runs in `warnings`; it threw them away.
- **A chaos fault that could not send its callback is not a pass.** The callback of `timeout_after_accept`, `duplicate` or `reorder` may take a field from the request (`{{request.body.id}}`). When the request did not have it, nothing was sent and nobody was told. The run now stops at the step in which it happened, and names the field. A fault without `route_path` is applied to every call that the provider gets.
- **The services of a run share `{{random_hex_32}}`.** When anabasis starts them itself (`start`, without `lifecycle.up`), each got a key of its own from the same line of `slots.env`, and one could not read what another had encrypted or signed. Now there is one key for each run, for its services and its hooks.
- **`down` does not kill a process that only has the number of the service.** With a `pid_file` left behind by a run that was cut short, or from before the machine restarted, the number could be of another process by then. One that started after the file was written is left alone, and the output says so. On Linux, `down` does not wait any more for a service that has already ended.
- **`doctor` finds the compose file where `run` does:** at the root of `repo` first, and then beside `anabasis.yaml`. It called a project unhealthy when the file was only at the root.
- **A port whose server hangs is not taken for a free one.** Such a server has the port and takes no connection. Once its queue was full, `doctor` said that the port was free, and `run` started a service or a provider on it, which died with `EADDRINUSE`. On Linux and macOS, only a port that refuses a connection is free now: `run` waits for it where it already waited, and says that it is in use. The run is `Inconclusive`, cause `environment`, as before.
- **A provider that is open to the network is refused on a Linux without `ss` too.** Where a provider listens was asked to `ss`. Without that program nobody looked, and `providers.json` said `127.0.0.1` all the same. It is read from `/proc` now. On macOS and Windows, which do not say it, the run goes on and its `warning` says that nobody looked. A provider that a shell starts (`npm run`) is found by its port.
- **`check --max-memory-mb` now applies to the whole process**, as the contract says (#326). Before, each check measured only how much the process grew after it started, so memory left behind by an earlier check or held by concurrent `--jobs` could stack past the ceiling. Freed heap pages are now returned to the OS between checks, and a check stopped by a memory or time limit exits without allocating merge buffers.
- **Two projects on one MySQL 5.7 do not close the connections of each other.** Before a database is put back, what the services have open in it is closed. 5.7 says that whoever reads the triggers of the server is in each database in turn, and anabasis reads them, so another project could stop with `server disconnected`. Now a connection is closed only when it is surely of that database. When one cannot be closed in 8 s, the database is not put back, and the error says which one it is. Before, the run went on. The same goes for one that 5.7 keeps after it was killed, which is a defect of 5.7: the run is inconclusive, and the error says to restart MySQL. 8.0 was never affected. Section 3.3.1.

**Changed**

- **`check` is faster on models with more than 32 variables** (#333). `UNCHANGED` lists above 32 variables (or variable indices above 63) no longer fall back to the interpreter, constant boolean branches are folded, and integer order guards (`<`, `<=`, `>`, `>=`) run in the fast path. On synthetic 40- and 70-variable models (`--workers 4`), CPU time dropped 3.8x (8.3 s to 2.2 s) and 4.6x (6.7 s to 1.5 s) with the same explored states; small models under 32 variables do not change.
- **Multi-rule mutants in a flow file share one search** (#324). A `mutant` that targets several `never` rules now checks all of them in a single breadth-first search (and their `swap` control data in one pass too), stopping as soon as every rule has been broken, with the same verdicts and counts as checking each rule on its own. On synthetic 4-rule mutants (`--workers 4`), wall time dropped 3.8x–3.9x (63.3 s to 16.1 s at 15.6M states; 24.4 s to 5.6 s at 5.55M states) with lower peak RAM.
- **`replay.*` and `formal.json` are not written over a symbolic link.** The other reports already refused it. Before, the link was replaced by the file. If a command says so, delete the link.
- Library: new module `compare`, `DatabaseKind::Mysql` and `ExploreReport.warnings`.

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

## 1.2.0 and older

The static extractor that 2.0.0 replaced. Its changes are in the
[changelog of `v1.2.0`](https://github.com/IsraelAraujo70/anabasis/blob/v1.2.0/CHANGELOG.md).
