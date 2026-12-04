# Roadmap

anabasis checks concurrency in TypeScript backends with TLA+ and a model
checker of its own, written in Rust and kept in this repository
(`crates/everystate`). It goes in four lines, in this order of priority.
Each line is a milestone on GitHub and ends with an automated check or a
measured result. Lines 1–3 and hand-written `.tla` refinement checking
([#25][#25]) ship in `1.0.0`; line 4 (Spec creator) is the post-1.0 line.

| Line | What it gives | Milestone |
|---|---|---|
| 1. TLA+ runtime | Run hand-written specs (`.tla` + `.cfg`) on the in-repo checker instead of TLC on the JVM | [v0.9 TLA+ runtime][m13] |
| 2. Bug hunter | Built-in concurrency promises checked on real code in pull requests, with no spec to write | [v0.8 bug hunter][m12] |
| 3. Stryker for TLA+ | Mutate real code and check that the specs notice; after a [cleanup][m14] | [v0.10 Stryker for TLA+][m15] |
| 4. Spec creator | Extract models precise enough to replace hand-written specs | [Spec creator][m16], long term |

anabasis is becoming framework- and ORM-agnostic, with no per-framework
adapters (see [below](#no-per-framework-adapters)); today it reads NestJS +
Prisma + Postgres. The decision and why are in the
[plan's decision table](plan.md#decisions) and on [#33][#33].

## Where it stands

Release `1.0.0` ships the built-in Rust model checker (`crates/everystate`,
no separate everystate or JVM install, [#134][#134]) across the first three
product lines plus refinement checking against hand-written `.tla` specs:

- **TLA+ runtime (`anabasis tla`)**: runs hand-written `.tla` + `.cfg` specs
  with TLC flags, output, and exit statuses (133/149 `tlaplus/Examples`
  agree with TLC, 16 refused by name, 0 differ; 0 known differences;
  [`tla-parity.md`](tla-parity.md)).
- **Bug hunter (`anabasis check`, `watch`, `conform`)**: reads a NestJS +
  Prisma + Postgres backend (or generic exported entry points via
  `[entry_points] mode = "generic"` and the
  [data-access table](data-access-table.md)), builds a TLA+ model per
  entity, and checks the five built-in promises, user promises in
  `anabasis.promises.ts`, and hand-written `.tla` refinements declared under
  `[[refinements]]` ([#25][#25], [`refinement.md`](refinement.md)).
- **Stryker for TLA+ (`anabasis mutate`)**: plants concurrency bugs across
  10 table-driven operators in memory and scores built-in promises, user
  promises, and hand-written `.tla` refinements ([#147][#147], [#164][#164],
  [#165][#165], [`stryker.md`](stryker.md)).
- **Spec creator (post-1.0, long term)**: remaining extractor precision,
  scale, and future backend/liveness work stays under line 4 and the
  [Later][m5] milestone.

TLC stays the reference: the test suite runs every corpus model on both and
requires the same verdicts and state counts. How the model works is in
[`model.md`](model.md), the IR in [`ir.md`](ir.md), and the output formats
in [`formats.md`](formats.md).

## 1. TLA+ runtime (v0.9)

Teams with hand-written TLA+ specs run them on the in-repo checker, with the
same answers as TLC and a faster CI.

- [#145][#145]: a TLC-compatible command (`anabasis tla Spec.tla -config
  Spec.cfg`). Done when it gives the same verdict, distinct states and
  counterexample length as TLC on the corpus and on a pinned set of public
  specs, refuses an unsupported construct by name (never a wrong verdict),
  maps TLC's exit codes, and the README shows how to replace TLC in CI.
  Merged (PR #154): the same as TLC 1.7.4 on all 130 corpus models and on
  101 of 149 small tlaplus/Examples models, the other 48 refused by name.
- [#153][#153]: run what `tla` refused (TLAPS, CommunityModules, `ALIAS`,
  `POSTCONDITION`, `TLCGet`, pre-check/parsing, string ordering, and SANY
  edge cases), each once a parity run against TLC agrees. Done (with all
  follow-ups [#156][#156], [#157][#157], [#158][#158], [#159][#159],
  [#160][#160], and [#172][#172] resolved): 133 of the 149 `tlaplus/Examples`
  models give the exact same verdict, distinct states, violated invariant,
  and counterexample length as TLC (was 101), 16 are refused by name
  (status 255), 0 differ, all 130 corpus models match TLC 1.7.4, and there
  are 0 known differences ([tla-parity.md](tla-parity.md)). Five TLAPS
  modules and 15 CommunityModules modules (48 compared native operators)
  are embedded; `ALIAS` (spec records), `POSTCONDITION`/`POSTCONDITIONS`,
  `TLCGet("config")` deterministic fields, `TLCGet("level")` (version-invariant
  plain positions and TLC 1.8.0 specs), and safe TLC register/distinct uses
  run with TLC parity; divergent/Java-only/external-effect library ops,
  non-deterministic constructs, cross-class/referenced shadowed `EXTENDS`
  conflicts, and `VIEW` + `PROPERTY` stay refused by name with decisions
  recorded on [#33][#33].
- [#160][#160]: close the four pre-check and parsing parity gaps against TLC
  1.7.4 and 1.8.0. Done in the PR that closes it: textual-order SANY scope
  checking for duplicate/shadowed symbols (exit 150), ignoring text and
  unbalanced quotes after a top-level module's closing `====`, setup-time
  evaluation of pure constant invariants (exit 151 on `FALSE` or non-boolean
  non-literal constants), and refusing local files named like TLC built-in
  Java modules (`AnySet`, `TransitiveClosure`, `_TLCTrace`, `_JsonTrace`).
  Every corpus model and the 132/149 `tlaplus/Examples` parity suite stay
  intact (0 differ). Remaining proof-body / `EXTENDS` edge cases are tracked
  in [#172][#172].
- [#156][#156]: TLC string-ordering parity for standard-module words. Done in
  the PR that closes it: the built-in checker now reproduces SANY's two-phase
  `EXTENDS`-first DFS token interning (pre-module built-ins, lexed tokens,
  native standard modules `Naturals`, `Integers`, `Sequences`, `FiniteSets`,
  `TLC`, `Bags`, and post-order topological string-literal interning)
  following TLC 1.7.4 for plain specs and `anabasis check`, and TLC 1.8.0
  (`_TLCTrace` / `TLCExt`) for specs that load embedded library modules or
  `ALIAS`. Reproducer and `Sequences`, `Integers`, `FiniteSets`, `Bags`,
  `INSTANCE`/`LET INSTANCE`, `AntiFunction`, and `FoldFunctionOnSet` variants
  match TLC 1.7.4 and TLC 1.8.0+lib; 132/149 `tlaplus/Examples` agree
  (17 refused, 0 differ) and all 130 corpus models agree.
- [#158][#158]: run `POSTCONDITION` / `POSTCONDITIONS`, `TLCGet("level")`,
  `TLCGet("config")`, and TLC registers in actions/constraints with TLC's
  exact answer. Done in the PR that closes it: `POSTCONDITION` matches TLC
  1.8.0 across passing, failing, non-boolean, constant, undefined,
  parameterized, and safety/deadlock/liveness/initial-state violation paths;
  `TLCGet("config")` matches TLC 1.8.0 on `.mode`, `.deadlock`, and `.worker`
  (including explicit `-workers N`, refusing `.worker` under `-workers auto`
  and non-deterministic fields `.seed`/`.fingerprint`/`.install`/bare record);
  `TLCGet("level")` runs on TLC 1.8.0 specs (including `ALIAS`, `ENABLED`,
  and liveness) and on version-invariant plain-spec positions while refusing
  version-divergent plain-spec positions and multi-worker search; call-graph
  reachability lifts `DieHard/MCDieHardest.cfg` (133/149 `tlaplus/Examples`
  agree, 16 refused, 0 differ), runs read-only `ASSUME` registers in actions
  and mutable registers in invariants/constraints/postconditions with one
  worker, and refuses mutable registers in `Init`/`Next`/`VIEW`/`PROPERTY`/
  `ALIAS`, under `-workers > 1` / `auto`, or inside `SYMMETRY`/`CONSTANT`
  substitutions ([tla-parity.md](tla-parity.md)).
- [#157][#157]: run more of the TLA+ CommunityModules with exact TLC 1.8.0 +
  CommunityModules jar parity. Done in the PR that closes it: compared all 38
  previously uncompared native operators across the 9 embedded modules
  (lifting 31 into `LIBRARY` and keeping 7 divergent ones refused by name:
  `BagsExt!FoldBag`, `Functions!IsInjective`, `FiniteSetsExt!kSubset`,
  `SequencesExt!{LongestCommonPrefix, ReplaceFirstSubSeq, ReplaceAllSubSeqs}`,
  `Folds!MapThenFoldSet`), embedded 6 of the 9 previously unembedded modules
  byte-for-byte from `CommunityModules-deps-202612012002.jar` (`Graphs`,
  `Combinatorics`, `DyadicRationals`, `VectorClocks`, `SVG`, `IOUtils`; 48
  compared native operators total), added `JAVA_ONLY_LIBRARY_OPS`
  (`Combinatorics!factorial`, `SVG!NodesOfDirectedMultiGraph`) and
  `EXTERNAL_EFFECT_LIBRARY_OPS` (all 9 `IOUtils` file/env/process operators),
  and kept `CSV`, `Json`, and `Statistics` unembedded in `NATIVE_COMMUNITY`
  (decision recorded on [#33][#33] and in `docs/plan.md`). Fixed localized
  `everystate` divergences (`LazyFcn` forcing, `Graphs`/`UndirectedGraphs`
  `bsearch`-indexed nodes and short-circuiting, `SequencesExt!Reverse`/
  `IsSuffix`, `DyadicRationals!Reduce` `gcd == 2^31`, `Combinatorics!choose`
  early overflow exit, `IOUtils!atoi` BMP `Nd` digits) and user-operator
  shadowing of `is_std_non_priming_op` in `tla.rs`; 133/149 `tlaplus/Examples`
  agree (16 refused with narrower per-operator diagnostics, 0 differ) on TLC
  1.8.0+lib and 101/101 agree on TLC 1.7.4-runnable models
  ([tla-parity.md](tla-parity.md)).
- [#172][#172]: close the three remaining SANY edge cases against TLC 1.7.4
  and 1.8.0. Done in the PR that closes it: `everystate` now parses and
  scope-checks `THEOREM ... PROOF` bodies (including step-level nesting,
  `DEFINE`, `TAKE`, `PICK`, `ASSUME ... PROVE`, `SUFFICES`, `HAVE`,
  `WITNESS`, `CASE`, `BY`, `USE`/`HIDE`, `INSTANCE` with `WITH` target
  validation, and `QED`), exiting 150 on proof-body shadowing as both TLCs
  do; `EXTENDS A, B` declaration shadowing (`VARIABLE x` vs `CONSTANT x`)
  uses first-`EXTENDS`-wins when unreferenced (matching both TLCs); and
  referenced shadowed `EXTENDS` declarations plus cross-class `EXTENDS`
  conflicts (e.g. `THEOREM T` vs `T == 1`, where TLC 1.7.4 exits 0/75 and
  TLC 1.8.0 exits 150) are refused by name (status 255) so `anabasis tla`
  maintains 0 disagreements against both TLC versions and 0 known
  differences ([tla-parity.md](tla-parity.md)).
- [#159][#159]: `VIEW` + `PROPERTY` liveness counterexample length. Closed
  as a documented limit (decision on [#33][#33]): empirical testing on Boat
  showed TLC 1.8.0+lib itself produces non-deterministic counterexample
  lengths (6, 4, 6, 6, 4, 5, 4, and 4 states across 8 consecutive
  `-workers 1` runs on `FiniteMonotonic/MCDistributedReplicatedLog.cfg`;
  `tlaplus/tlaplus#1045`), making exact counterexample-length parity under
  `VIEW` ill-defined; the `VIEW` + `PROPERTY`/`PROPERTIES` refusal stays
  pinned by name and regression-tested ([tla-parity.md](tla-parity.md)).
- [#141][#141]: `watch` leaked each parsed model; a long-running process
  must not. In review: a checker run frees what it allocates when it ends
  (an arena per run in `crates/everystate`, opened where `check`, `watch`
  and `conform` call the checker). Over 220 saves of corpus case 02 in one
  `watch` process, resident memory grew about 100 MB before and under
  1 MB after (release build, 5 runs a side), and the process's heap, counted
  exactly over 1,000 checks, holds the same bytes after each; every corpus
  output is byte-identical on everystate and TLC; `check` is not measurably
  slower. Limit: the worker threads of a parallel search, which no caller
  that checks many times uses, still leak as upstream does.
- [#143][#143]: havoc-step events repeat a full trace at every havoc place.
  Done in the PR that closes it: the check report (v10) says what the havoc
  step breaks once, with the places it stands for
  ([formats.md](formats.md), "Findings of the havoc step"); the text
  report, the SARIF log and the baseline name every place as before.

## 2. Bug hunter (v0.8)

anabasis finds concurrency bugs in status machines on real TypeScript
backends, in pull requests, with no spec to write, no framework adapter and
its own model checker.

- Done in this milestone: the checker in the repository ([#134][#134],
  PR [#142][#142]), the data-access table ([#135][#135], PR [#138][#138]),
  havoc subsumption ([#137][#137], PR [#139][#139]), SANY's precedence for
  prefix `UNION`, `SUBSET` and `DOMAIN` ([#140][#140], PR [#144][#144]).
- Framework-agnostic entry points ([#136][#136]), done in the PR that
  closes it: `[entry_points] mode = "generic"` takes every exported
  function, and every public method of an exported class, whose reachable
  code touches the database as an entry point (IR trigger `exported`, IR
  v17); NestJS stays a precision layer, the declared scope narrows the
  over-approximation, and the check report (v9) says what found each entry
  point. Corpus case `136-order-express-expiry` is a plain Express app.
  Left open: code reached only from something not exported (a handler
  written inline in `router.post(...)`, a timer at the top of a file) is no
  entry point; its writes are listed as not covered when no entry point
  reaches them, and what it adds by calling them differently is not in the
  model.
- Generic entry-point shapes recovered ([#150][#150]), done in the PR that
  closes it: generic mode now reads method shorthands in exported objects,
  nested exported objects (including local aliases and `Object.freeze`),
  functions handed to pure pass-through or external non-data-access wrapper
  calls (`asyncHandler(...)`, curried wrappers with inert arguments), exported
  class expressions and aliases, aliases of overloaded functions and public
  class fields holding functions (`cancel = doCancel`), and parameter types
  that are unions holding classes or destructured object types holding classes
  (resolved member-by-member, keeping `any`, untyped, merged interfaces,
  `...rest`, and non-destructured object types as havoc). Six new clean-origin
  corpus cases (`150a`–`150f`) check both everystate and TLC with matching
  verdicts and state counts and zero false alarms on the fixed twins; shapes
  outside the sound rules remain havoc or `uncovered`.
- Soundness fixes from `anabasis mutate` ([#147][#147]): a `lock` outside a
  transaction waits (when the model has transactions) and holds nothing after
  its statement, fixing a false pass on an `update` taken as a row lock outside
  a transaction ([#162][#162]) and a checker error (`Unknown operator: Free`)
  when the model has no transactions ([#163][#163]).
- Call resolution through dependency injection, function values, and callback
  arguments ([#66][#66], sitting in the Spec creator milestone): function values
  merged in PR [#152][#152] and NestJS DI providers + callbacks done in the PR
  that closes [#66][#66].
- Empty-check message ([#50][#50]), done in the PR that closes it: when a
  check report has no entity and no promise (and no slices skipped by
  `--changed` or `--entity`), the text report prints one line explaining that
  nothing was checked (no model with a `status` enum field, and no promise in
  `anabasis.promises.ts`) and keeps exit 0; JSON and SARIF formats are
  unchanged.
- Onboarding and configuration diagnostics ([#49][#49], [#51][#51], [#52][#52]),
  done in the PR that closes them: `anabasis init` refuses a directory without
  `prisma/schema.prisma` before writing anything, writes a starter commented
  `anabasis.toml` listing each model's `status` enum when absent (and the
  quickstart uncomments it), and `anabasis.toml` entity errors list models with
  a `status` enum and suggest a close match.

## Cleanup before Stryker

[#146][#146], done in the pull request that closes it: the two modules past
5,000 lines are directories split along their seams (`extract/interp/`, the
interpreter by what it runs: statements, bindings, control flow,
expressions, comparisons, member access, name resolution, calls, ambient
transactions; `check/model/`, the compiler by its stages), and the layers
the no-adapter direction made unnecessary are gone: the `Framework` trait
and its generic-mode wrapper, the `DataAccess` trait, and the test fakes
that existed to swap them. What is specific to NestJS is one table of names
in `adapter/framework.rs`. No verdict, IR, model, trace or state count
changed: the base and the branch give byte-identical output, times aside,
on every corpus twin, test fixture and synthetic project, on everystate and
on TLC.

## 3. Stryker for TLA+ (v0.10)

Mutate real code (drop a guard, reorder a write, widen a transaction) and
check that the project's TLA+ specs notice. A mutant that survives is a gap
in the spec.

- [#147][#147], done in the pull request that closes it: the design
  ([stryker.md](stryker.md)) and a first prototype, `anabasis mutate`.
  Four operators (a status guard dropped from a write, another condition
  of a conditional write dropped, a row lock not taken, a transaction not
  opened) make first-order mutants of the TypeScript; each is checked
  against the project's promises on the built-in checker, and the report
  gives the score and every mutant no promise noticed. Proven on the
  corpus twins, where each buggy twin is a mutant made by hand
  ([the numbers](stryker.md#on-the-corpus-twins)).
- Next concurrency operators and over-budget slice skip (part of
  [#165][#165]): six more operators (`drop-status-check`,
  `drop-count-check`, `widen-status-list`, `change-lock-key`,
  `drop-idempotency-marker`, `move-write-after-commit`), `unwrap-transaction`
  extended to configured and ambient `[transactions] wrappers`, and
  skipping checker work on slices that already went over budget on the
  original project. Across all 52 corpus fixed twins: 286 mutants (207
  killed, 35 survived, 10 not covered, 34 not modeled, 0 invalid, 0
  unknown; 82.1% score, 85.5% covered); across all 52 buggy twins: 238
  mutants (140 killed, 0 pre-existing false kills).
- Versioned mutate report (`"mutate": 1`), score threshold, cheap `--entity`
  filtering, and per-mutant `tsc` type checking (part of [#165][#165]):
  promoted `anabasis mutate --format json` to version `1` in
  [`formats.md`](formats.md#mutate-report) with pinned key paths; added
  `--min-score` and `[mutate] min_score` (keeping default behavior unchanged
  when omitted, counting `not_covered` in `score`, and preserving
  `[check.budget] exit` on no-verdict mutants); skipped building unselected
  entities in over-budget caches and skipped compiling selected models when
  an IR-level dependency check proves a mutant cannot affect selected
  entities (accurately reporting `not_covered` when no excluded entity can
  read the diff, and preserving `unknown` otherwise); and added opt-in
  per-mutant `tsc --noEmit` (`--typecheck[=off|auto|on]` / `[mutate]
  typecheck`) running inside a temporary overlay outside the user's source
  tree so type-broken mutants become `invalid`.
- Table-driven mutation site discovery (part of [#165][#165]): `anabasis
  mutate` now reads model accessors (`lower_first` / `name`), write/read/
  count-returning/`unique_where` model methods, client transaction and
  raw-query (`raw_template` / `raw_text`) methods, options/filter/write keys
  (`where`, `data`, `skip_duplicates`, `in`, `and`/`or`/`negate`, `set`),
  and `[results] count` from the project's
  [data-access table](data-access-table.md) instead of hardcoded Prisma
  spellings (also covering Prisma's `updateManyAndReturn`, `$queryRawUnsafe`,
  and `$executeRawUnsafe` while keeping SQL/Postgres lock syntax separate
  and preserving exact corpus twin parity).
- Hand-written `.tla` refinement scoring in `anabasis mutate` (closes
  [#165][#165]): `anabasis mutate` now scores declared `[[refinements]]`
  ([#25][#25], [`refinement.md`](refinement.md)) alongside built-in and user
  promises via `check::refine::{slices_of, RefinementSlice, check_slice}`,
  re-checking only changed refinement slices, skipping over-budget or
  already-violated original refinements without re-running the checker (so
  single-counterexample short-circuiting can never produce BFS-reordering false
  kills or masked false survivors), respecting `--entity` scoping (including
  refinement-only entities with no status enum), enforcing `not_modeled` /
  `invalid` / full-trace opaque guards before `killed`, and bumping `mutate`
  JSON to version `2` (`killed_by` carries `promise: "refinement/<name>"`,
  `kind`, and `property`; pinned in `tests/fixtures/mutate-v2.keys`).
- Exact not-covered lock omissions outside transactions (closes [#164][#164]):
  added `exact: bool` (omitted when `false`) to `ir::Uncovered` (`ir` v18,
  `check` v12) and gated exact classification in `extract/sql.rs` behind a
  strict positive Postgres allowlist (`Database::is_exact_lock_outside_tx`,
  verified over two clean-context soundness reviews); `anabasis mutate` skips
  exact omissions when deciding `not_modeled` while still holding non-exact and
  havoc entries `not_modeled` before `killed`, giving verdicts to all 24
  exact-lock `unwrap-transaction` mutants across the 57 corpus fixed twins
  (`not_modeled`: 34 → 10, `killed`: 232 → 256, score `81.4%` → `82.8%`,
  covered `84.7%` → `85.9%`; 0 invalid, 0 unknown; 0 pre-existing false kills
  on the 57 buggy twins).
- Left open in v0.10: lowering a transaction's isolation level (deferred to
  [#196][#196] until a corpus twin exercises `Serializable` or the extractor
  distinguishes `RepeatableRead` snapshot anomalies).
- Found by its first run on the corpus, and fixed since: `check` passed a
  write skew when the row that serializes it was touched outside a
  transaction ([#162][#162]), and failed on a mutant of a buggy twin
  ([#163][#163]).

## 4. Spec creator (long term)

Extract TLA+ models from the code precise enough to replace hand-written
specs. The extractor's precision and model-size issues live in this
milestone: unsupported patterns from the field test ([#57][#57] to
[#65][#65]), state explosion ([#61][#61], [#93][#93], [#113][#113]) and
the follow-ups of shipped work.

- Rolled-back transaction conformance ([#89][#89]), done in the PR that closes
  it: queries of a transaction rolled back by an unmodeled failure (Prisma
  error or forced crash `57P01`) still report unmapped or no-step tracked
  writes as outside the IR while remaining excluded from projected steps and
  commit pauses; `Tracked::new` skips failed events and keeps uncommitted
  transaction writes isolated until `Commit` so rolled-back or unclosed writes
  never pollute unique lookup field tracking (`docs/model.md`).
- Try/catch state-space reductions ([#113][#113]), done in the PR that closes
  it: sound local CFG/action reductions in `check/model/reduce.rs` (dead
  post-outcome branch pruning, empty `known` narrowing suppression, backward/forward
  `known`-reset tightening, unobserved non-narrowing read bypass, strong
  bisimulation PC merging, idle-subsumed PC collapse, single-step committing
  transaction folding), stateless process emission without per-process `p{pid}`/
  `Sym`, and single-active-run decomposition on built-in status models with
  subsumed `Havoc` (`docs/model.md`). On Cloud Run (`--type large`, release
  builds, default 60 s budget, 5–7 interleaved A/B trials, 0 errors),
  `.github/scripts/catch-project.py` drops from `1,728` to `5` states at
  `M = 3` (`0.585 → 0.011 s`, 53× faster, identical verdicts/findings) and
  graduates from `too-large` (>60 s) at `M = 8` to real verdicts in `0.020 s`
  (`18` states, issue shape) and `0.465 s` (`1,098` states, default shape) on
  `everystate`, with exact `TLC` parity (`1.095 s` and `2.638 s`), scaling to
  `M = 40` (`66` states, `0.060 s`). Every corpus twin (108/108) stays
  unchanged (verdicts, findings, and traces) on `everystate` and TLC;
  extractor precision on after-commit hook loops remains tracked in [#109][#109].
- Model-level state-space reductions ([#93][#93]), done in the PR that closes
  it: four sound reductions in `check/model/` (with soundness proofs in
  `docs/model.md` and compiling mutation proofs in
  `tests/state_space_reduction.rs`): (1) canonical havoc-only collapsing and
  intra-process deduplication by `(StmtKind, parent)` (`HavocKey`);
  (2) user-promise `single_active_run` under subsumed havoc, dynamically
  active only when `follow == values` (`Model::single_active()`) so CEGAR
  refinement falls back cleanly to multi-run checking; (3) dominated lock-free
  `in_tx` idle read bypass (guarded against `decimal` JS/SQL `NaN` divergence
  and multi-row `needs_born`/`required_slot` races), read/lock-only process
  elimination, and `live_stmts` pruning; and (4) row-locked transaction prefix
  merging (`merge_row_locked_steps`, bounded at `MAX_PRODUCT = 16`) with
  multi-`Micro::Run` execution and `all_txs_single_step` folding. On Cloud Run
  (`--type large`, `9 vCPU`, `15 GiB RAM`, release builds, 5 interleaved A/B
  rounds, 0 errors, 0 verdict mismatches), the 32-entity synthetic project
  drops from `3,632` to `928` states (`1.251 → 0.452 s`, 2.77× faster),
  654-process `Order` graduates `Order:order-one-active-per-owner` from
  `too-large` (>20 s) to `2.926 s` (7.46× faster, `298 → 95` states),
  654-process `Payment` drops from `298` to `46` states (`1.709 → 1.281 s`,
  155 MB peak RSS), and a multi-process user-promise havoc stress model drops
  from `3,663` to `93` states (`4.668 → 0.037 s`, 125.6× faster). All corpus
  models maintain exact `everystate` == TLC parity after two clean-context
  soundness review rounds. Remaining limits: two-row promises, guarded reads
  outside transactions, non-dominated multi-step unlocked processes, and
  extraction/report expansion overhead on large IRs.
- Collapsed havoc-only scaling ([#110][#110]), done in the PR that closes
  it: collapsed havoc-only processes emit compact place tokens
  (`*<pid>.<stmt>`) in TLA+ without `Places`/`Expand`, and Rust expands
  them back to every place when reading checker output (keeping the first
  trace per place), while `check::Slice` shares kept processes across
  slices via `Arc`. On Cloud Run (`--type large`, 5 interleaved A/B runs,
  identical states/verdicts/places), non-subsumed `Payment` built-in time
  stays flat across `K = 1 / 20 / 100` (1.36 / 1.40 / 1.46 s vs
  1.36 / 5.06 / 25.88 s on base), and large-IR `check --entity Payment`
  peak RSS drops from 246 to 155 MB at `K = 430` and from 464 to 280 MB at
  `K = 860`. Corpus parity holds on `everystate` and TLC.

- *Linear-time `extract/` DAG memoization and `shared_db` class index (done in the PR that closes [#185][#185]).* Eliminates exponential `Rc` DAG re-traversal (`value_reaches_db*`, `func_reaches_db`, `mark_value_sites`, `value_contains`, `collect_mutable_ids`, `forget_random`, `nesting`, `object_may_change`, `make_dirty`, `split_first_cond`, `unwrap_cond_leaves`, `collapse_cond_to_unknown`, `Value::same`, `plain_data`, `plain`) and `O(F^2)` full-project AST scans in `class_field_db_written*` (replaced by an immutable `Rc<ClassIndex>` and `Rc<WriteSet>` shared across `extract_once` fixed-point passes, while keeping `ModuleGraph` rebuilt per pass). Per-query negative taint memoization guards against pointer-reuse ABA (`taint_pinned`), mutual-recursion cycles (`taint_min_cycle`), and enclosing-frame reads (`taint_min_frame > base_frame` in `lookup_in`), verified across two clean-context soundness reviews. On Cloud Run (`--type large`, `--release --locked`, 7 interleaved rounds/side, 0 errors, byte-identical IR across all cases and all 114/114 corpus twins, full `everystate` == TLC parity): `dag_closure` (`N = 20`) drops from `632.44` to `3.91 ms` (161.9×), `dag_reaching` (`N = 22`) from `349.82` to `3.44 ms` (101.7×), `dag_instance` (`N = 22`) from `1,399.92` to `3.64 ms` (384.2×), `dag_mut_inst` (`N = 20`) from `537.40` to `3.55 ms` (151.2×), and `shared_db` (`F = 120`) from `1,049.32` to `69.00 ms` (15.2×); `catch-stress` runs in `0.7 s` / `100 MB` (catch) and `0.1 s` / `23 MB` (consumer).
- *Bounded `extract/` IR size, nesting depth, and memory on nested `try/catch` and multi-entity havocs (done in the PR that closes [#192][#192]).* Caps sequential `copy_tails` nesting at `MAX_COPY_TAIL_DEPTH = 8` before emitting a flat `Block`, forces `once = true` in `route_to_catch` when `op_count(handler) > 2` or catch places exceed 4, marks inner `try` bodies (`catch_body: true`) so outer `Router::block` places one catch point at inner `catch` entry instead of multiplying `O(depth)` catch points (preserving it before `Tx` rollbacks that contain havocs), groups contiguous same-site distinct-entity `Havoc` ops into one catch place, replaces `prune`'s cloning `ForEach` pre-scan with read-only `has_effect`, compacts redundant same-target opaque exits / unused blocks / same-site duplicate `Havoc` ops in `finalize::normalize`, and clears `process_db` after each entry point. Verified across two clean-context soundness reviews (Gemini 4 Neon; R2 `SOUND`), full workspace tests with `ANABASIS_REQUIRE_TLC=1` (`everystate` == TLC parity across all 114 corpus twins), 6 compiling mutation proofs (`rc=101`), and 114/114 byte-identical corpus IRs (IR stays v17). On Cloud Run (`--type large`, `--release --locked`, 7 interleaved rounds/side, clean C `fork`+`wait4` peak RSS, `err=0`): `nested_4x3_25ent` drops from `73.86` to `13.84 ms` (5.34×), peak RSS `43.56` to `13.10 MiB` (3.33×), pretty IR JSON `9.11 MB` to `0.84 MB` (10.89×), max depth `301` to `12` (25.08×), and ops `5,496` to `1,509` (3.64×); `flat_havoc_catch_12_25ent` drops from `106.50` to `4.57 ms` (23.29×), peak RSS `66.66` to `10.40 MiB` (6.41×), pretty IR JSON `26.30 MB` to `80.3 KB` (327.49×), max depth `301` to `3` (100.33×), and ops `8,126` to `354` (22.95×); `catch-stress` runs in `0.6 s` / `73 MB` (catch) and `0.1 s` / `19 MB` (consumer).
- *Precision on common write shapes (done in the PR that closes [#100][#100]).*
  Preserves precision in `extract/` for three common real-code write patterns
  without weakening soundness or changing IR v17: (1) conditional spreads in
  `data`/`where` (`...(cond ? { status: S } : {})`, `...(cond && { status: S })`,
  nested/multi-field spreads, and `cond ? { set: ... } : null`) via bounded
  `Value::CondObj` trees (`MAX_COND_LEAVES = 8`) with non-sensitive key
  collapsing and sound fallback to `to: "unknown"` / `havoc` + `uncovered` on
  unmodeled spreads, mutations, nested relation writes, or budget overflow;
  (2) compare-and-set and parent-relation filters written through TypeScript
  casts (`as`, `as const`, `<T>`, `!`, `satisfies`) and top-level `AND`
  clauses without ever strengthening filters or lifting `OR`/`NOT`/opaque
  `where`; and (3) synchronous helpers over already-fetched rows called without
  `await` (pure `for..of` loops, `.map`/`.filter`/`.some`/`.every`, sync
  validators) without emitting false unawaited-DB havoc while dropping
  unawaited `async` throws and keeping unawaited DB-reaching helpers as
  `havoc` + `uncovered`. Three new clean-origin corpus cases (`100a`, `100b`,
  `100c`) pass on `everystate`, TLC (identical verdicts and state counts), and
  real Postgres vitest + M5 conformance, and two clean-context soundness
  reviews (11 findings fixed with regression tests) verified zero false passes.
- *Provably read-only `Promise.all`/`Promise.allSettled`, batch `$transaction([...])`,
  and `try`/`catch`/`finally` without havoc (done in the PR that closes
  [#60][#60]).* Adds a shared read-only proof gate (`with_read_only_check`,
  `is_read_only_ops`, `classify_visited`) in `extract/interp/call.rs` so
  provably read-only `Promise.all([...])` (up to 3 single-statement active read
  branches, emitting all `k!` permutations to preserve reverse-order interleavings
  with external writers and preserving the returned tuple),
  `Promise.allSettled([...])` (swallowing async rejections soundly and returning
  `Value::Unknown`), batch `prisma.$transaction([...], opts?)` on the plain
  client outside transactions (emitting sequential reads in array order and
  returning the result tuple), and non-nested read-only `try`/`catch`/`finally`
  stop emitting spurious concurrency/batch/finally havoc while keeping all
  writes, locks, claims, raw SQL, detached `void` summaries, spreads, elisions,
  `Promise.race`/`Promise.any`, non-read-only `Promise.allSettled`, `>= 4`
  concurrent read branches, and throwing/nested DB-touching `finally` blocks
  100% fail-closed (`havoc` + `uncovered`). Verified across two clean-context
  soundness reviews (Gemini 4 Neon), 10 compiling mutation proofs (`rc=101`),
  and clean-origin corpus case `60-order-readonly-batch-promise-all` on
  `everystate`, TLC, and real Postgres + M5 conformance (IR stays v18).
- *Closed-key-set preservation for conditional object spreads (done in the PR
  that closes [#200][#200]).* Keeps `Value::Object` closed (`opaque: false`)
  when `Value::CondObj` overflows `MAX_COND_LEAVES` (= 8) or hits
  `expand_model_call`'s expansion budget, or when `...(cond && { ... })` /
  `...(cond ? { ... } : {})` spreads carry non-clean values such as untainted
  `Value::Mutable` helper results or non-pure expressions, eliminating false
  related-entity havocs on partial-update `data` builders while preserving
  `To::Unknown` for conditionally written `status`, relation-key nested-write
  havocs, `...rest` `absent` sets, and fail-closed opaque collapse on
  `||`/`??`, opaque branches, computed keys, accessors, `__proto__`, and
  DB/SQL/code property values (verified across two clean-context Gemini 4 Neon
  soundness reviews, 7 compiling mutation proofs, and new clean-origin corpus
  case `200-order-partial-update-spreads` passing on `everystate`, TLC 1.7.4,
  and real Postgres + M5 trace conformance; IR stays v18).
- *Soundness for stored delegates and transaction-escaping closures (done in the
  PR that closes [#73][#73]).* Database writes made through a delegate stored in
  an object property, array element, class field, mutable container, collection,
  or outer variable — or through a closure returned from or escaping
  `$transaction` / ambient `runInTx` — now emit `havoc` + `uncovered` instead of
  vanishing silently. Covers both same-process aliases (`Value::Mutable` with
  container links and property tracking) and cross-process shared state
  (instance/static class fields, module globals including barrel/namespace
  re-exports, converged via a monotone fixed-point pass), plus sibling soundness
  gaps (getters/setters, non-trivial constructors/field initializers, computed
  destructuring, detached `void` summaries, and `try/finally` taint) verified
  across two clean-context soundness reviews. All corpus IRs and verdicts remain
  unchanged on everystate and TLC.
- *Back-relation exclusion in nested writes and scalar-only bulk writes (done in
  the PR that closes [#127][#127]).* Table-driven precision in `adapter/`
  (`prisma/schema.rs`, `prisma/table.toml`, `table/mod.rs`, `table/calls.rs`)
  eliminates spurious related-entity havocs when Prisma nested writes descend
  into payloads whose generated input type omits the entering relation's inverse
  (`excludes_back_relation = true`, `create_only = true` for nested creates) or
  when bulk writes (`createMany`, `createManyAndReturn`, `updateMany`,
  `updateManyAndReturn`, and nested `createMany`/`updateMany`) accept scalar/FK
  fields only (`nested_writes = false`). Preserves fail-closed soundness on
  ambiguous/unparsed `@relation` pairs, multi-hop and self-relation re-entry
  (3-state visit lattice), `ON UPDATE CASCADE` (1+ hops, relation-input FK
  writes, `@updatedAt`, and non-FK-side `connect`/`disconnect`/`set`/
  `connectOrCreate`), `ON DELETE` cascades on concrete nested and top-level
  deletes, and `or_whole` updates on models with a scalar `data` field,
  verified across two clean-context soundness reviews (Gemini 4 Neon) and
  clean-origin corpus case `127-order-nested-lines` on `everystate`, TLC, and
  real Postgres. No IR or check report version bump.
- *Write summaries preserved across non-argument unfollowed calls (done in the PR
  that closes [#131][#131]).* Tracks argument provenance (`Value::SummaryArg`)
  and DB-reaching classes/arrow fields (`value_reaches_db_or_class`,
  `class_reaches_db_or_class`, isolated `summary_module_values` and
  `class_taint_with_classes` caches) during `void` write-summary extraction in
  `extract/`. Fire-and-forget hooks that parse HTTP responses (`res.json()`,
  `response.text()`), log via injected library loggers, call external SDKs, or
  dispatch statically keep field-level summaries (or zero havoc when only
  untracked fields/tables are written), while argument-chosen callees,
  non-plain-data arguments, dynamic invocation (`eval`, `Function`, `Reflect`,
  `import()`, `Proxy`), project namespace/module-init DB leaks, facade classes,
  and all `#125` Round-2 escape shapes stay conservatively collapsed to havoc.
  Verified across two clean-context soundness reviews (Gemini 4 Neon), 118
  regression scenarios, 12 compiling mutation proofs (`rc=101`), and
  clean-origin corpus case `131-order-hook-summary` on `everystate`, TLC 1.7.4,
  and real Postgres + M5 conformance. No IR or check report version bump.
- *Stateful havoc-only process equivalence reduction (done in the PR that closes
  [#61][#61]).* Extends `Collapse` in `check/model/compile.rs` (`HavocShape`,
  formal proof in [`model.md`](model.md#havoc-only-processes)) so real slices
  dominated by equivalent havoc-only processes stay constant in the number of
  equivalent processes without losing any reachable behavior or violation place:
  (1) Tier 1 (`Stateless`) strips no-op `Micro::IterStart` and clears
  `in_loop = false` on canonical `idle -> idle` actions so outside-transaction
  `for_each { havoc }` collapses with plain outside-tx havocs; (2) Tier 2a
  (`CanonicalInTx`, single-row models without parent/lease) collapses lock-free
  single-transaction havoc-only processes (even with heterogeneous havoc counts)
  by `(atomic, can_commit, can_rollback)` into one minimal representative
  collecting every `Havoc` and `Commit` place; (3) Tier 2b (`StatefulExact`,
  single-row models without parent/lease) collapses in-transaction havoc-only
  processes with `LockRow`/`LockKey` by exact BFS-canonicalized CFG under
  either a common scalar mutex (`has_common_mutex`: exact 1-to-1 strong
  bisimulation even for `instances = 1`) or single-row single-transaction
  invariance (`is_single_row_single_tx`: `Havoc`, `Commit`, and throwing
  `LockRow`). On clean-origin corpus case `61-order-havoc-symmetry` (real
  Postgres + M5 conformance, exact `everystate == TLC` parity across all 124
  corpus twins), 6 equivalent in-transaction cleanup handlers collapse to 1
  representative (`9 -> 4` compiled processes, `756` states at `instances = 2`
  matching 1 cleanup identically, and `972 -> 180` states on the 2-cleanup
  `instances = 1` reduced-vs-unreduced check). Verified with reduced-vs-unreduced
  `everystate == TLC` parity across `instances = 1, 2` and `symmetry = false, true`,
  8 compiling mutation proofs (`rc=101`), and a clean-context adversarial
  soundness review (Gemini 4 Neon, `Verdict: SOUND`). Remaining limits:
  multi-row (`rows > 1`), parent-row, and lease models, row-parameterized
  `LockKey`, non-throwing `LockRow` without a common mutex, and `havoc` before
  `LockKey` remain conservatively uncollapsed. No IR (`18`) or check report
  (`12`) version bump.
- *Configurable entry-point decorators (done in the PR that closes
  [#59][#59]).* `[entry_points] decorators = [...]` in `anabasis.toml` names
  extra library method decorators (such as webhook handlers, event listeners,
  or interval decorators) so decorated methods are extracted as concurrent
  `message` processes (`Trigger::Message { transport: Some(decorator), channel }`,
  IR v18 unchanged) with full NestJS DI and `[scope]` support instead of being
  omitted into `uncovered`. Validates identifier names and rejects duplicates at
  config parse time, preserves built-in NestJS decorator precedence on
  collisions, and keeps unconfigured, member-expression, default-imported, and
  decorated-field forms fail-closed in `uncovered`. Clean-origin corpus case
  `59-payment-webhook-decorator` passes on `everystate`, TLC, and real Postgres
  + M5 trace conformance, alongside `tests/entry_decorators.rs` and
  `adapter/tests.rs`.
- *Per-target in-memory write distrust (done in the PR that closes
  [#65][#65]).* Replaces the single project-wide `WriteSet` over-approximation
  in `extract/writes.rs` and hardens in-process dirty tracking across
  `extract/interp/{bind,call,compare,control,expr,member,mod}.rs` without
  changing IR (`18`) or check report (`12`) formats:
  writes to freshly allocated local plain objects/filters/DTOs (`const where =
  {}; where.status = status`), arrays/buffers/typed arrays/maps
  (`header[10] = 0`, `counts[k] = ...`), owned nested fresh containers
  (`result.bySource[k] = ...`, prototype-pollution-safe
  `config[method][field] = state`), fresh safe class instances
  (`Object.assign(new ResponseDto(), ...)` scoped to `this_fields` /
  `this_any` of that class hierarchy), and known-key
  `Object.assign`/`Reflect.set`/`Object.defineProperty` calls
  (`Object.assign(target, { exported: true })`) no longer poison `row.status`,
  `Date` lease checks, unrelated closed `data` literals, or client subclass
  methods across the project. Every adversarial aliasing, escape,
  prototype-pollution, custom-decorator, returning-constructor, `eval`,
  closure, rest/`arguments`, computed-call, `delete`, and `try/finally`
  mutation path stays conservatively distrusted (verified across two
  clean-context Gemini 4 Neon soundness reviews, 15 compiling mutation proofs
  at `rc=101`, `tests/per_object_writes.rs`, and clean-origin corpus case
  `65-order-filter-status-write` passing on `everystate`, TLC 1.7.4, and real
  Postgres + M5 conformance). Follow-up: ordinary-method `this` scoping
  landed in [#130][#130] below.
- *Ordinary-method `this` scoping (done in the PR that closes
  [#130][#130]).* Extends `WriteSet::of` in `extract/writes.rs` with a
  whole-project soundness audit (`OrdinaryThisAudit`) so `this` written by
  dynamic key (`Object.assign(this, init)`, `this[k] = v`) or handed out to a
  call (`onModuleInit() { this.bus.subscribe(this.handle.bind(this)); }`,
  `register(this)`) inside an ordinary instance method of an eligible class
  scopes to that class's hierarchy (`this_any`/`this_fields`) rather than
  poisoning `PrismaClient` subclass wrappers (`runTransaction`/`transaction`)
  and unrelated `row.status`/`Date` reads across the project. All adversarial
  `this`-rebind, extraction, prototype, decorator, global-aliasing, `thisArg`,
  proxy, and cross-file channels fail closed (verified across two clean-context
  Gemini 4 Neon soundness reviews with conservative round-2 collapses,
  `tests/ordinary_method_this.rs`, `tests/aliases.rs`, compiling mutation
  proofs at `rc=101`, and full `ANABASIS_REQUIRE_TLC=1` corpus parity). No IR
  (`18`) or check report (`12`) version bump.
- *Leading catch place in the plain catch form (done in the PR that closes
  [#117][#117]).* Aligns the inline plain catch form of `route` in
  `extract/ops.rs` with #115's `once` form by moving leading catch-place
  insertion into `Router::body` (covering leading `If`, `ForEach`, and `Block`
  while avoiding redundant wrapping on leading `Throw` or plain-rollback `Tx`),
  ensuring a pre-transaction catch place before every havoc-bearing `Tx`
  rollback (including `CountHavoc`), updating `exceeds_inline_places` and
  raising `MAX_INLINE_CATCH_PLACES` (`4 -> 5`) so corpus case
  `99-order-consumer-catch` stays inline with its added leading catch place,
  and verifying all corpus verdicts with exact `everystate == TLC` parity,
  `tests/plain_catch.rs`, compiling mutation proof (`rc=101`), and a
  clean-context adversarial soundness review (Gemini 4 Neon, `Verdict: SOUND`).
  No IR (`18`) or check report (`12`) version bump.
- *Validated DTO and scalar-object nested-write havoc narrowing (done in the PR
  that closes [#57][#57]).* Adds `adapter/table/dto.rs` wired into
  `nested_writes_in` (`adapter/table/calls.rs`) to prove a finite runtime key
  upper bound disjoint from the target Prisma model's relation fields for
  (1) NestJS HTTP `@Body()` concrete DTO classes (and nested `@ValidateNested` +
  `@Type` DTOs) under inline `ValidationPipe({ whitelist: true })` (auditing
  `tsconfig.json` `experimentalDecorators`/`emitDecoratorMetadata`, value
  imports, side-effect-free `class-validator` allowlist, pipe ordering across
  `@Body`/reversed `@UsePipes`/`NestFactory.create` bootstraps/`APP_PIPE`), and
  (2) unescaped internal scalar domain models (`new SomeModel(...)`), closed
  literals, `Object.assign({}, ...)`, and pure `.map`/`.filter`/`.slice`
  projections. All missing/unsafe pipes, declared/inherited relations,
  `@Transform`/`@Validate`/`@ValidateIf`, opaque heritage, mutations/escapes,
  and meta-programming channels stay fail-closed to full `havoc` + `uncovered`
  (verified across two clean-context Gemini 4 Neon soundness reviews with
  conservative round-2 collapses, `tests/nested_write_dto.rs`, 8 compiling
  mutation proofs at `rc=101`, and clean-origin corpus case
  `57-order-dto-nested-write` on `everystate`, TLC 1.7.4, and real Postgres +
  M5 conformance). No IR (`18`) or check report (`12`) version bump.
- *Proxy-backed ambient client subclass wrappers and `TxContext` helpers (done
  in the PR that closes [#213][#213]).* Extends `client_subclass_member` in
  `extract/interp/member.rs` and ambient wrapper recognition in
  `extract/interp/ambient.rs` so configured `[transactions] wrappers` methods on
  `[transactions] ambient` `PrismaClient` subclasses (including constructors
  returning a verified read-only `new Proxy(this, { get })` and projects with
  unrelated dynamic writes `headers[key] = value`), private same-class
  `super.$transaction` forwarding helpers (`openTransaction`), encapsulated
  static `AsyncLocalStorage` context classes (`getStore`, `get tx`,
  `hasTransaction`, `run`, `afterCommit`), post-work snapshot queues
  (`let afterCommit = []; ... afterCommit = [...TxContext.getStore()!.afterCommit];`),
  and both `()` and `(tx)` callbacks extract cleanly into `transaction` +
  post-commit `for_each` ops. Every unsafe override, proxy/prototype/holder/
  decorator/reflection/generator bypass fails closed to `havoc` + `uncovered`
  (verified across two clean-context Gemini 4 Neon soundness reviews with
  conservative round-2 collapses, 99 scenarios in
  `tests/ambient_context_wrapper.rs`, 6 compiling mutation proofs at `rc=101`,
  and clean-origin corpus case `213-order-ambient-context-wrapper` passing on
  `everystate`, TLC 1.7.4, and real Postgres + M5 conformance). No IR (`18`) or
  check report (`12`) version bump.

Calls resolved through dependency injection, function values, and callbacks
([#66][#66]), done in the PR that closes it:

- *Function values (merged, PR [#152][#152]).* A callee the code picks at run
  time among values it names (a ternary, `??` and `||` fallbacks, a factory
  that returns one of several implementations, a constant map of strategy
  objects looked up by a key) runs every target as an alternative ("A or B");
  a choice that may be anything else (request data, a map filled at run time,
  a package's function, more than 8 targets) stays `havoc` and `uncovered`.
  Corpus cases `44-payment-strategy-map` and `126-payout-rail-choice`; the
  check report counts call sites by targets (`calls`, check report v8).
- *NestJS DI providers and callbacks (done in the PR that closes [#66][#66]).*
  Module-graph resolution covers `@Module({ providers, imports, exports })`
  (including re-exported modules, single-token re-exports, and `@Global()`),
  `useClass`, `useExisting` (scoped to the declaring module), safe `useValue`
  instances, and pure `useFactory` expressions (constructing safe instances,
  returning closures, or branching over injected providers), with custom
  tokens (`@Inject(TOKEN)` for strings, symbols, constants, and abstract
  classes) under the explicit `MAX_CALLEES = 8` budget. Callbacks passed as
  arguments preserve captured lexical environments (`Func::env`), `fn.bind`
  receivers across `.call`/`.apply`, closed options objects with safe methods,
  and known tuple spreads. Corpus cases `43-order-di-tokens` and
  `45-job-callback` match on everystate, TLC, and Postgres 18 with zero false
  alarms. Dynamic/incomplete module graphs, `useValue` object-literal
  singletons, overloaded/non-trivial constructors, late-bound or escaping
  callbacks, mutated containers, spread-tail `.call`/`.apply`, and choices
  over 8 targets stay `havoc` + `uncovered`.

- **Refinement against a small spec of intent** ([#25][#25],
  [refinement.md](refinement.md)): `[[refinements]]` in `anabasis.toml` maps an
  extracted entity model to a hand-written `.tla` spec via `INSTANCE ... WITH`,
  checks `Init => Abs!Init`, `[][Abs!Next]_absVars`, and named
  invariants/properties with `everystate` == TLC parity, reports structured
  results in `check` v11 / SARIF, and exposes `check::refine::slices` used by
  `anabasis mutate` (#165) to score hand-written `.tla` specs directly against
  TypeScript mutations.

The [Later][m5] milestone holds what needs its own plan first: MySQL semantics
([#31][#31]), and liveness promises that credit repairs ([#86][#86],
[why](model.md#promises-about-what-happens-later)).

## No per-framework adapters

anabasis does not grow one adapter per framework or ORM.
Express, Fastify and Hono ([#29][#29]) and TypeORM, Drizzle, Kysely and raw
`pg` ([#30][#30]) are closed as not planned, and the v2.x milestones are
closed. Instead:

- entry points become generic: any exported function or method that
  reaches the database may run at any time ([#136][#136]); NestJS knowledge
  stays only as optional precision;
- a data-access library's calls are data, not code
  ([the data-access table](data-access-table.md), [#135][#135]).

The [research note on document stores](research/document-stores.md) stays
as research.

## Shipped

What each one does today is in [`model.md`](model.md), [`ir.md`](ir.md)
and [`formats.md`](formats.md); its acceptance tests are in its pull
request.

- **M0 to M4**: corpus (PR [#1][#1]), extraction ([#4][#4]), TLA+ and
  checking ([#5][#5]), `watch` and `--changed` ([#6][#6]), user promises
  and slicing ([#7][#7]). Acceptance in [`plan.md`](plan.md#milestones).
- **v0.5, trace conformance (M5)**: [#9][#9] to [#11][#11], PR [#34][#34].
- **v0.6, first contact with real code**: [#12][#12] to [#14][#14], PR
  [#72][#72], [the field report](field-report.md).
- **v1.0, easy to adopt**: distribution and the Action ([#15][#15] to
  [#17][#17], PR [#35][#35]), versioned formats and SARIF ([#18][#18],
  [#20][#20], PR [#53][#53]), quickstart and contributor path ([#19][#19],
  [#21][#21], PR [#54][#54]), stack-neutral IR ([#28][#28], PR [#56][#56]);
  releases 0.7.0 to 0.7.2 (PRs [#78][#78], [#81][#81], [#90][#90]).
- **v1.x, outside world and scale**: declared assumptions ([#22][#22], PR
  [#67][#67]), several rows and symmetry ([#23][#23], [#39][#39], PR
  [#79][#79]), CEGAR, refining the abstraction ([#24][#24], PR [#74][#74]).
- **v1.x, richer promises and real-backend patterns**: precision pack
  ([#36][#36], PRs [#77][#77], [#85][#85]), ambient transactions
  ([#37][#37], PR [#69][#69]), `Decimal` ([#38][#38], PR [#80][#80]),
  related rows ([#40][#40], PR [#84][#84]), unique keys ([#41][#41], PR
  [#87][#87]), related-row filters ([#42][#42], PR [#83][#83]), steps and
  history ([#43][#43], PR [#76][#76]), lookup tables ([#44][#44], PR
  [#75][#75]), outbox and calls ([#45][#45], PR [#82][#82]), leases
  ([#46][#46], PR [#71][#71]), baseline ([#47][#47], PR [#70][#70]),
  liveness as promises ([#26][#26], PR [#88][#88]), the loader on a
  monorepo ([#96][#96], [#97][#97], PR [#104][#104]), catch paths and the
  client's own wrapper ([#98][#98], [#99][#99], PR [#108][#108]), declared
  scope ([#102][#102], PR [#105][#105]), in-memory writes ([#120][#120],
  [#124][#124], PR [#132][#132]), static-field stores and rest
  destructuring ([#121][#121], [#122][#122], PR [#129][#129]), mirror-enum
  tables ([#123][#123], PR [#128][#128]), write summaries ([#125][#125], PR
  [#133][#133]).
- **v1.x, check fits in CI**: one run per model ([#91][#91], PR
  [#94][#94]), a budget per model ([#92][#92], PR [#95][#95]), one entity's
  model ([#101][#101], PR [#103][#103]), paths past opaque tests
  ([#106][#106], PR [#112][#112]), scoped slices ([#116][#116], PR
  [#119][#119]); and, outside a milestone, catch-heavy code ([#111][#111],
  PR [#114][#114]) and joins written once ([#115][#115], PR [#118][#118]).

[m5]: https://github.com/IsraelAraujo70/anabasis/milestone/5
[m12]: https://github.com/IsraelAraujo70/anabasis/milestone/12
[m13]: https://github.com/IsraelAraujo70/anabasis/milestone/13
[m14]: https://github.com/IsraelAraujo70/anabasis/milestone/14
[m15]: https://github.com/IsraelAraujo70/anabasis/milestone/15
[m16]: https://github.com/IsraelAraujo70/anabasis/milestone/16
[#1]: https://github.com/IsraelAraujo70/anabasis/pull/1
[#4]: https://github.com/IsraelAraujo70/anabasis/pull/4
[#5]: https://github.com/IsraelAraujo70/anabasis/pull/5
[#6]: https://github.com/IsraelAraujo70/anabasis/pull/6
[#7]: https://github.com/IsraelAraujo70/anabasis/pull/7
[#9]: https://github.com/IsraelAraujo70/anabasis/issues/9
[#11]: https://github.com/IsraelAraujo70/anabasis/issues/11
[#12]: https://github.com/IsraelAraujo70/anabasis/issues/12
[#14]: https://github.com/IsraelAraujo70/anabasis/issues/14
[#15]: https://github.com/IsraelAraujo70/anabasis/issues/15
[#17]: https://github.com/IsraelAraujo70/anabasis/issues/17
[#18]: https://github.com/IsraelAraujo70/anabasis/issues/18
[#19]: https://github.com/IsraelAraujo70/anabasis/issues/19
[#20]: https://github.com/IsraelAraujo70/anabasis/issues/20
[#21]: https://github.com/IsraelAraujo70/anabasis/issues/21
[#22]: https://github.com/IsraelAraujo70/anabasis/issues/22
[#23]: https://github.com/IsraelAraujo70/anabasis/issues/23
[#24]: https://github.com/IsraelAraujo70/anabasis/issues/24
[#25]: https://github.com/IsraelAraujo70/anabasis/issues/25
[#26]: https://github.com/IsraelAraujo70/anabasis/issues/26
[#28]: https://github.com/IsraelAraujo70/anabasis/issues/28
[#29]: https://github.com/IsraelAraujo70/anabasis/issues/29
[#30]: https://github.com/IsraelAraujo70/anabasis/issues/30
[#31]: https://github.com/IsraelAraujo70/anabasis/issues/31
[#33]: https://github.com/IsraelAraujo70/anabasis/issues/33
[#34]: https://github.com/IsraelAraujo70/anabasis/pull/34
[#35]: https://github.com/IsraelAraujo70/anabasis/pull/35
[#36]: https://github.com/IsraelAraujo70/anabasis/issues/36
[#37]: https://github.com/IsraelAraujo70/anabasis/issues/37
[#38]: https://github.com/IsraelAraujo70/anabasis/issues/38
[#39]: https://github.com/IsraelAraujo70/anabasis/issues/39
[#40]: https://github.com/IsraelAraujo70/anabasis/issues/40
[#41]: https://github.com/IsraelAraujo70/anabasis/issues/41
[#42]: https://github.com/IsraelAraujo70/anabasis/issues/42
[#43]: https://github.com/IsraelAraujo70/anabasis/issues/43
[#44]: https://github.com/IsraelAraujo70/anabasis/issues/44
[#45]: https://github.com/IsraelAraujo70/anabasis/issues/45
[#46]: https://github.com/IsraelAraujo70/anabasis/issues/46
[#47]: https://github.com/IsraelAraujo70/anabasis/issues/47
[#49]: https://github.com/IsraelAraujo70/anabasis/issues/49
[#50]: https://github.com/IsraelAraujo70/anabasis/issues/50
[#51]: https://github.com/IsraelAraujo70/anabasis/issues/51
[#52]: https://github.com/IsraelAraujo70/anabasis/issues/52
[#53]: https://github.com/IsraelAraujo70/anabasis/pull/53
[#54]: https://github.com/IsraelAraujo70/anabasis/pull/54
[#56]: https://github.com/IsraelAraujo70/anabasis/pull/56
[#57]: https://github.com/IsraelAraujo70/anabasis/issues/57
[#59]: https://github.com/IsraelAraujo70/anabasis/issues/59
[#60]: https://github.com/IsraelAraujo70/anabasis/issues/60
[#61]: https://github.com/IsraelAraujo70/anabasis/issues/61
[#65]: https://github.com/IsraelAraujo70/anabasis/issues/65
[#66]: https://github.com/IsraelAraujo70/anabasis/issues/66
[#67]: https://github.com/IsraelAraujo70/anabasis/pull/67
[#69]: https://github.com/IsraelAraujo70/anabasis/pull/69
[#70]: https://github.com/IsraelAraujo70/anabasis/pull/70
[#71]: https://github.com/IsraelAraujo70/anabasis/pull/71
[#72]: https://github.com/IsraelAraujo70/anabasis/pull/72
[#73]: https://github.com/IsraelAraujo70/anabasis/issues/73
[#74]: https://github.com/IsraelAraujo70/anabasis/pull/74
[#75]: https://github.com/IsraelAraujo70/anabasis/pull/75
[#76]: https://github.com/IsraelAraujo70/anabasis/pull/76
[#77]: https://github.com/IsraelAraujo70/anabasis/pull/77
[#78]: https://github.com/IsraelAraujo70/anabasis/pull/78
[#79]: https://github.com/IsraelAraujo70/anabasis/pull/79
[#80]: https://github.com/IsraelAraujo70/anabasis/pull/80
[#81]: https://github.com/IsraelAraujo70/anabasis/pull/81
[#82]: https://github.com/IsraelAraujo70/anabasis/pull/82
[#83]: https://github.com/IsraelAraujo70/anabasis/pull/83
[#84]: https://github.com/IsraelAraujo70/anabasis/pull/84
[#85]: https://github.com/IsraelAraujo70/anabasis/pull/85
[#86]: https://github.com/IsraelAraujo70/anabasis/issues/86
[#87]: https://github.com/IsraelAraujo70/anabasis/pull/87
[#88]: https://github.com/IsraelAraujo70/anabasis/pull/88
[#89]: https://github.com/IsraelAraujo70/anabasis/issues/89
[#90]: https://github.com/IsraelAraujo70/anabasis/pull/90
[#91]: https://github.com/IsraelAraujo70/anabasis/issues/91
[#92]: https://github.com/IsraelAraujo70/anabasis/issues/92
[#93]: https://github.com/IsraelAraujo70/anabasis/issues/93
[#94]: https://github.com/IsraelAraujo70/anabasis/pull/94
[#95]: https://github.com/IsraelAraujo70/anabasis/pull/95
[#96]: https://github.com/IsraelAraujo70/anabasis/issues/96
[#97]: https://github.com/IsraelAraujo70/anabasis/issues/97
[#98]: https://github.com/IsraelAraujo70/anabasis/issues/98
[#99]: https://github.com/IsraelAraujo70/anabasis/issues/99
[#100]: https://github.com/IsraelAraujo70/anabasis/issues/100
[#101]: https://github.com/IsraelAraujo70/anabasis/issues/101
[#102]: https://github.com/IsraelAraujo70/anabasis/issues/102
[#103]: https://github.com/IsraelAraujo70/anabasis/pull/103
[#104]: https://github.com/IsraelAraujo70/anabasis/pull/104
[#105]: https://github.com/IsraelAraujo70/anabasis/pull/105
[#106]: https://github.com/IsraelAraujo70/anabasis/issues/106
[#108]: https://github.com/IsraelAraujo70/anabasis/pull/108
[#109]: https://github.com/IsraelAraujo70/anabasis/issues/109
[#110]: https://github.com/IsraelAraujo70/anabasis/issues/110
[#111]: https://github.com/IsraelAraujo70/anabasis/issues/111
[#112]: https://github.com/IsraelAraujo70/anabasis/pull/112
[#113]: https://github.com/IsraelAraujo70/anabasis/issues/113
[#114]: https://github.com/IsraelAraujo70/anabasis/pull/114
[#115]: https://github.com/IsraelAraujo70/anabasis/issues/115
[#116]: https://github.com/IsraelAraujo70/anabasis/issues/116
[#117]: https://github.com/IsraelAraujo70/anabasis/issues/117
[#118]: https://github.com/IsraelAraujo70/anabasis/pull/118
[#119]: https://github.com/IsraelAraujo70/anabasis/pull/119
[#120]: https://github.com/IsraelAraujo70/anabasis/issues/120
[#121]: https://github.com/IsraelAraujo70/anabasis/issues/121
[#122]: https://github.com/IsraelAraujo70/anabasis/issues/122
[#123]: https://github.com/IsraelAraujo70/anabasis/issues/123
[#124]: https://github.com/IsraelAraujo70/anabasis/issues/124
[#125]: https://github.com/IsraelAraujo70/anabasis/issues/125
[#127]: https://github.com/IsraelAraujo70/anabasis/issues/127
[#128]: https://github.com/IsraelAraujo70/anabasis/pull/128
[#129]: https://github.com/IsraelAraujo70/anabasis/pull/129
[#130]: https://github.com/IsraelAraujo70/anabasis/issues/130
[#131]: https://github.com/IsraelAraujo70/anabasis/issues/131
[#132]: https://github.com/IsraelAraujo70/anabasis/pull/132
[#133]: https://github.com/IsraelAraujo70/anabasis/pull/133
[#134]: https://github.com/IsraelAraujo70/anabasis/issues/134
[#135]: https://github.com/IsraelAraujo70/anabasis/issues/135
[#136]: https://github.com/IsraelAraujo70/anabasis/issues/136
[#137]: https://github.com/IsraelAraujo70/anabasis/issues/137
[#138]: https://github.com/IsraelAraujo70/anabasis/pull/138
[#139]: https://github.com/IsraelAraujo70/anabasis/pull/139
[#140]: https://github.com/IsraelAraujo70/anabasis/issues/140
[#141]: https://github.com/IsraelAraujo70/anabasis/issues/141
[#142]: https://github.com/IsraelAraujo70/anabasis/pull/142
[#143]: https://github.com/IsraelAraujo70/anabasis/issues/143
[#144]: https://github.com/IsraelAraujo70/anabasis/pull/144
[#145]: https://github.com/IsraelAraujo70/anabasis/issues/145
[#153]: https://github.com/IsraelAraujo70/anabasis/issues/153
[#156]: https://github.com/IsraelAraujo70/anabasis/issues/156
[#157]: https://github.com/IsraelAraujo70/anabasis/issues/157
[#158]: https://github.com/IsraelAraujo70/anabasis/issues/158
[#159]: https://github.com/IsraelAraujo70/anabasis/issues/159
[#160]: https://github.com/IsraelAraujo70/anabasis/issues/160
[#146]: https://github.com/IsraelAraujo70/anabasis/issues/146
[#147]: https://github.com/IsraelAraujo70/anabasis/issues/147
[#150]: https://github.com/IsraelAraujo70/anabasis/issues/150
[#152]: https://github.com/IsraelAraujo70/anabasis/pull/152
[#162]: https://github.com/IsraelAraujo70/anabasis/issues/162
[#163]: https://github.com/IsraelAraujo70/anabasis/issues/163
[#164]: https://github.com/IsraelAraujo70/anabasis/issues/164
[#165]: https://github.com/IsraelAraujo70/anabasis/issues/165
[#172]: https://github.com/IsraelAraujo70/anabasis/issues/172
[#185]: https://github.com/IsraelAraujo70/anabasis/issues/185
[#192]: https://github.com/IsraelAraujo70/anabasis/issues/192
[#196]: https://github.com/IsraelAraujo70/anabasis/issues/196
[#200]: https://github.com/IsraelAraujo70/anabasis/issues/200
[#213]: https://github.com/IsraelAraujo70/anabasis/issues/213
