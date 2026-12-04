# Refinement against a hand-written TLA+ spec

`anabasis check` can verify that the TLA+ model extracted from a TypeScript
backend **refines** a hand-written `.tla` specification of intent ([#25][#25]).
Every behaviour the extracted concrete model can take must match an initial
state and a sequence of stuttering or abstract steps of the hand-written spec,
and preserve any named abstract invariants or properties.

This closes the gap between hand-written TLA+ specs (`anabasis tla`) and real
code (`anabasis check`), and gives `anabasis mutate` ([#165][#165]) a direct
way to score hand-written `.tla` specs against TypeScript code mutations.

## Configuration (`anabasis.toml`)

Declare one `[[refinements]]` table per refinement check:

```toml
[[refinements]]
name = "order-lifecycle"
spec = "specs/OrderLifecycle.tla"
entity = "Order"
invariants = ["TypeOK"]

[refinements.mapping]
state = "committed"
```

For an entity with numeric or enum fields (such as a wallet or ledger):

```toml
[[refinements]]
name = "wallet-ledger"
spec = "specs/WalletSpec.tla"
entity = "Wallet"
fields = ["balance"]
init = "Init"
next = "Next"
vars = "vars"
invariants = ["TypeOK", "BalanceNonNegative", "ClosedIsEmpty"]

[refinements.mapping]
state = "committed"
balance = "IF committed = \"absent\" THEN 0 ELSE cvals.balance"

[refinements.constants]
MAX_WITHDRAW = "2"
```

| Field | Required | Meaning |
|---|---|---|
| `name` | yes | Unique name of the refinement check (used in reports and SARIF rule `refinement/<name>`). |
| `spec` | yes | Path to the hand-written `.tla` file, relative to the project root. The file must declare `---- MODULE <Stem> ----` matching its filename stem. |
| `entity` (or `entities`) | yes | Prisma model name whose extracted concrete model is checked. `entities` is accepted as a one-element list (`["Order"]`); multi-entity joint concrete models are not yet supported and are refused explicitly rather than checked partially. |
| `fields` | no | Tracked numeric (`Int`, `Decimal`) or non-status `enum` fields of `entity`. Schema fields referenced as `row.<field>`, `cvals.<field>`, or `vals.<field>` in `mapping` are also extracted automatically. |
| `mapping` | yes | Map from **every** `VARIABLE` declared by `spec` (and any local module it `EXTENDS`) to a state-level concrete TLA+ expression. Missing or extra keys are an error. |
| `constants` | no | Map from **every** `CONSTANT` declared by `spec` (and any local module it `EXTENDS`) to a constant-level TLA+ expression. Missing or extra keys are an error. |
| `init`, `next`, `vars` | no | Operator names in `spec` for initial states (default `"Init"`), next-state relation (default `"Next"`), and abstract variable tuple (default `"vars"` when defined in `spec`, otherwise the tuple of all mapped abstract variables in declaration order). Mutually exclusive with `spec_op`. |
| `spec_op` | no | Name of a temporal specification operator in `spec` (e.g. `"Spec"` where `Spec == Init /\ [][Next]_vars`) checked directly as a `PROPERTY`. Mutually exclusive with `init`, `next`, and `vars`. |
| `invariants` | no | Named state invariants in `spec`, checked as `INVARIANT` on every reachable concrete state. |
| `properties` | no | Named action or temporal properties in `spec`, checked as `PROPERTY`. |

## Concrete state available in `mapping`

A refinement mapping translates concrete states of the extracted entity model
into abstract states of the hand-written spec. Because the concrete model omits
`committed` and `cvals` when every transaction folds into a single step (or no
transaction exists), the refinement module always provides stable aliases so a
mapping never breaks when transactions are added, removed, or mutated:

- `committed` — the row's committed status (`"absent"` before creation, else an
  enum member of `States`; `"present"` when the entity has no status enum).
  Aliased to `status` when the concrete model has no multi-step transactions.
- `cvals` — record of the row's committed tracked fields (`cvals.<field>`),
  present whenever the refinement tracks numeric or enum fields. Aliased to
  `vals` when the concrete model has no multi-step transactions. Non-status
  Prisma `enum` fields are encoded as `0..N-1` integer indices in declaration
  order (unlike `status`, which uses enum member strings).
- `status` / `vals` — the row's current (possibly uncommitted) status and
  tracked fields. Referencing `status`, `vals`, or any lock variable
  (`rowLock`, `adv`, `atomic`, `vlk`) disables collapse/merge reductions
  automatically so every intermediate transaction write and lock acquisition
  remains observable.
- `row` — record of the committed row (`[status |-> committed, <field> |-> cvals.<field>, ...]`;
  when a model has a non-enum `status` field tracked as a number, `row.status`
  is `cvals.status`).
- `States`, `Values`, `Nums`, `NaN` — the concrete model's status and value
  domains.

Internal generated variables (`step`, `event`, `trail`, per-process `p<N>`,
symmetry model values `k<N>_<M>`, `active`, `Halt`, `UnderBudget`, `RunNo`,
`rf`, `did`, `Runs_*`, `Idle_*`, and `Anabasis*`) and module-qualified `!`
expressions cannot be referenced in `mapping` or `constants`. Mapping
expressions must be state-level (no priming `'`, no temporal operators, and no
`TLCGet`/`TLCSet`/`Print`/`PrintT`).

## Generated TLA+ refinement check

For each refinement, anabasis compiles the entity's concrete model (tracking
`status` when present plus the refinement's `fields` and any write-filter
dependencies) into a concrete module `<Concrete>.tla`, copies `spec` and any
local modules it `EXTENDS` or `INSTANCE`s into an isolated working directory,
and emits a refinement module `<Refine>.tla` plus `<Refine>.cfg`:

```tla
---- MODULE Anabasis_Refine_order_lifecycle ----
EXTENDS Anabasis_Refine_order_lifecycle_Concrete

committed == status   \* emitted only when the concrete model has no multi-step tx
row == [status |-> committed]

AnabasisAbs == INSTANCE OrderLifecycle WITH
    state <- committed

AnabasisRefInit == AnabasisAbs!Init
AnabasisRefStep == [][AnabasisAbs!Next]_(AnabasisAbs!vars)
AnabasisRefInv_0 == AnabasisAbs!TypeOK
====
```

The configuration checks `SPECIFICATION Spec`, `PROPERTY AnabasisRefInit`,
`PROPERTY AnabasisRefStep` (or `PROPERTY AnabasisRefSpec` when `spec_op` is
set), each `INVARIANT AnabasisRefInv_i`, each `PROPERTY AnabasisRefProp_i`,
`INVARIANT UnderBudget`, and `CHECK_DEADLOCK FALSE`.

- **Safety refinements** (all obligations are initial-state predicates,
  `[][A]_v` action properties, or state invariants) run with `VIEW Fingerprint`
  and `SYMMETRY Sym` (unless `mapping` references lock variables `rowLock`,
  `adv`, `atomic`, or `vlk`, in which case symmetry and collapse are disabled),
  giving identical verdicts, distinct state counts, and counterexamples on
  `everystate` and TLC.
- **Temporal liveness properties** (when `spec_op` or `properties` includes
  `WF_`, `SF_`, `<>`, or `~>`) omit `VIEW Fingerprint` and `SYMMETRY Sym` so
  `everystate` and TLC evaluate the full state graph with exact parity.
- **Bounded integers**: when the concrete model tracks numeric fields,
  out-of-range transitions are still enabled in `Next` (tagged with `Halt` in
  `event'`) so invariants and `[][Abs!Next]_absVars` check them before
  `ACTION_CONSTRAINT AnabasisNoHalt` stops exploring past `Followed`. If an
  uncommitted transaction write leaves `Followed` while a safety refinement
  still holds, anabasis widens `Followed` up to `MAX_REFINEMENTS` rounds (as
  for user promises) and notes any remaining bound truncation in `report.notes`.
  For temporal liveness properties, hitting a numeric bound reports `too-large`
  (never `holds`) because halted transitions are omitted from the liveness graph.

## Soundness contract

1. **No false passes on `havoc`.** Code the extractor cannot follow becomes a
   `havoc` transition (changing `status`/`committed` and `vals`/`cvals` to any
   value or `"absent"`). If that transition violates `Init`,
   `[][Abs!Next]_absVars`, or any invariant/property, refinement reports
   `violated` with a concrete `file:line` trace pointing at every distinct
   havoc site. `single_active_run` is disabled on refinement models so
   concurrent runs are never collapsed under a weak abstract spec.
2. **Fail closed on misconfiguration and unsupported TLA+.** Missing `.tla`
   files, paths escaping the project root (`..` or symlinks), module-name
   mismatches, syntax errors, duplicate or colliding refinement names,
   unknown entities or untrackable/unknown fields (including in `mapping`),
   unmapped or unknown abstract `VARIABLES`/`CONSTANTS`, higher-order
   `CONSTANT Op(_)`, `ASSUME` statements (which TLC/everystate ignore inside
   `INSTANCE`), missing or `LOCAL` operators, theorems named as obligations,
   primed/temporal/internal/module-qualified expressions in `mapping` or
   `constants`, multi-module `.tla` files, local files shadowing standard or
   native modules, and unsupported or TLC-divergent TLA+ constructs
   (`RandomElement`, `Randomization`, `TLCGet`/`TLCSet`/`Print`/`PrintT`,
   external-effect `IOUtils`, unembedded `CSV`/`Json`/`Statistics`/`CBOR`/`GraphViz`,
   Java-only or divergent CommunityModules overrides — including across
   transitive `EXTENDS`/`INSTANCE` aliases) all fail with exit code `2` before
   checking — never skipped and never reported as `holds`.
3. **Budget respected.** Hitting `[check.budget]` reports `too-large` (never
   `holds`) and exits with `[check.budget] exit` (default `3`).
4. **Checker parity.** The refinement test suite (`crates/anabasis/tests/refine.rs`)
   runs every case on both `everystate` and TLC (`ANABASIS_REQUIRE_TLC=1`) and
   requires the same verdict, distinct state count, and violation kind.

## Reports, SARIF, baseline, and `mutate` API

- **JSON (`check` v11)**: `Report::refinements` (`skip_serializing_if = "Vec::is_empty"`,
  so non-refinement reports stay unchanged except for `"check": 11`). Each
  `RefinementReport` carries `name`, `spec`, `module`, `entity`, `verdict`,
  `findings` (each with `kind` in `init` / `step` / `invariant` / `property`,
  `property`, `at`, `function`, and concrete `trace`), `slice`,
  `instances`, `values`, `states`, `runs`, `seconds`, `notes`, `growth`, and
  `scope`. See [`formats.md`](formats.md#refinements).
- **SARIF**: rule id `refinement/<name>`, `error` result at the violating
  TypeScript line with `relatedLocations` pointing at the `.tla` spec and a
  `codeFlow` for the concrete trace; caveats emit `caveat` note results at the
  spec file.
- **Baseline**: refinement findings intentionally do **not** participate in
  `anabasis.baseline.toml`. Because refinement checking stops on the first
  counterexample, accepting one violation would silently hide deeper or sibling
  bugs in the same refinement. `anabasis.baseline.toml` entries with
  `promise = "refinement/..."` fail closed with exit code `2`, and a valid
  baseline for built-in or user promises never suppresses a violated refinement.
- **Incremental & entity filtering**: `anabasis check --entity <E>` runs only
  refinements covering `<E>` and lists the rest in `not_selected`;
  `anabasis check --changed <REF>` skips a refinement only when both its IR
  slice (including cross-entity decimal metadata) and the `.tla` spec (plus
  local transitive modules) are unchanged.
- **Mutation scoring (`anabasis mutate`, `"mutate": 2`)**: `anabasis mutate`
  ([`stryker.md`](stryker.md), [#165][#165]) automatically scores declared
  `[[refinements]]` alongside built-in and user promises via
  `check::refine::{slices_of, RefinementSlice, check_slice}`. Only refinements
  whose concrete slice changed are re-checked (`covered_by` names
  `<Entity>: refinement/<name>`, `killed_by` carries `promise: "refinement/<name>"`,
  `kind`, and `property`); over-budget or already-violated refinements on the
  original project are skipped without re-running the checker (yielding
  `unknown` when changed and not killed elsewhere); `--entity` compiles only
  selected refinements; and `not_modeled` / `invalid` / opaque-trace guards
  always precede `killed`.
- **Rust API**: `check::refine::slices(...)` / `slices_of(...)` build
  comparable `RefinementSlice` values exposing `key()`, `entities()`,
  `covers_entity(name)`, and `PartialEq` over the primary/referenced concrete
  entities, decimal metadata, kept processes, and spec files;
  `check::refine::check_slice(...)` / `check::refine::check_all(...)` check
  only the refinements whose slice changed.

[#25]: https://github.com/IsraelAraujo70/anabasis/issues/25
[#165]: https://github.com/IsraelAraujo70/anabasis/issues/165
