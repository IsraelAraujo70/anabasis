# `anabasis tla` against TLC

`anabasis tla` (#145, #153, #156, #157, #158, #159, #160, #172) runs a hand-written spec on the checker built
into anabasis. This page is the evidence that it answers as TLC does: on
every model below it gives TLC's exit status, the same number of distinct
states, the same violated invariant and the same counterexample length, and
what it cannot promise that for it refuses by name before checking (status
255), never with a verdict.

## What it is compared with

- **TLC 1.7.4** (`tla2tools.jar`, sha256
  `936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88`), the
  latest release: the answer for every spec TLC 1.7.4 runs (including string
  ordering for plain specs and `anabasis check` models: SANY's pre-module
  built-ins, lexed tokens, and the standard modules the spec extends or
  instantiates, parsed in SANY's `EXTENDS`-first DFS order before string
  literals are unquoted).
- **TLC 1.8.0 with the library** for what TLC 1.7.4 does not run: the
  library modules, `ALIAS`, `POSTCONDITION` / `POSTCONDITIONS`, and
  `TLCGet("config")` (including TLC 1.8.0's string ordering with its
  implicit `_TLCTrace` / `TLCExt` and transitive standard modules, and
  TLC 1.8.0's `TLCGet("level")` semantics). TLC 1.8.0 (`tla2tools.jar` of the `v1.8.0`
  pre-release of 2026-12-03, sha256
  `0438de4208f2db96a3551faf65c3c7f7c53373938fc46b2fb17e194dd388d37d`) with,
  on its classpath, the TLA+ CommunityModules release `202612012002`
  (`CommunityModules-deps.jar`, sha256
  `8271a0f6aeba89b4491c597a19ddf9c08e38405455d767af622d887892f4d71d`) and the
  library of the TLA+ Proof System (`library/` of
  [tlapm](https://github.com/tlaplus/tlapm) at commit
  `0678a13845af0c866b123b5ae706bccb641a84ac`, archive sha256
  `7aa65360f77cc7cd5c265d68fb07d3154d85dba0a32d79d71f5ec1935f586666`). TLC
  1.7.4 cannot load that CommunityModules release: with the jar next to its
  own it fails on every spec (`NoClassDefFoundError:
  tlc2/value/impl/KSubsetValue`).
- Specs: [tlaplus/Examples](https://github.com/tlaplus/Examples) at commit
  `984af672f76467c5d43b699b3f0e3290c300e7a0`, MIT license ("All these TLA+
  examples are licensed under the MIT License", `LICENSE.md`); every model
  its manifests list for exhaustive search with a recorded runtime of 30 s
  or less: 149 models. They are run in place, not copied into this
  repository.
- The corpus: every model `anabasis check` generates for the corpus twins,
  130 models, all the same as TLC 1.7.4. The suite checks this on every run
  (`every_corpus_model_runs_on_tla_as_on_tlc` in
  `crates/anabasis/tests/tla.rs`), and each refusal lifted or added by #153
  has its own test there, run against TLC 1.7.4 and TLC 1.8.0 with the
  library (`ANABASIS_TLC_JAR`, `ANABASIS_TLC_LIBRARY`).

Reproduce (on a machine with Java and a release build):

```sh
.github/scripts/tla-parity-refs.sh refs --examples   # the jars, the TLAPS library, the specs, by sha256
# against TLC 1.8.0 with the library
python3 .github/scripts/tla-parity.py --anabasis target/release/anabasis \
  --jar refs/library/tla2tools.jar --classpath refs/library/CommunityModules.jar \
  --classpath refs/library/tlaps --examples refs/Examples --max-runtime 30
# against TLC 1.7.4 alone
python3 .github/scripts/tla-parity.py --anabasis target/release/anabasis \
  --jar refs/tla2tools.jar --examples refs/Examples --max-runtime 30
# against TLC 1.7.4 with the library modules as TLA+ source only
mkdir refs/modules && (cd refs/modules && unzip -q ../library/CommunityModules.jar '*.tla')
python3 .github/scripts/tla-parity.py --anabasis target/release/anabasis \
  --jar refs/tla2tools.jar --classpath refs/modules --classpath refs/library/tlaps \
  --examples refs/Examples --max-runtime 30
```

## Results

| | Models |
|---|---:|
| Same exit status, distinct states, violated invariant and counterexample length as TLC | 133 |
| Refused by name (status 255) | 16 |
| Different from TLC | 0 |

Of the 133:

- 101 are specs TLC 1.7.4 runs: the same as TLC 1.7.4, and the same as TLC
  1.8.0.
- 32 use a library module, `ALIAS`, or `TLCGet("config")`, which TLC 1.7.4
  alone does not run (it exits 150 on 30, 151 on one, and 10 on
  `DieHard/MCDieHardest.cfg` where `TLCGet("config")` is undefined): the same
  as TLC 1.8.0 with the library. On 29 of them TLC 1.7.4 gives the same too
  once it has the library modules as TLA+ source, without the Java code TLC
  1.8.0 replaces their operators with (measured with the refusals off); the
  other 3 it cannot run (`ewd426/TokenRing.cfg` has an `ALIAS`,
  `YoYo/YoYoAllGraphs.cfg` needs that Java code: "TLC encountered a
  non-enumerable quantifier bound", exit 75, and `DieHard/MCDieHardest.cfg`
  reads `TLCGet("config")`).

Before #153 the count was 101 the same and 48 refused; before #158 it was 132
the same and 17 refused.

The text can differ where the numbers do not: TLC 1.7.4 names a violated
action property by its place in the source ("Action property line 28, col
17 to line 28, col 29 of module abstract is violated"), the checker by its
name ("Action property Mapping!Spec is violated"). The parity script
compares the name of a violated invariant, which both print alike.

The same holds with `-workers 4` on both sides, with one difference that
is TLC's: TLC with several workers stops at a violation after a number of
distinct states, and with a counterexample, that change from run to run
(on `DieHard/DieHard.cfg`, five runs with `-workers 4` gave a counterexample
of 9, 9, 9, 7 and 9 states; the shortest is 7). `anabasis tla -workers N`
gives what TLC gives with one worker (measured for #145 on the 101 models
TLC 1.7.4 runs).

## The library modules

The checker embeds these modules, byte for byte from the releases above
(`crates/everystate/lib`), and loads one when a spec extends or instantiates
it and has no file of that name next to it:

- from the TLAPS library: `TLAPS`, `NaturalsInduction`,
  `WellFoundedInduction`, `FiniteSetTheorems`, `SequenceTheorems`;
- from CommunityModules (15 modules): `Functions`, `Folds`, `FiniteSetsExt`,
  `SequencesExt`, `UndirectedGraphs`, `Bitwise`, `BagsExt`, `Relation`,
  `FunctionTheorems`, `Graphs`, `Combinatorics`, `DyadicRationals`,
  `VectorClocks`, `SVG`, `IOUtils`.

Most of their operators are plain TLA+, which the checker evaluates as it
evaluates a spec's own definitions. Across these 15 embedded modules, the
checker has 67 native overrides (plus 2 operators in `Combinatorics` and `SVG`
that TLC overrides with Java code the checker does not implement): 48 native
overrides are compared with TLC — on the models below, value by value in the
suite (`community_operators_agree_value_by_value_with_tlc`,
`lifted_community_operators_agree_value_by_value_with_tlc`,
`newly_embedded_community_modules_agree_value_by_value_with_tlc`), on failing
inputs (`lifted_community_operators_and_modules_agree_on_failing_inputs_with_tlc`),
and on state-space models
(`lifted_community_operators_and_modules_drive_state_space_as_on_tlc`) against
TLC 1.8.0 with the library on every run. The other 10 divergent native
overrides, 2 Java-only overrides (`JAVA_ONLY_LIBRARY_OPS`), and 9
external-effect `IOUtils` operators (`EXTERNAL_EFFECT_LIBRARY_OPS`) are refused
by name.

| Module | Compared, runs | Refused by name (divergent / Java-only / external effect) |
|---|---|---|
| `Functions` | `Range`, `AntiFunction`, `FoldFunction`, `FoldFunctionOnSet` | `IsInjective` |
| `FiniteSetsExt` | `FoldSet`, `Quantify`, `SumSet`, `ProductSet`, `Max`, `Min` | `kSubset` |
| `SequencesExt` | `SetToSeq`, `SetToSeqs`, `Contains`, `FoldSeq`, `FoldLeft`, `FoldRight`, `FoldLeftDomain`, `FoldRightDomain`, `ToSet`, `Reverse`, `Cons`, `Front`, `Last`, `IsPrefix`, `IsSuffix`, `RemoveFirst`, `RemoveFirstMatch`, `SelectInSeq`, `SelectInSubSeq`, `SelectLastInSeq`, `SelectLastInSubSeq`, `Suffixes`, `AllSubSeqs` | `LongestCommonPrefix`, `ReplaceFirstSubSeq`, `ReplaceAllSubSeqs` |
| `UndirectedGraphs` | `SimplePath`, `AreConnectedIn`, `ConnectedComponents` | |
| `Bitwise` | `And`, `Or`, `Xor` (so `&`, `\|`, `^^`), `Not`, `shiftR` | |
| `Folds` | | `MapThenFoldSet` |
| `BagsExt` | | `FoldBag` (so `SumBag`, `ProductBag`) |
| `Graphs` | `SimplePath`, `AreConnectedIn`, `IsStronglyConnected` | |
| `Combinatorics` | `choose` | `factorial` (TLC Java override) |
| `DyadicRationals` | `Reduce` (`LOCAL`) | |
| `VectorClocks` | (plain `IsCausalOrder` runs) | `CausalOrder` |
| `SVG` | `NodeOfRingNetwork` (plus plain builders `SVGElem`, `Line`, `Circle`, `Rect`, `Text`, `Image`, `Group`, `Svg`, `SVGDoc`) | `SVGElemToString`, `PointOnLine`, `NodesOfDirectedMultiGraph` (TLC Java override); `SVGSerialize` via `SVGElemToString` and `IOUtils!Serialize` |
| `IOUtils` | `atoi` (plus plain `zeroPadN`) | `IOEnv`, `IOExec`, `IOEnvExec`, `IOExecTemplate`, `IOEnvExecTemplate`, `IOSerialize`, `IODeserialize`, `Serialize`, `Deserialize` (external effects) |

A plain operator that calls one of these counts as reaching it:
`IsStronglyConnected` runs (and `UndirectedGraphs!IsStronglyConnected` calls
`ConnectedComponents`), `Injection` is refused (it calls `IsInjective`),
`SumBag` is refused (it calls `FoldBag`), and `SVGSerialize` is refused (it
calls `SVGElemToString` and `IOUtils!Serialize`). So does naming one through
an instance (`F!IsInjective`) or in the configuration (`Op <- FoldBag`). A
proof, and a theorem nothing else names, are not a use: TLC does not evaluate
them. The tables are `LIBRARY`, `JAVA_ONLY_LIBRARY_OPS`, and
`EXTERNAL_EFFECT_LIBRARY_OPS` in `crates/anabasis/src/tla.rs`.

A file next to the spec named like an embedded module is what TLC and the
checker both load. It is the spec's own module when the module has no
native code (`Relation`, `TLAPS`, the theorem modules), and refused when it
has, even a copy of the embedded one: the checker and TLC with the jar
replace the operators of a module by its name, whatever file it came from,
and TLC without the jar runs the file as written.

## What runs after #158 (reference TLC version per item)

- **`POSTCONDITION` / `POSTCONDITIONS`** (reference: **TLC 1.8.0**; absent in
  TLC 1.7.4): runs with deferred validation (all configured postconditions
  validated before evaluating any), constant-folding detection skipping
  dynamic TLC operators (including through `LET INSTANCE`), variable-named
  postconditions treated as undefined, and exact exit statuses: 0 (holds),
  10 (`2404` false / `2405` non-boolean or evaluation error), 255 (invalid
  postcondition on a passing run), 1 (invalid postcondition after a
  non-finite liveness violation), 151 (invalid postcondition after an
  initial-state invariant or property violation), and unchanged 12 / 11
  after non-initial safety, deadlock, or finite-liveness violations.
- **`TLCGet("config")`** (reference: **TLC 1.8.0**; absent in TLC 1.7.4):
  runs on the deterministic BFS fields `.mode`, `.deadlock`, and `.worker`
  (preserving `-workers N` and matching `-deadlock` over `CHECK_DEADLOCK TRUE`).
  `.worker` under `-workers auto`, non-deterministic/machine-specific fields
  (`.seed`, `.fingerprint`, `.install`, bare record), and `SYMMETRY` uses
  stay refused by name.
- **`TLCGet("level")`** (reference: **TLC 1.7.4 & TLC 1.8.0** on plain specs;
  **TLC 1.8.0** on specs using library modules, `ALIAS`, `POSTCONDITION`, or
  `TLCGet("config")`): runs everywhere on TLC 1.8.0 specs (except `SYMMETRY`,
  `CONSTANT` substitutions, and multi-worker search) — including primed
  `TLCGet("level")'` in `Next`, `ALIAS`, `ENABLED` (level `1`), and liveness
  action atoms (`s0.level + 1`), with trivial `LE::Bool(true)` tableaux
  matching TLC's lasso length. On plain specs it runs only where TLC 1.7.4
  and TLC 1.8.0 agree (`ASSUME`, `Init`, unprimed `Next`/`SPEC`/
  `ACTION_CONSTRAINT` without `PROPERTY`, one worker).
- **TLC registers (`TLCSet` / `TLCGet(i)`) and `TLCGet("distinct")`**
  (reference: **TLC 1.7.4 & TLC 1.8.0**): call-graph reachability ignores
  unreachable definitions (lifting `DieHard/MCDieHardest.cfg`), runs
  read-only `ASSUME` registers in all roles except `SYMMETRY`/`CONSTANT`
  substitutions (including with `-workers N`), runs mutable registers in
  `ASSUME`/`INVARIANT`/`CONSTRAINT`/`ACTION_CONSTRAINT`/`POSTCONDITION` with
  one worker, and runs `TLCGet("distinct")` in `INVARIANT` (one worker) and
  `POSTCONDITION` (any worker count).

## What stays refused, and what was measured

| Refused | Measured against TLC |
|---|---|
| `TLCGet("level")` in version-divergent plain-spec positions, `SYMMETRY`, `CONSTANT` substitutions, or search roles under `-workers N` (`N > 1` / `auto`) | On plain specs, TLC 1.7.4 and TLC 1.8.0 disagree on `INVARIANT` (`d - 1` vs `d`), `CONSTRAINT` (`d - 1` vs `d`), `VIEW`, `PROPERTY` (1.7.4 throws `TLCGet(level) was undefined.`, exit 255 on `[]<>`), and primed `TLCGet("level")'` (including through operator parameters, `LAMBDA`, and `INSTANCE`); under `-workers N`, TLC workers explore levels concurrently without level barriers. |
| `TLCGet("config")` outside `.mode`/`.deadlock`/`.worker`, `.worker` under `-workers auto`, or in `SYMMETRY` | `.seed` and `.fingerprint` change between runs, `.install` is the jar path, Java and Rust can report different core counts under container CPU quotas for `-workers auto` (measured 8 vs 7 on Cloud Run), and `SYMMETRY` fails during setup before `config` is active. |
| mutable TLC registers in `Init`/`Next`/`VIEW`/`PROPERTY`/`ALIAS` or under `-workers N` (`N > 1` / `auto`), registers in `SYMMETRY`/`CONSTANT` substitutions, and `TLCGet("distinct")` outside `INVARIANT`/`POSTCONDITION` (or in `INVARIANT` under `-workers N`) | TLC evaluates `Init`, `Next`, and `VIEW` again to rebuild a counterexample and fails ("Failed to recover the initial state from its fingerprint", exit 1) when a register was mutated during search; under `-workers N`, TLC keeps registers per worker (5 vs 16 distinct states on a register counter in `ACTION_CONSTRAINT`) and updates `distinct` concurrently across workers. |
| `VIEW` with a `PROPERTY` (or `PROPERTIES`) | TLC rebuilds the counterexample of a temporal property from the view (`tlaplus/tlaplus#1045`): on a 3-state spec (`ViewProp`) under `VIEW x`, `[]<>(y = 2)` is violated with a 3-state lasso (`Back to state 1`) on TLC 1.7.4 and 1.8.0 vs 4 states (`Back to state 2`) on the checker; on `FiniteMonotonic/MCDistributedReplicatedLog.cfg`, eight consecutive single-worker (`-workers 1`) runs on TLC 1.8.0+lib produced non-deterministic counterexample lengths of 6, 4, 6, 6, 4, 5, 4, and 4 states (all exit 13), making exact counterexample-length parity under `VIEW` ill-defined. Kept refused by name as a documented limit (#159, decision on [#33](https://github.com/IsraelAraujo70/anabasis/issues/33)). |
| cross-class `EXTENDS` symbol conflicts (e.g. `EXTENDS A, B` where `A` declares `THEOREM T == TRUE` and `B` defines `T == 1`, or a `VARIABLE`/`CONSTANT` collides with a definition, `INSTANCE`, or `THEOREM`/`ASSUME` from another extended module) | TLC 1.7.4 prints a SANY error in global context and continues (exit 0 or 75), whereas TLC 1.8.0 rejects it with exit 150. Refused by name (status 255) so `anabasis tla` never disagrees with either TLC version (#172, decision on [#33](https://github.com/IsraelAraujo70/anabasis/issues/33)). |
| shadowed `EXTENDS` declarations referenced inside the shadowed module (e.g. `EXTENDS A, B` where `A` declares `VARIABLE x`, `B` declares `CONSTANT x`, and `B` uses `x` in an expression) | When `B` does not reference `x`, first-`EXTENDS`-wins matches TLC 1.7.4 and 1.8.0 (exit 0; reversed `CONSTANT`/`VARIABLE` exits 151 unassigned / 0 assigned). When `B` references `x`, TLC binds `B`'s `x` to `A`'s declaration inside `B` while preserving `CONSTANT` semantics for `INSTANCE B WITH x <- ...` and temporal level checks, and TLC 1.7.4 itself can exit 12 with 0 distinct states on `I!UseB`. Refused by name (status 255) (#172, decision on [#33](https://github.com/IsraelAraujo70/anabasis/issues/33)). |
| a theorem named in the configuration | `THEOREM Small == x < 3` with `INVARIANT Small`: TLC exits 151 (not a definition), the checker took it as one and gave a verdict. New refusal. |
| a file next to the spec named like an embedded module with native code (`Functions.tla`, `Folds.tla`, ...) | With copies of the embedded `Functions.tla` and `Folds.tla` next to the spec, `FoldFunctionOnSet(LAMBDA a, b : <<a>> \o b, <<>>, <<1, 2>>, {1, 2})` is `<<1, 2>>` on TLC 1.7.4, which runs the text, and `<<2, 1>>` on TLC 1.8.0 with the jar and on the checker, which run their own code: an invariant on it is violated (12) on one and holds on the other. Found by the cross-review. `ewd998/EWD998PCal.cfg`, which has a `Folds.tla` next to it, gave TLC 1.8.0's answer before this refusal (321,370 distinct states). |
| a module written inside another, and a spec named like a module with code of its own | The checker looks for a module in the spec's directory, then among the ones it embeds, then inside the files it read: a `Functions` written inside the spec lost to the embedded one (12 on the checker, 0 on TLC 1.7.4 and 1.8.0), and so did a `Relation`; a commented-out copy of an inner module was loaded in place of the real one; a spec extending a module written inside itself ran where TLC exits 150. And the checker replaces `Range` of a spec named `Functions.tla` (12, TLC 1.7.4: 0). Found by the cross-review; none of the models here has a module inside another. New refusals. |
| a file named like a standard module next to the spec | TLC loads `Sequences.tla` from the spec's directory in place of its own, also for its own trace module; the checker uses the one it implements. New refusal. |
| `ALIAS` that is not a record written in the spec | Compared: an alias written `[field \|-> ...]`, on a violation, a deadlock and a liveness lasso (primed variables included), one whose evaluation fails, and one the spec does not define (TLC 1.8.0 prints `_ALIASEvalError` and goes on, so does the checker): same numbers and same state text. Fields TLC treats specially (`_format`) were not compared, so an alias that could carry one is refused. |
| divergent native overrides in embedded CommunityModules (`BagsExt!FoldBag`, `Functions!IsInjective`, `FiniteSetsExt!kSubset`, `SequencesExt!{LongestCommonPrefix, ReplaceFirstSubSeq, ReplaceAllSubSeqs}`, `Folds!MapThenFoldSet`, `VectorClocks!CausalOrder`, `SVG!{SVGElemToString, PointOnLine}`) | Measured against TLC 1.8.0 + CommunityModules jar (#157): `FoldBag` iterates unnormalized `@@` domains (`(2 :> 1) @@ (1 :> 2)` folds `2` before `1` in TLC); `IsInjective` fails in TLC on incomparable range values (`<< <<1>>, [a \|-> 1] >>`); `kSubset` is lazy in TLC (`CHOOSE x \in kSubset(10, 1..25) : TRUE` succeeds in TLC, fails in the checker); `LongestCommonPrefix({"abcdef", "abc"})` throws `StringIndexOutOfBoundsException` in TLC; `ReplaceFirstSubSeq(42, "z", "ab")` returns `"ab"` in TLC's TLA+ fallback; `ReplaceAllSubSeqs` falls back to exponential `BoundedSeq` in TLC on sequences (exit 10 on length 4); `MapThenFoldSet` has no Java override in TLC so TLA+ call-by-name priming/short-circuiting differs from the checker's eager override; `CausalOrder` depends on Java `HashMap` bucket order for concurrent nodes; `SVGElemToString` iterates unnormalized `@@` child order; `PointOnLine` rejects `@@` / `[k \in {"x", "y"} \|-> 0]` via Java reflection `RecordValue` type checks. |
| Java-only overrides in embedded CommunityModules (`Combinatorics!factorial`, `SVG!NodesOfDirectedMultiGraph`) | TLC overrides them with Java (`Combinatorics.fact`, `SVG.nodesOfDirectedMultiGraph`) that the checker does not implement (`factorial = factorial` is `TRUE` on TLC, exit 10 on the plain TLA+ definition). |
| external-effect operators in `IOUtils` (`IOEnv`, `IOExec`, `IOEnvExec`, `IOExecTemplate`, `IOEnvExecTemplate`, `IOSerialize`, `IODeserialize`, `Serialize`, `Deserialize`, and transitively `SVG!SVGSerialize`) | Read or write outside the run (host files, environment variables, or subprocesses); TLC parity cannot be promised for external side effects (#157, decision on [#33](https://github.com/IsraelAraujo70/anabasis/issues/33)). |
| unembedded CommunityModules with native overrides (`CSV`, `Json`, `Statistics`) | `CSV` is all file I/O (`CSVRead`, `CSVRecords`, `CSVWrite`, `CSVWriteRecord`); `Json` combines file I/O with divergent serializers (`ToJson`/`ToJsonArray` iterate unnormalized `@@` order and `ToJsonObject(<<1, 2>>)` yields `"{\"0\":1,\"1\":2}"` in TLC vs `"[1,2]"` in the checker); `Statistics!ChiSquare` diverges from Apache Commons Math 3.6.1's 15-term Lanczos `Gamma.regularizedGammaP` (`ChiSquare(<<10, 10>>, <<15, 5>>, "0.0253473186774675")` is `TRUE` in TLC vs `FALSE` in the checker). |
| `CBOR`, `GraphViz`, with or without a file of that name next to the spec | TLC with the CommunityModules jar replaces their operators with Java, by the module's name; the checker has no code for them. With a spec's own `CBOR.tla` defining `ToCBOR(v) == <<99>>`, the checker ran that definition (exit 0) and TLC its Java (exit 12). Found by the cross-review. |
| `AnySet`, `TransitiveClosure`, `_TLCTrace`, `_JsonTrace`, with or without a file of that name next to the spec | TLC has built-in Java overrides for these modules (`tlc2.module.*`) that the checker does not implement (#160). A root spec named `TransitiveClosure.tla` that does not mention `Warshall` still runs as on TLC (`TransitiveClosure/TransitiveClosure.cfg` below); an unused `TLCExt.tla` or `_TLCTrace.tla` next to a spec is refused because TLC 1.8.0 loads them unconditionally. |
| `RandomElement`, `Randomization` | TLC's counts change from run to run (`SpanningTree/SpanTreeRandom.cfg`: 32,419, 57,254, 141,460 distinct states on three runs). |

## Known differences

None. Every verdict-affecting difference tracked under #153 is now either
fixed with TLC 1.7.4 and TLC 1.8.0 parity or refused by name (status 255):

- **String ordering of standard-module words**
  ([#156](https://github.com/IsraelAraujo70/anabasis/issues/156)): fixed.
  Plain specs follow TLC 1.7.4's SANY interning order and specs that use
  embedded library modules, `ALIAS`, `POSTCONDITION`, or `TLCGet("config")`
  follow TLC 1.8.0's; on the rare plain spec whose result depends on a
  string that TLC 1.8.0 interns only through its implicit `_TLCTrace` /
  `TLCExt` / un-extended standard modules, TLC 1.7.4 and TLC 1.8.0
  themselves disagree and `anabasis tla` follows TLC 1.7.4.
- **Multi-worker TLC registers and `TLCGet`/`POSTCONDITION`**
  ([#158](https://github.com/IsraelAraujo70/anabasis/issues/158)): resolved.
  Version-invariant and TLC 1.8.0 forms run with parity; version-divergent
  and non-deterministic forms are refused by name.
- **Pre-check and parsing parity**
  ([#160](https://github.com/IsraelAraujo70/anabasis/issues/160)): fixed
  (duplicate/shadowed symbols in scope, trailing text/unbalanced quotes
  after `====`, constant invariants evaluated during setup, and local files
  named like TLC built-in Java modules).
- **Remaining SANY edge cases**
  ([#172](https://github.com/IsraelAraujo70/anabasis/issues/172)): resolved.
  Theorem proof bodies (`DEFINE`, `TAKE`, `PICK`, `ASSUME ... PROVE`,
  `SUFFICES`, `HAVE`, `WITNESS`, `CASE`, `BY`, `USE`/`HIDE`, `INSTANCE`
  with `WITH` target checks, and `QED`, with step-level nesting) are parsed
  and scope-checked as in SANY (exit 150 on shadowing, matching TLC 1.7.4
  and 1.8.0); unreferenced `EXTENDS A, B` `VARIABLE` vs `CONSTANT` shadowing
  follows first-`EXTENDS`-wins (matching both TLCs); and cross-class
  `EXTENDS` conflicts (where TLC 1.7.4 exits 0/75 and TLC 1.8.0 exits 150)
  as well as shadowed `EXTENDS` declarations referenced inside the shadowed
  module are refused by name (status 255).
- **`VIEW` with `PROPERTY` / `PROPERTIES`**
  ([#159](https://github.com/IsraelAraujo70/anabasis/issues/159)): closed as
  a documented refusal because TLC's own liveness counterexample length
  under `VIEW` is non-deterministic across single-worker runs (see table
  above).

What the 16 refusals name (a model can name several):

| Refused for | Models |
|---|---:|
| TLCGet | 3 |
| the ALIAS AnimAlias | 3 |
| the file Folds.tla next to the spec | 3 |
| the operator RandomElement | 3 |
| the operator SVGElemToString of the module SVG | 3 |
| the operator Serialize of the module IOUtils | 3 |
| the configuration keyword VIEW with a PROPERTY | 2 |
| the module Json | 2 |
| the operator IOEnv of the module IOUtils | 2 |
| TLCSet | 1 |
| a module after the end of the first | 1 |
| the module Common | 1 |
| the module RandomAccessFile | 1 |
| the module Randomization | 1 |
| the module TLCExt | 1 |
| the operator CausalOrder of the module VectorClocks | 1 |
| the operator LongestCommonPrefix of the module SequencesExt | 1 |

## Speed

On three of the models above, one worker each, `anabasis tla` finished
faster than TLC 1.7.4 and in a tenth or less of its memory: wall time,
median of 7 interleaved runs per side, range in brackets.

| Model | Distinct states | anabasis tla | TLC 1.7.4 | Peak memory (median) |
|---|---:|---:|---:|---:|
| `DieHard/DieHard.cfg` (violation) | 14 | 0.00 s [0.00-0.00] | 0.70 s [0.67-0.96] | 8 MB vs 92 MB |
| `Disruptor/MCDisruptor_MPMC.cfg` | 112,929 | 1.96 s [1.77-2.60] | 3.66 s [3.15-4.80] | 19 MB vs 686 MB |
| `lamport_mutex/MCLamportMutex.cfg` | 724,274 | 9.25 s [8.74-10.46] | 12.88 s [11.44-14.08] | 112 MB vs 1,563 MB |

- What limits it: `anabasis tla` searches on one core (99-100% CPU on
  the two larger models); TLC with one worker used 126-192% CPU (its JIT and garbage
  collector threads) and starts a JVM, which is the whole of its time on
  the small spec.
- Machine: Boat `large` sandbox, 8 vCPU, 16 GB, shared: its load average
  was 2.6 (1 min) and 11.1 (15 min) at the start, so the sides ran
  alternately, run by run, to see the same noise. Release build of this
  branch at 2579783; TLC with `-XX:+UseParallelGC` and its default heap, on OpenJDK 11
  (CI's own jobs use Java 21, not measured).
- Errors: none; every one of the 42 runs gave the expected exit status and
  distinct states.
- Not measured: several workers, specs larger than these, and a whole CI
  job (download and install included).

## The models with a verdict

| Model | Verdict (exit) | Distinct states | Counterexample |
|---|---|---:|---:|
| `Bakery-Boulangerie/MCBakery.cfg` | holds (0) | 655,200 | - |
| `CarTalkPuzzle/CarTalkPuzzle.toolbox/Model_1/MC.cfg` | holds (0) | 0 | - |
| `CarTalkPuzzle/CarTalkPuzzle.toolbox/Model_2/MC.cfg` | holds (0) | 0 | - |
| `Chameneos/Chameneos.cfg` | holds (0) | 34,534 | - |
| `CheckpointCoordination/MCCheckpointCoordinationFailure.cfg` | safety (12) | 88,152 | 12 |
| `CigaretteSmokers/CigaretteSmokers.cfg` | holds (0) | 6 | - |
| `CoffeeCan/CoffeeCan1000Beans.cfg` | holds (0) | 501,500 | - |
| `CoffeeCan/CoffeeCan100Beans.cfg` | holds (0) | 5,150 | - |
| `DieHard/DieHard.cfg` | safety (12) | 14 | 7 |
| `DieHard/MCDieHarder.cfg` | safety (12) | 14 | 7 |
| `DieHard/MCDieHardest.cfg` | safety (12) | 11,566 | 12 |
| `DiningPhilosophers/DiningPhilosophers.cfg` | holds (0) | 58 | - |
| `DiningPhilosophers/DiningPhilosophersPCal.cfg` | holds (0) | 67 | - |
| `Disruptor/MCDisruptor_MPMC.cfg` | holds (0) | 112,929 | - |
| `Disruptor/MCDisruptor_MPMC_liveliness.cfg` | holds (0) | 14,365 | - |
| `Disruptor/MCDisruptor_SPMC.cfg` | holds (0) | 8,496 | - |
| `FlashProtocol/MCFlashWithMutex.cfg` | holds (0) | 2,024 | - |
| `FlashProtocol/MCFlashWithMutexLive.cfg` | holds (0) | 8,096 | - |
| `GameOfLife/GameOfLife.cfg` | holds (0) | 65,536 | - |
| `GermanProtocol/MCGermanCMPWithMutex.cfg` | holds (0) | 1,107 | - |
| `GermanProtocol/MCGermanControl.cfg` | holds (0) | 735 | - |
| `GermanProtocol/MCGermanData.cfg` | holds (0) | 852 | - |
| `LearnProofs/MCFindHighest.cfg` | holds (0) | 742 | - |
| `LeastCircularSubstring/MCLeastCircularSubstringSmall.cfg` | holds (0) | 8,554 | - |
| `LoopInvariance/MCBinarySearch.cfg` | holds (0) | 27,953 | - |
| `LoopInvariance/MCQuicksort.cfg` | holds (0) | 4,548 | - |
| `Majority/MCMajority.cfg` | holds (0) | 2,733 | - |
| `MisraReachability/MCParReach.cfg` | holds (0) | 393 | - |
| `MissionariesAndCannibals/MissionariesAndCannibals.cfg` | safety (12) | 61 | 12 |
| `Moving_Cat_Puzzle/CatEvenBoxes.cfg` | holds (0) | 48 | - |
| `Moving_Cat_Puzzle/CatOddBoxes.cfg` | holds (0) | 30 | - |
| `MultiCarElevator/ElevatorLivenessMedium.cfg` | holds (0) | 4,122 | - |
| `MultiCarElevator/ElevatorSafetySmall.cfg` | holds (0) | 4,122 | - |
| `MultiPaxos-SMR/MultiPaxos_MC_small.cfg` | holds (0) | 343,796 | - |
| `N-Queens/Queens.toolbox/FourQueens/MC.cfg` | safety (12) | 40 | 5 |
| `N-Queens/QueensPluscal.toolbox/FourQueens/MC.cfg` | safety (12) | 40 | 5 |
| `NanoBlockchain/MCNanoMedium.cfg` | holds (0) | 530,587 | - |
| `NanoBlockchain/MCNanoSmall.cfg` | holds (0) | 3,003 | - |
| `Paxos/MCConsensus.cfg` | holds (0) | 4 | - |
| `Paxos/MCPaxos.cfg` | holds (0) | 25 | - |
| `Paxos/MCVoting.cfg` | holds (0) | 77 | - |
| `PaxosHowToWinATuringAward/MCConsensus.cfg` | holds (0) | 4 | - |
| `PaxosHowToWinATuringAward/MCPaxosTiny.cfg` | holds (0) | 3,921 | - |
| `PaxosHowToWinATuringAward/MCVoting.cfg` | holds (0) | 6,752 | - |
| `Prisoners/Prisoners.cfg` | holds (0) | 214 | - |
| `Prisoners_Single_Switch/Prisoner.cfg` | holds (0) | 16 | - |
| `Prisoners_Single_Switch/PrisonerLightUnknown.cfg` | holds (0) | 62 | - |
| `Prisoners_Single_Switch/PrisonerSolo.cfg` | holds (0) | 2 | - |
| `Prisoners_Single_Switch/PrisonerSoloLightUnknown.cfg` | holds (0) | 4 | - |
| `ReadersWriters/MC.cfg` | holds (0) | 21,527 | - |
| `SDP_Verification/SDP_Attack_New_Solution_Spec/MC.cfg` | holds (0) | 2,881 | - |
| `SDP_Verification/SDP_Attack_Spec/MC.cfg` | safety (12) | 526 | 11 |
| `SimplifiedFastPaxos/FastPaxos.cfg` | holds (0) | 25,617 | - |
| `SimplifiedFastPaxos/Paxos.cfg` | holds (0) | 1,207 | - |
| `SingleLaneBridge/MC.cfg` | holds (0) | 3,605 | - |
| `SlidingPuzzles/SlidingPuzzles.cfg` | safety (12) | 24,005 | 117 |
| `SlushProtocol/SlushSmall.cfg` | holds (0) | 274,678 | - |
| `SpanningTree/SpanTree.cfg` | holds (0) | 1,236 | - |
| `SpecificationRefinement/abstract.cfg` | holds (0) | 4 | - |
| `SpecificationRefinement/bad.cfg` | liveness (13) | 12 | 5 |
| `SpecificationRefinement/good.cfg` | holds (0) | 9 | - |
| `SpecifyingSystems/AdvancedExamples/MCInnerSequential.cfg` | holds (0) | 3,528 | - |
| `SpecifyingSystems/AsynchronousInterface/AsynchInterface.cfg` | holds (0) | 12 | - |
| `SpecifyingSystems/AsynchronousInterface/Channel.cfg` | holds (0) | 12 | - |
| `SpecifyingSystems/AsynchronousInterface/PrintValues.cfg` | holds (0) | 0 | - |
| `SpecifyingSystems/CachingMemory/MCInternalMemory.cfg` | holds (0) | 4,408 | - |
| `SpecifyingSystems/CachingMemory/MCWriteThroughCache.cfg` | holds (0) | 5,196 | - |
| `SpecifyingSystems/FIFO/MCInnerFIFO.cfg` | holds (0) | 3,864 | - |
| `SpecifyingSystems/HourClock/HourClock.cfg` | holds (0) | 12 | - |
| `SpecifyingSystems/HourClock/HourClock2.cfg` | holds (0) | 12 | - |
| `SpecifyingSystems/Liveness/LiveHourClock.cfg` | holds (0) | 12 | - |
| `SpecifyingSystems/Liveness/MCLiveInternalMemory.cfg` | holds (0) | 4,408 | - |
| `SpecifyingSystems/Liveness/MCLiveWriteThroughCache.cfg` | holds (0) | 5,196 | - |
| `SpecifyingSystems/RealTime/MCRealTimeHourClock.cfg` | liveness (13) | 216 | 4 |
| `SpecifyingSystems/SimpleMath/SimpleMath.cfg` | holds (0) | 0 | - |
| `SpecifyingSystems/TLC/ABCorrectness.cfg` | holds (0) | 20 | - |
| `SpecifyingSystems/TLC/MCAlternatingBit.cfg` | holds (0) | 240 | - |
| `StaleViewShrink/StaleShrink.cfg` | holds (0) | 16,848 | - |
| `StaleViewShrink/StaleShrinkV6Wait2x.cfg` | holds (0) | 43,348 | - |
| `StaleViewShrink/StaleShrinkV3Cascade.cfg` | safety (12) | 32,551 | 16 |
| `StaleViewShrink/StaleShrinkV6TooShort.cfg` | safety (12) | 2,132 | 10 |
| `Stones/Stones.cfg` | holds (0) | 0 | - |
| `TeachingConcurrency/Simple.cfg` | holds (0) | 723 | - |
| `TeachingConcurrency/SimpleRegular.cfg` | holds (0) | 277,726 | - |
| `TransitiveClosure/TransitiveClosure.cfg` | holds (0) | 0 | - |
| `TwoPhase/MCTwoPhase.cfg` | holds (0) | 4 | - |
| `YoYo/MCYoYoNoPruning.cfg` | holds (0) | 60 | - |
| `YoYo/MCYoYoPruning.cfg` | holds (0) | 102 | - |
| `YoYo/YoYoAllGraphs.cfg` | holds (0) | 26,731 | - |
| `acp/ACP_NB_TLC.cfg` | holds (0) | 4,284 | - |
| `acp/ACP_NB_WRONG_TLC.cfg` | safety (12) | 11,852 | 13 |
| `acp/ACP_SB_TLC.cfg` | holds (0) | 54,944 | - |
| `allocator/AllocatorImplementation.cfg` | holds (0) | 17,701 | - |
| `allocator/AllocatorRefinement.cfg` | holds (0) | 1,690 | - |
| `allocator/SchedulingAllocator.cfg` | holds (0) | 1,690 | - |
| `allocator/SimpleAllocator.cfg` | holds (0) | 400 | - |
| `barriers/Barrier.cfg` | holds (0) | 64 | - |
| `barriers/Barriers.cfg` | holds (0) | 29,279 | - |
| `bcastByz/bcastByz.cfg` | holds (0) | 14,424 | - |
| `bcastByz/bcastByzNoBcast.cfg` | holds (0) | 45 | - |
| `btree/MCbtree.cfg` | holds (0) | 374,727 | - |
| `btree/kvstore.cfg` | holds (0) | 2,641 | - |
| `byihive/VoucherCancel.cfg` | holds (0) | 4,199 | - |
| `byihive/VoucherIssue.cfg` | holds (0) | 4,199 | - |
| `byihive/VoucherLifeCycle.cfg` | holds (0) | 64 | - |
| `byihive/VoucherRedeem.cfg` | holds (0) | 4,199 | - |
| `byihive/VoucherTransfer.cfg` | holds (0) | 4,197 | - |
| `byzpaxos/Consensus.cfg` | holds (0) | 4 | - |
| `byzpaxos/VoteProof.cfg` | holds (0) | 6,962 | - |
| `chang_roberts/MCChangRoberts.cfg` | holds (0) | 137 | - |
| `dag-consensus/BlockDagTest.cfg` | holds (0) | 0 | - |
| `dag-consensus/TLCSailfish1.cfg` | holds (0) | 109,604 | - |
| `echo/MCEcho.cfg` | holds (0) | 75 | - |
| `ewd426/TokenRing.cfg` | holds (0) | 46,656 | - |
| `ewd840/EWD840.cfg` | holds (0) | 302 | - |
| `ewd840/SyncTerminationDetection.cfg` | holds (0) | 129 | - |
| `ewd998/AsyncTerminationDetection.cfg` | holds (0) | 4,097 | - |
| `glowingRaccoon/clean.cfg` | holds (0) | 63 | - |
| `glowingRaccoon/product.cfg` | holds (0) | 305 | - |
| `glowingRaccoon/stages.cfg` | holds (0) | 83 | - |
| `lamport_mutex/MCLamportMutex.cfg` | holds (0) | 724,274 | - |
| `locks_auxiliary_vars/Lock.cfg` | holds (0) | 12 | - |
| `locks_auxiliary_vars/LockHS.cfg` | holds (0) | 28 | - |
| `locks_auxiliary_vars/Peterson.cfg` | holds (0) | 42 | - |
| `nbacc_ray97/nbacc_ray97.cfg` | holds (0) | 3,016 | - |
| `nbacg_guer01/nbacg_guer01.cfg` | holds (0) | 24,922 | - |
| `spanning/MC_spanning.cfg` | safety (12) | 5 | 3 |
| `sums_even/MC_sums_even.cfg` | holds (0) | 0 | - |
| `tcp/MCtcp.cfg` | holds (0) | 1,182 | - |
| `tower_of_hanoi/Hanoi.toolbox/Model_1/MC.cfg` | safety (12) | 233 | 32 |
| `transaction_commit/2PCwithBTM.cfg` | holds (0) | 1,245 | - |
| `transaction_commit/TCommit.cfg` | holds (0) | 34 | - |
| `transaction_commit/TwoPhase.cfg` | holds (0) | 288 | - |

## The refused models

| Model | Refused for | TLC 1.8.0 with the library, exit |
|---|---|---:|
| `DiningPhilosophers/DiningPhilosophers_anim.cfg` | the ALIAS AnimAlias; the operator SVGElemToString of the module SVG (through SVGSerialize); the operator Serialize of the module IOUtils (through SVGSerialize) | 0 |
| `FiniteMonotonic/MCCRDT.cfg` | TLCGet | 10 |
| `FiniteMonotonic/MCDistributedReplicatedLog.cfg` | the configuration keyword VIEW with a PROPERTY; the operator LongestCommonPrefix of the module SequencesExt | 13 |
| `FiniteMonotonic/MCReplicatedLog.cfg` | TLCGet | 10 |
| `MisraReachability/MCReachabilityTestAllGraphs.cfg` | the operator RandomElement | 0 |
| `MisraReachability/MCReachabilityTestRandomGraphs.cfg` | the operator RandomElement | 0 |
| `SlidingPuzzles/SlidingPuzzles_anim.cfg` | the ALIAS AnimAlias; the operator SVGElemToString of the module SVG (through SVGSerialize); the operator Serialize of the module IOUtils (through SVGSerialize) | 12 |
| `SpanningTree/SpanTreeRandom.cfg` | the operator RandomElement | 0 |
| `SpanningTree/SpanTreeTest4Nodes.cfg` | the module Randomization | 0 |
| `TLC/TestGraphs.cfg` | the operator IOEnv of the module IOUtils | 0 |
| `braf/BufferedRandomAccessFile.cfg` | a module after the end of the first; the module Common; the module RandomAccessFile | 0 |
| `ewd840/EWD840_json.cfg` | the module Json, from the TLA+ CommunityModules; the module TLCExt; TLCSet | 0 |
| `ewd998/EWD998ChanID.cfg` | the configuration keyword VIEW with a PROPERTY; the file Folds.tla next to the spec | 0 |
| `ewd998/EWD998ChanTrace.cfg` | the file Folds.tla next to the spec; the module Json, from the TLA+ CommunityModules; the operator CausalOrder of the module VectorClocks; the operator IOEnv of the module IOUtils; TLCGet | 10 |
| `ewd998/EWD998PCal.cfg` | the file Folds.tla next to the spec | 0 |
| `tower_of_hanoi/Hanoi_anim.cfg` | the ALIAS AnimAlias; the operator SVGElemToString of the module SVG (through SVGSerialize); the operator Serialize of the module IOUtils (through SVGSerialize) | 12 |
