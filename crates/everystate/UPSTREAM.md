# everystate, vendored

This crate is the Rust source of [everystate](https://github.com/mattzcarey/everystate),
a TLA+ model checker, MIT license, copyright (c) 2026 Matt Carey (see `LICENSE`).

- Upstream tag: `v0.4.6`
- Upstream commit: `d29a5f40b0c0f05a664d0fda877342ef8fb05564`

anabasis calls it as a library (`crates/anabasis/src/check/run.rs`) instead of
running the `everystate` binary.

## Left out

- `test/` (upstream's test corpus, in TypeScript; part of it, such as
  `test/community/official`, carries other licenses), `bench/`, `scripts/`,
  `wasm/`, `examples/`, `skills/`, `docs/`, `bin/` and the npm package files.
- `lib/`: upstream's copies of the TLA+ CommunityModules and of the TLAPS
  library, which it embeds in `src/bundled.rs`. anabasis's models extend only
  standard modules, which everystate implements natively; the modules
  `anabasis tla` runs are embedded from the releases below instead.
- `src/main.rs`, the command-line binary, and its `mimalloc` allocator.
- The `cdylib` crate type (for WebAssembly) and the optional `sqlite` feature.

## Changed

Each change is marked with an `anabasis:` comment.

- `src/lib.rs`: every module is `#[rustfmt::skip]`, so that `cargo fmt --all`
  in this workspace leaves the code as upstream formats it.
- `src/bundled.rs`: the embedded modules are the ones in `lib/` (see "Library
  modules" below), not upstream's.
- `src/intern.rs`, `src/par.rs`: the string table is per check instead of per
  process. String ids decide the order of values; with one table for the whole
  process, the order a run sees, and so which of several counterexamples of
  one length it finds, would depend on the runs before it in the process
  (`a_run_orders_strings_as_if_it_ran_alone` in anabasis's `check/run.rs`).
- `src/host.rs`, `src/eval.rs`, `src/value.rs`, `src/checker.rs`,
  `src/model.rs`: `Host::cancelled` stands in for killing the binary at the
  deadline, gated by `Host::has_cancel` (false for `NativeHost`/`anabasis tla`,
  so hot evaluation loops pay no cancellation-tick overhead when there is no
  deadline). When enabled, `eval::check_stack` asks every 4096 calls and fails
  with `host::CANCELLED`; besides the evaluator's own calls, it is called for
  bindings of a product of bounds (`for_bindings`) and comparisons of large
  sets (`sort_dedup` when `len > 256`), the two steps that build the symmetry
  set of several interchangeable sets (the product of their factorials, 331,776
  functions for four sets of four). Building the model asks at every element
  while it closes the symmetry group; the one-worker search asks every 1024
  expanded states and stops with the status `cancelled`.

- `src/parser.rs`: prefix `SUBSET`, `UNION` and `DOMAIN` take SANY's
  precedence range, 10-13 (`tla2sany/configuration/ConfigConstants`), instead
  of the book's 8-8 and 9-9. Upstream rejected `UNION S \ T` with
  "Precedence conflict between ops UNION ... and \"; SANY and TLC read it as
  `(UNION S) \ T`, and likewise `SUBSET S \cup T` and `DOMAIN f .. n`. It now
  also rejects what SANY rejects and upstream accepted (as `SUBSET (S \X T)`):
  `SUBSET S \X T`, `DOMAIN f * 2`, `UNION S + 1` (#140,
  `prefix_set_operators_bind_tighter_than_a_set_operator_after_them` in
  anabasis's `check/run.rs`).

- `src/cli.rs`: a configuration file that is missing or does not parse
  exits 255, as in TLC 1.7.4, where it is a `ConfigFileException`; upstream
  exited 151, which TLC 1.7.4 gives only for a configuration that parses and
  names something the spec does not define. A configuration file that
  exists and cannot be read (no permission) stops the run the same way;
  upstream read it as empty and reported no error (#145,
  `a_configuration_that_does_not_parse_exits_255` in anabasis's
  `tests/tla.rs`).

- `src/conform.rs`: `ConformOptions::hidden_actions` limits which actions an
  unobserved step may be; upstream lets any action happen unobserved, so a
  transition the system must not make conforms once `hidden` is large enough to
  insert the missing step. An observation may carry a `"burst"`, the actions of
  requests sent at the same time: any subset of them, each at most once and in
  any order, leads to that observation, and to no other. An entry's `"happened"`,
  taken from the answer to its request, says that the subset has it (`true`) or
  does not (`false`), and a `null` entry is a request that is no action. A burst with no effect needs no `stutter`. The hint of a mismatch
  names the actions that would have to go unobserved instead of proposing a
  larger `-hidden`. `Model::next_name` (`src/model.rs`) is the name that every
  step of `Next` without an operator of its own gets, which `hidden_actions`
  refuses because it stands for any of them.

- `src/stdlib.rs`: `SubSeq` of a string with bounds outside it fails as
  for a sequence, as in TLC 1.7.4; upstream clamped them and went on (#145,
  `a_substring_out_of_bounds_is_an_error_as_in_tlc` in anabasis's
  `tests/tla.rs`). `native_overrides()` exposes the `(module, operator)`
  pairs of `stdlib::overrides()` and `community::overrides()` so `anabasis
  tla` can check its per-operator allow-list against them (#153).

- `src/model.rs`, `src/cli.rs`: an `ALIAS` naming an operator the spec does
  not define no longer stops setup with exit 151; the run goes on and every
  trace state prints its variables plus `_ALIASEvalError = "..."` through
  the same path as an alias whose evaluation fails, as in TLC 1.8.0 (#153).

- `src/arena.rs` (new, anabasis's), `src/modules.rs`, `src/eval.rs`,
  `src/parser.rs`, `src/compile.rs`: a run frees what it allocates when it
  ends. Upstream's binary exits after one check, so it leaks on purpose, to
  get `&'static` references: the parsed modules, every definition,
  declaration and builtin (`modules::leak`), the bodies of `LET`
  (`parser.rs`) and the `Evaluator`. anabasis checks many models in one
  process, and `watch` again on every save, where that was about 0.5 MB more
  resident memory per checker run (#141). Now `arena::run` opens a run on its
  thread: what those places leak while it is open is recorded, and dropped
  and freed, newest first, when it returns or unwinds, after the thread's
  evaluator (`eval::EV`) is cleared. A thread gets one run, as a process had
  one check: the thread's other state (interners, hash-consing table, caches
  keyed by a node's address) outlives it. With no run open (`anabasis tla`,
  one check per process) the leak is upstream's, unchanged. In `compile.rs`,
  a `Comp` clears, when it is dropped, the compiled `LET` values it cached
  in their scopes (`ScK::Let`'s `ce`): a compiled value that falls back to
  the tree-walker holds its scope, which holds the cache, a cycle no drop
  frees; the cache is read only while compiling.
  `tests/run_memory.rs` (new, anabasis's) counts the process's heap: runs of
  a spec with `LET` groups leave no block behind, and it fails with any one
  of the four places leaking again. anabasis's `tests/watch_leak.rs` bounds
  the resident memory of 200 checks of a corpus project in one process.
  Known limit: the worker threads of a parallel search (`par.rs`) open no run
  and still `mem::forget` their checker and model; no caller that checks
  many times in one process uses workers (`check` and `conform` pass
  `par: None`).

- `src/ast.rs`, `src/parser.rs`, `src/modules.rs`: SANY's textual-order
  duplicate/shadowed symbol check (#160). `Unit::Recursive` and `LET`
  definitions (`DefNode::let_rec`, `InstNode::let_rec`) keep `RECURSIVE`
  forward-declared names and arities in textual order (rejecting missing
  definitions, trailing `RECURSIVE` before `IN`, and arity mismatches),
  `E::AssumeProve` keeps `ASSUME ... PROVE ...` items for scope checking,
  `parser::parse_def` and `parser::parse_op_decl` reject redefining or
  declaring fixed TLA+ operators (`=`, `\in`, `/\`, `\X`, `~`, `[]`, `<>`,
  `'`, ...), and `Loader::process` rejects duplicate or shadowed
  declarations, definitions, operator/instance parameters (including
  colliding with the operator's own name), bound variables, `LAMBDA`/`\EE`
  bindings, `LET` definitions, unnamed `INSTANCE` collisions (with
  declarations, `RECURSIVE`, named `INSTANCE` prefixes, named
  `THEOREM`/`ASSUME` from another origin, or different-arity operators),
  and `EXTENDS`-inherited named `INSTANCE`/theorem names against everything
  already visible in scope (with exit 150, matching TLC 1.7.4 and 1.8.0).
  Re-declaring a `VARIABLE` or `CONSTANT` from an `EXTENDS` module reuses
  the inherited declaration, as in SANY.

- `src/lexer.rs`: lexing stops at the closing `====` of the first top-level
  module (#160). Upstream lexed trailing prose after `====`, causing
  unbalanced quotes there to fail with `"Unterminated string"` (exit 150)
  where TLC ignores text after `====` and checks the spec.

- `src/model.rs`, `src/stdlib.rs`: constant-level invariants listed in
  `INVARIANT` are evaluated during setup (`build_model`, on the main
  thread) when pure and not overridden by another operator (#160). A
  constant invariant that evaluates to `FALSE` (or a non-boolean
  configuration constant / non-literal constant expression, unwrapping
  `INSTANCE ... WITH` wrappers when checking for bare literals) now fails
  setup with `"The invariant of <name> is equal to <val>"` (exit 151),
  matching TLC 1.7.4 and 1.8.0 instead of reporting a state violation
  (exit 12) or passing on an empty initial predicate. `TLCSet` now
  increments `ev.st_touch` like `TLCGet`, so definitions touching impure
  state or failing evaluation are left to model checking, as in TLC.

- `src/tlc_order.rs` (new, anabasis's), `src/lib.rs`, `src/intern.rs`,
  `src/lexer.rs`, `src/modules.rs`, `src/model.rs`: SANY/TLC string
  interning parity (#156). `Loader::load_root` runs SANY's two-phase order:
  pre-module built-ins and parser internals (`tlc_order::intern_pre_sany`),
  SANY's `EXTENDS`-first DFS parse pass over all reachable `EXTENDS` and
  `INSTANCE` modules (including `LET INSTANCE` and native standard modules
  `Naturals`, `Integers`, `Sequences`, `FiniteSets`, `TLC`, `Bags`, plus
  `_TLCTrace` / `TLCExt` when `intern::tlc_180_order()` is enabled on the
  check's `StringTable`), semantic processing, pre-semantic symbols,
  post-order topological unquoted string-literal interning (`EXTENDS` before
  `INSTANCE`, textual order across `Unit::Instance` and `LET INSTANCE`,
  with `TLCExt`/`_TLCTrace` strings in their topological slots in TLC 1.8.0
  mode), and TLC's post-SANY startup strings. `lexer::lex` now interns
  numeric literals, `WF_`/`SF_`, `_`, operators, proof steps (and their
  dot-stripped names), `====`, raw `---- MODULE` headers (preserving exact
  whitespace without interning `MODULE` separately), and raw quoted string
  tokens. Parsed ASTs are cached in `Loader::parsed` so each module file is
  still read and parsed once.

- `src/eval.rs`, `src/stdlib.rs`, `src/checker.rs`, `src/model.rs`,
  `src/liveness.rs`, `src/cli.rs`: parity with TLC 1.8.0 (and TLC 1.7.4 on
  plain specs) for `POSTCONDITION` / `POSTCONDITIONS`, `TLCGet("level")`,
  `TLCGet("config")`, and TLC registers (#158):
  - `POSTCONDITION` validation is deferred to postcondition time via
    `PostCondKind::{Valid, Invalid}` and `CheckResult::post_err` (validating
    all configured postconditions before evaluating any, skipping constant
    folding when `def_has_tlc_dynamic_op` finds dynamic TLC ops including
    inside `LetDef::Inst`, treating a `VARIABLE` named as a postcondition as
    undefined, restoring `ev.registers` around setup probes so `TLCSet` cannot
    leak into `ASSUME`, matching TLC 1.8.0's exit codes 255 on passing runs,
    1 after non-finite liveness violations, 151 after initial-state invariant
    or property violations, 10 (`2404`/`2405`) on false/non-boolean/failing
    postconditions, and ignoring invalid postconditions after non-initial
    safety/deadlock/finite-liveness violations).
  - `TLCGet("config")` no longer overwrites `WORKERS` to `1` or forces
    parallel workers to bail out, and returns TLC 1.8.0's 6 BFS record keys
    (`install`, `mode`, `deadlock`, `seed`, `fingerprint`, `worker`).
  - `TLCGet("level")` exposes `Stats::next_level` for primed
    `TLCGet("level")'` in `ALIAS` (`i + 2`, `loop_to + 1` on lassos, `i + 1`
    on final/stuttering states) and inside `Evaluator::enabled_by` (`1`),
    exposes `c.level_of(s)` during liveness (`eval_le` and `OnflyGroup::step`),
    stops `Liveness::const_eval` from constant-folding impure atoms, and uses
    a single looping empty particle in `Liveness::build_tableau` for trivial
    `LE::Bool(true)` tableaux (matching TLC's non-tableau lasso length).
  - Constant-level `INVARIANT` setup probing skips `def_has_tlc_dynamic_op`
    only when `intern::tlc_180_order()` is enabled (matching TLC 1.7.4's
    exit 151 vs TLC 1.8.0's exit 12 on lazy `IF FALSE THEN TLCGet(...) ELSE FALSE`),
    and `TLCGetOrDefault`/`TLCGetAndSet` bump `ev.st_touch`.

- `src/stdlib.rs`, `src/community.rs`: CommunityModules parity fixes (#157):
  - Force finite `Value::LazyFcn` arguments (recursive sequence, graph, and
    dyadic-rational functions) across lifted sequence, graph, and rational
    overrides (`FoldSeq`, `FoldLeft`, `FoldRight`, `FoldLeftDomain`,
    `FoldRightDomain`, `Reverse`, `Cons`, `Front`, `Last`, `IsPrefix`,
    `IsSuffix`, `Contains`, `RemoveFirst`, `RemoveFirstMatch`, `SelectIn*`,
    `SelectLastIn*`, `Suffixes`, `AllSubSeqs`, `to_graph`, `tuple_edge`,
    `DyadicRationals!Reduce`).
  - `Graphs` and `UndirectedGraphs` (`SimplePath`, `AreConnectedIn`,
    `IsStronglyConnected`, `ConnectedComponents`): replace non-canonical
    `fmt(v)` node keys with `bsearch` positions in `g.nodes.elems()` so
    distinct representations of equal values (such as `1..2` vs `{1, 2}`)
    match TLC, and short-circuit the first `bsearch` before checking the
    second endpoint.
  - `SequencesExt!Reverse` and `IsSuffix`: treat `""` as `<<>>` (matching
    TLC's `1..Len("") = {}`), and compare elements backward in `IsSuffix`
    (matching TLC's `IsPrefix(Reverse(s), Reverse(t))`).
  - `Combinatorics!choose`: fail inside the loop as soon as intermediate `r`
    exceeds `i32::MAX` so huge `(n, k)` fails immediately instead of looping.
  - `DyadicRationals!Reduce`: reject `gcd == 2^31` (`i32::MIN`) to match
    Apache Commons Math `ArithmeticUtils.gcd(int, int)`.
  - `IOUtils!atoi`: accept Java `Integer.parseInt`'s 37 BMP Unicode `Nd`
    decimal digit blocks (`Character.digit(char, 10)`).

- `src/ast.rs`, `src/parser.rs`, `src/modules.rs`: theorem proof-body SANY
  scope checking and first-`EXTENDS`-wins declaration resolution (#172):
  - `Unit::Theorem` retains `proof: Option<Proof>` (`Proof` and `ProofStep`
    in `ast.rs`) and `Unit::Use(Vec<Node>)` retains top-level `USE`/`HIDE`
    expressions instead of discarding proof bodies during parsing.
  - `parser.rs` parses proof bodies with step-level awareness
    (`parse_proof_opt(Some(0))`, `StepKind::{Num, Plus, Star}`,
    `parse_steps`, `parse_use_body`, `parse_take_bounds`, `parse_step_defs`
    with `LOCAL`) so top-level `<+>`/`<*>` steps and nested step hierarchies
    are preserved accurately.
  - `modules.rs` collects `INSTANCE` module references inside proofs during
    SANY Phase 1 (`collect_proof_insts`), enforces SANY proof-body scoping
    via `Loader::check_proof_scope` (`DEFINE` defs and named `INSTANCE` with
    `WITH` target checks, `TAKE`, `PICK`, `ASSUME ... PROVE`, `SUFFICES`,
    `HAVE`, `WITNESS`, `CASE`, `BY`, `USE`/`HIDE`, unnamed `INSTANCE` with
    module-level same-origin/same-arity/stdlib rules and `WITH` target
    checks, bare step definitions, `QED`, and top-level `Unit::Use`), and
    applies first-`EXTENDS`-wins to `consts`, `vars`, and `ext_decls` so an
    unreferenced shadowed `CONSTANT` in `EXTENDS A, B` no longer fails setup
    as unassigned.

## Library modules

`lib/` holds the TLA+ modules `anabasis tla` loads when a spec extends them
and has no file of that name next to it, byte for byte from the releases its
answers were compared with TLC on (`docs/tla-parity.md`):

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

To move to another release, replace the files, update the versions here and
in `.github/scripts/tla-parity-refs.sh`, and run the parity again.

## Updating

Copy upstream's `src/` (without `main.rs`) over this one at the new tag, keep
the changes above, and update the tag and commit here.
