# everystate, vendored

This crate is the Rust source of [everystate](https://github.com/mattzcarey/everystate),
a TLA+ model checker, MIT license, copyright (c) 2026 Matt Carey (see `LICENSE`).

- Upstream tag: `v0.4.13`
- Upstream commit: `dd2f6fb87f67991d9ce7bbaa52d88c33b7273b4e`

anabasis calls it as a library: `anabasis check` runs its command line in
process (`crates/anabasis-formal/src/tla_check/runner.rs`), and `formal`, `explore` and
`synthesize` use its model, evaluator and `conform`.

## Left out

- `test/` (upstream's test corpus, in TypeScript; part of it, such as
  `test/community/official`, carries other licenses), `bench/`, `scripts/`,
  `wasm/`, `examples/`, `skills/`, `docs/`, `bin/` and the npm package files.
- `lib/`: upstream's copies of the TLA+ CommunityModules and of the TLAPS
  library, which it embeds in `src/bundled.rs`. The modules anabasis ships come
  from the releases below instead. A model that extends another one (`Json`,
  `CSV`, `CBOR`, `GraphViz`, `Statistics`, ...) runs on upstream's binary and is
  refused here.
- `src/main.rs`, the command-line binary, and `src/suite.rs`, the runner of `everystate test`, which starts that binary. Upstream's binary always uses the `mimalloc`
  allocator; anabasis's does on musl, where the system's allocator holds back
  several workers (`crates/anabasis/Cargo.toml`).
- The `cdylib` build (for WebAssembly) and the optional `sqlite` feature.

## Changed

Each change is marked with an `anabasis:` comment.

### To run as a library, many checks in one process

Upstream checks one model per process and says so (`src/lib.rs`).

- `src/lib.rs`: the modules are public and `#[rustfmt::skip]`, so that
  `cargo fmt --all` leaves the code as upstream formats it.
- `src/intern.rs`, `src/codec.rs`, `src/eval.rs`, `src/stdlib.rs`, `src/cli.rs`,
  `src/par.rs`: what upstream keeps in statics is per check
  (`intern::StringTable`): the strings, TLC's later names (`LATE`), the names of
  the model values, the codes of strings (`CODES`) and the number of workers
  (`WORKERS`, which reading `TLCGet("config")` sets to 1). String ids decide the
  order of values; with one table for the whole process, the order a check sees,
  and so which of several counterexamples of one length it finds, would depend
  on the checks before it. The workers of a search take their main thread's.
- `src/arena.rs` (new, anabasis's), `src/modules.rs`, `src/eval.rs`,
  `src/parser.rs`, `src/compile.rs`, `src/par.rs`: a run frees what it allocates
  when it ends. Upstream leaks it on purpose, to get `&'static` references: the
  parsed modules, every definition, declaration and builtin (`modules::leak`),
  the bodies of `LET` (`parser.rs`) and the `Evaluator`. `arena::run` opens a run
  on its thread: what those places leak while it is open is dropped and freed,
  newest first, when it returns or unwinds. A thread gets one run: its other
  state (caches keyed by a node's address) outlives it. Each worker of a search
  opens a run of its own and drops its checker and model, which upstream forgets.
  In `compile.rs`, a `Comp` clears, when it is dropped, the compiled `LET` values
  it cached in their scopes, a cycle no drop frees. `tests/run_memory.rs` (new,
  anabasis's) counts the process's heap after runs with one and with three
  workers.
- `src/par.rs`: a worker that panics says so and the check fails; the main
  thread would wait for it for ever otherwise (upstream's process aborts).
  Dropping the workers waits for their threads to end, so that the next check
  starts without them. `par::prepare` does not spawn workers eagerly before
  `Init`; `Par::ready` spawns them lazily only when a level reaches the parallel
  threshold (`BIG_LEVEL` / 50 ms, or `EVERYSTATE_PAR_MIN`), avoiding `W`
  redundant model loads/compiles and thread joins on small checks.

### To tell what a predicate reads

- `src/stepmemo.rs`: `state_reads` is public. It gives the variables a predicate on
  one state may read, told from its text by `Reads`, which the step memos already
  use. anabasis ranks uncovered actions of a model by the invariants that read what
  they change (`crates/anabasis-formal/src/formal/risk.rs`). Upstream has nothing
  equivalent.

### To stop a run at a limit

Killing the process is not an option here, so `Host::cancelled` (`src/host.rs`)
stops a run from inside. A host that never does (`Host::has_cancel`) costs one
thread-local read at each of these points.

- `src/eval.rs`: `cancel_point` asks the host every 4096 calls and fails with
  `host::CANCELLED`. It is called by `check_stack`, for each binding of a product
  of bounds, in the element loops of compiled code (`src/compile.rs`) and of sets
  walked without being built (`src/value.rs`), by the sort of a large set, and
  at each step of the enumeration of the initial states (`src/checker.rs`).
  `src/model.rs` asks at every element while it closes the symmetry group.
- `src/checker.rs`: the search asks every 1024 states expanded on one thread,
  after the initial states (including after `par::init`) and after each level of the workers, and ends with the
  status `cancelled`.
- `src/par.rs`: while the main thread waits for the workers it asks its host, and
  sets `Engine::stop`, which the workers' host answers with; they ask at every
  state too. Upstream's workers cannot be stopped. `worker_main` also checks
  `stop` before loading/compiling (`factory`, `Checker::new`, `PreparedLiveness`),
  `Engine::wait_ready` sets `stop` on the first worker error while keeping that
  first reason, and `Par::ready` / `open_level` / `init_enum` exit cleanly on
  cancellation before or during worker startup without emitting a 1-worker
  fallback note or calling `hand_over`. When cancelled, `init`, `init_enum`,
  `level_ids`, and `level` return early without allocating merge/claim buffers, and
  `finish` skips `hand_over` on a cancelled run.
- `src/memlimit.rs`: `set_reclaim()` / `reclaim()` calls a registered binary
  allocator hook (e.g. `reclaim_mimalloc` / `mi_collect(true)` for `mimalloc`
  on musl), or falls back to `malloc_trim(0)` on glibc Linux,
  `malloc_zone_pressure_relief(NULL, 0)` on macOS, and `HeapCompact` on Windows
  so freed heap pages are returned to the OS between checks.
- `Host::state_limit`, `par::Overrun`: with a limit of states, a level that is
  sure to pass it is not finished by the workers. They stop at a prefix of the
  level and the one-thread search goes on from there, so that the limit is passed,
  or a violation before it found, at the same state as with one worker.

### `conform`

- `src/conform.rs`: `ConformOptions::hidden_actions` limits which actions an
  unobserved step may be; upstream lets any action happen unobserved, so a
  transition the system must not make conforms once `hidden` is large enough to
  insert the missing step. An observation may carry a `"burst"`, the actions of
  requests sent at the same time: any subset of them, each at most once and in
  any order, leads to that observation, and to no other. An entry's `"happened"`,
  taken from the answer to its request, says that the subset has it (`true`) or
  does not (`false`), and a `null` entry is a request that is no action. A `false` entry with
  `"when_disabled": true` also needs a state on the way that does not enable it. A burst
  with no effect needs no `stutter`. Unobserved steps may also come between the
  actions of the burst and the observation; an observation with an `"action"` is
  checked as a burst of one when `hidden` is above 0, for the same reason. The hint of a mismatch names the actions that
  would have to go unobserved instead of proposing a larger `-hidden`. With a
  list, an observation without an `"action"` after the first is no step: it is
  the state unchanged (`stutter`) or the one unobserved steps lead to, where
  upstream takes one step of any action, and the mismatch names the action that
  would explain it. `ConformOptions::reads` are the observations whose action is
  named by a step that only reads: when it is on the list, it may have happened
  unobserved before an earlier observation, once for each read (`Reads`,
  `Node::ahead`). `check_action` and `params_match` are public. Upstream
  has nothing equivalent. Since 0.4.7 it carries violations of invariants and of
  action properties along the candidate behaviours; the burst search does too.
- `src/model.rs`: `Model::next_name` is the name that every step of `Next`
  without an operator of its own gets, which `hidden_actions` refuses because it
  stands for any of them. `Model::next` is the next-state relation as written,
  which anabasis reads to refuse the name of any other group of actions.

### To refuse what SANY refuses

Upstream accepts these specs and checks them; TLC 1.7.4 and 1.8.0 exit 150.

- `src/parser.rs`: prefix `SUBSET`, `UNION` and `DOMAIN` take SANY's precedence
  range, 10-13 (`tla2sany/configuration/ConfigConstants`), instead of the book's
  8-8 and 9-9. Upstream rejects `UNION S \ T`, which SANY and TLC read as
  `(UNION S) \ T`, and accepts `SUBSET S \X T`, `DOMAIN f * 2` and `UNION S + 1`,
  which SANY rejects (#140).
- `src/ast.rs`, `src/parser.rs`, `src/modules.rs`: duplicate and shadowed symbols
  (#160). `Loader::process` rejects a declaration, definition, parameter, bound
  variable, `LAMBDA`, `LET` definition or `INSTANCE` that takes a name already in
  scope, in textual order; `RECURSIVE` declarations keep their arity and need a
  definition; the fixed operators (`=`, `\in`, `/\`, ...) cannot be redefined.
  Re-declaring a `VARIABLE` or `CONSTANT` of an `EXTENDS` module reuses the
  inherited declaration.
- The same three files: the scopes inside the proof of a theorem, whose steps the
  parser keeps instead of discarding, and the first `EXTENDS` that declares a
  name wins (#172).

### CommunityModules

- `src/community.rs`, `src/stdlib.rs`: a function the evaluator keeps unevaluated
  (a recursive sequence, graph or rational) is a valid argument of the native
  sequence, graph and rational operators; `Reverse` and `IsSuffix` take `""` as
  `<<>>`; `DyadicRationals!Reduce` and `Combinatorics!choose` fail where TLC's
  arithmetic does; `IOUtils!atoi` reads Java's decimal digits (#157).

### Compiler & evaluator (`compile.rs`, `eval.rs`)

- `src/compile.rs`:
  - `K::Unchanged` supports arbitrarily many variables and variable indices >= 64
    (removes the 32-variable / 64-index cap that forced wide specs onto the
    interpreter fallback).
  - `const_bool` folds pure boolean constants (literals, non-overridden
    `CONSTANTS`, local constants, zero-arg `LET`s, `~`, `/\`, and `\/` in
    expression context only — never folding `\/` in action context so both
    disjuncts are still enumerated and errors are preserved) in `IF`, `~`, `/\`,
    `\/`, and action prefixes.
  - `Quick` (`QKind`) handles integer order comparisons (`<`, `<=`, `>`, `>=`)
    against integer constants, falling back to full evaluation for non-integers
    or `BigInt` so TLC error parity is preserved.
- `src/eval.rs`: removes the matching 32-variable / 64-index cap in
  `Evaluator::enum_unchanged`.

## Dropped with 0.4.13

Upstream now does these itself: a constant invariant is decided before the
search, `SubSeq` of a string does not clamp its bounds, text after the closing
`====` is not read, the nodes of a graph are told apart by value,
`TLCGet("level")` in a temporal property is TLC's, a `POSTCONDITION` is evaluated
after a violation too, and strings are ordered as TLC orders them (`tlcstrings.rs`
replaces our `tlc_order.rs`; the two differ for strings spelled like a token of
the modules other than `TLC`, `TLCExt`, `Naturals`, `Integers`, `Sequences` and
`FiniteSets`, such as `Bags`, which can only matter to a `CHOOSE` over strings).

These served `anabasis tla`, which v2 removed, and are gone: TLC's exit status
for an unreadable configuration and for an invalid `POSTCONDITION`, the fields of
TLC 1.8.0's `TLCGet("config")`, and going on without an `ALIAS` that the spec does
not define (it is a configuration error again, as in TLC 1.7.4).

## Library modules

`lib/` holds the TLA+ modules that are loaded when a spec extends them and has
no file of that name next to it, byte for byte from the releases their answers
were compared with TLC on:

- From the library of the TLA+ Proof System,
  [tlapm](https://github.com/tlaplus/tlapm) at commit
  `0678a13845af0c866b123b5ae706bccb641a84ac`, BSD 2-Clause license, copyright
  (c) 2008 INRIA and Microsoft Corporation, (c) 2023 Linux Foundation
  (`lib/LICENSE-tlapm`): `TLAPS`, `NaturalsInduction`,
  `WellFoundedInduction`, `FiniteSetTheorems`, `SequenceTheorems`.
- From the [TLA+ CommunityModules](https://github.com/tlaplus/CommunityModules)
  release `202612012002` (`CommunityModules-deps.jar`, sha256
  `8271a0f6aeba89b4491c597a19ddf9c08e38405455d767af622d887892f4d71d`), MIT
  license, copyright (c) 2019 TLA+ (`lib/LICENSE-CommunityModules`):
  `Functions`, `Folds`, `FiniteSetsExt`, `SequencesExt`, `UndirectedGraphs`,
  `Bitwise`, `BagsExt`, `Relation`, `FunctionTheorems`, `Graphs`,
  `Combinatorics`, `DyadicRationals`, `VectorClocks`, `SVG`, `IOUtils`.

To move to another release, replace the files and update the versions here.

## Updating

Merge in a clone of upstream, three ways: the old tag as the base, this `src/` on
one side and the new tag on the other. Keep the changes above, drop what upstream
has solved, and update the tag and commit here and in `Cargo.toml` and `NOTICE`.
Look for new statics (`grep -nE "static [A-Z_]+:" src/*.rs`): each one is shared
by the checks of a process. Upstream's `test/workers.mjs` compares the whole
output of one and of several workers and runs against a binary built from this
source.
