# `anabasis tla` against TLC

`anabasis tla` (#145) runs a hand-written spec on the checker built into
anabasis. This page is the evidence that it answers as TLC does: on every
model below it gives TLC's exit status, the same number of distinct states
and the same counterexample length, and what it cannot promise that for it
refuses by name before checking (status 255), never with a verdict.

- Reference: TLC 1.7.4 (`tla2tools.jar`, sha256
  `936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88`, the
  jar CI pins), on OpenJDK 11.
- Specs: [tlaplus/Examples](https://github.com/tlaplus/Examples) at commit
  `984af672f76467c5d43b699b3f0e3290c300e7a0`, MIT license ("All these TLA+
  examples are licensed under the MIT License", `LICENSE.md`); every model
  its manifests list for exhaustive search with a recorded runtime of 30 s
  or less: 149 models. They are run in place, not copied into this
  repository.
- The corpus: every model `anabasis check` generates for the 86 corpus
  twins, 130 models, all the same as TLC. The suite checks this on every run
  with TLC (`every_corpus_model_runs_on_tla_as_on_tlc` in
  `crates/anabasis/tests/tla.rs`).

Reproduce (on a machine with Java and a release build):

```sh
git clone https://github.com/tlaplus/Examples && git -C Examples checkout 984af672f76467c5d43b699b3f0e3290c300e7a0
python3 .github/scripts/tla-parity.py --anabasis target/release/anabasis \
  --jar tla2tools.jar --examples Examples --max-runtime 30
```

## Results

| | Models |
|---|---:|
| Same exit status, distinct states and counterexample length as TLC | 101 |
| Refused by name (status 255) | 48 |
| Different from TLC | 0 |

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
gives what TLC gives with one worker: on the 101 models with a verdict, the same
numbers as TLC with one worker (and with several, wherever no violation
stops the search).

What the 48 refusals name (a model can name several):

| Refused for | Models |
|---|---:|
| the module TLAPS | 29 |
| the module FiniteSetTheorems | 12 |
| the module Functions | 8 |
| TLCGet | 7 |
| the configuration keyword ALIAS | 7 |
| the module NaturalsInduction | 6 |
| the module SequencesExt | 5 |
| the module FiniteSetsExt | 4 |
| the module SVG | 3 |
| the module SequenceTheorems | 3 |
| the operator RandomElement | 3 |
| the module UndirectedGraphs | 3 |
| the number 1.3 | 3 |
| the number 10.1 | 3 |
| the number 2.3 | 3 |
| the module Bitwise | 2 |
| the module IOUtils | 2 |
| the module FunctionTheorems | 2 |
| the module Json | 2 |
| a TLC register | 1 |
| the module Randomization | 1 |
| a module after the end of the first | 1 |
| the module Relation | 1 |
| the module WellFoundedInduction | 1 |
| TLCSet | 1 |
| the module TLCExt | 1 |
| the configuration keyword POSTCONDITION | 1 |
| the module VectorClocks | 1 |
| the number 2.8 | 1 |
| the module BagsExt | 1 |

Of the 48, TLC 1.7.4 itself cannot run 46: it does not have the TLAPS or
CommunityModules modules either (150), or it does not read `ALIAS` (255 or
151). The other 2, `SpanTreeRandom` and `SpanTreeTest4Nodes`, draw values
at random, so TLC's counts change from run to run.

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
| `CarTalkPuzzle/CarTalkPuzzle.toolbox/Model_1/MC.cfg` | holds (0) | 0 | - |
| `CarTalkPuzzle/CarTalkPuzzle.toolbox/Model_2/MC.cfg` | holds (0) | 0 | - |
| `Chameneos/Chameneos.cfg` | holds (0) | 34,534 | - |
| `CheckpointCoordination/MCCheckpointCoordinationFailure.cfg` | safety (12) | 88,152 | 12 |
| `CigaretteSmokers/CigaretteSmokers.cfg` | holds (0) | 6 | - |
| `CoffeeCan/CoffeeCan1000Beans.cfg` | holds (0) | 501,500 | - |
| `CoffeeCan/CoffeeCan100Beans.cfg` | holds (0) | 5,150 | - |
| `DieHard/DieHard.cfg` | safety (12) | 14 | 7 |
| `DieHard/MCDieHarder.cfg` | safety (12) | 14 | 7 |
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
| `LeastCircularSubstring/MCLeastCircularSubstringSmall.cfg` | holds (0) | 8,554 | - |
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
| `Prisoners/Prisoners.cfg` | holds (0) | 214 | - |
| `Prisoners_Single_Switch/Prisoner.cfg` | holds (0) | 16 | - |
| `Prisoners_Single_Switch/PrisonerLightUnknown.cfg` | holds (0) | 62 | - |
| `Prisoners_Single_Switch/PrisonerSolo.cfg` | holds (0) | 2 | - |
| `Prisoners_Single_Switch/PrisonerSoloLightUnknown.cfg` | holds (0) | 4 | - |
| `ReadersWriters/MC.cfg` | holds (0) | 21,527 | - |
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
| `TransitiveClosure/TransitiveClosure.cfg` | holds (0) | 0 | - |
| `acp/ACP_NB_TLC.cfg` | holds (0) | 4,284 | - |
| `acp/ACP_NB_WRONG_TLC.cfg` | safety (12) | 11,852 | 13 |
| `acp/ACP_SB_TLC.cfg` | holds (0) | 54,944 | - |
| `allocator/AllocatorImplementation.cfg` | holds (0) | 17,701 | - |
| `allocator/AllocatorRefinement.cfg` | holds (0) | 1,690 | - |
| `allocator/SchedulingAllocator.cfg` | holds (0) | 1,690 | - |
| `allocator/SimpleAllocator.cfg` | holds (0) | 400 | - |
| `barriers/Barrier.cfg` | holds (0) | 64 | - |
| `btree/kvstore.cfg` | holds (0) | 2,641 | - |
| `byihive/VoucherCancel.cfg` | holds (0) | 4,199 | - |
| `byihive/VoucherIssue.cfg` | holds (0) | 4,199 | - |
| `byihive/VoucherLifeCycle.cfg` | holds (0) | 64 | - |
| `byihive/VoucherRedeem.cfg` | holds (0) | 4,199 | - |
| `byihive/VoucherTransfer.cfg` | holds (0) | 4,197 | - |
| `chang_roberts/MCChangRoberts.cfg` | holds (0) | 137 | - |
| `dag-consensus/BlockDagTest.cfg` | holds (0) | 0 | - |
| `dag-consensus/TLCSailfish1.cfg` | holds (0) | 109,604 | - |
| `echo/MCEcho.cfg` | holds (0) | 75 | - |
| `ewd840/SyncTerminationDetection.cfg` | holds (0) | 129 | - |
| `ewd998/AsyncTerminationDetection.cfg` | holds (0) | 4,097 | - |
| `glowingRaccoon/clean.cfg` | holds (0) | 63 | - |
| `glowingRaccoon/product.cfg` | holds (0) | 305 | - |
| `glowingRaccoon/stages.cfg` | holds (0) | 83 | - |
| `lamport_mutex/MCLamportMutex.cfg` | holds (0) | 724,274 | - |
| `nbacc_ray97/nbacc_ray97.cfg` | holds (0) | 3,016 | - |
| `nbacg_guer01/nbacg_guer01.cfg` | holds (0) | 24,922 | - |
| `spanning/MC_spanning.cfg` | safety (12) | 5 | 3 |
| `tower_of_hanoi/Hanoi.toolbox/Model_1/MC.cfg` | safety (12) | 233 | 32 |
| `transaction_commit/2PCwithBTM.cfg` | holds (0) | 1,245 | - |
| `transaction_commit/TCommit.cfg` | holds (0) | 34 | - |
| `transaction_commit/TwoPhase.cfg` | holds (0) | 288 | - |

## The refused models

| Model | Refused for | TLC 1.7.4 exit |
|---|---|---:|
| `Bakery-Boulangerie/MCBakery.cfg` | the module TLAPS | 150 |
| `DieHard/MCDieHardest.cfg` | TLCGet; a TLC register; the module FiniteSetsExt, from the TLA+ CommunityModules; the module Functions, from the TLA+ CommunityModules | 150 |
| `DiningPhilosophers/DiningPhilosophers_anim.cfg` | TLCGet; the configuration keyword ALIAS; the module SVG, from the TLA+ CommunityModules | 255 |
| `FiniteMonotonic/MCCRDT.cfg` | TLCGet; the module FiniteSetsExt, from the TLA+ CommunityModules | 150 |
| `FiniteMonotonic/MCDistributedReplicatedLog.cfg` | the module FiniteSetsExt, from the TLA+ CommunityModules; the module SequencesExt, from the TLA+ CommunityModules | 150 |
| `FiniteMonotonic/MCReplicatedLog.cfg` | TLCGet; the module FiniteSetsExt, from the TLA+ CommunityModules | 150 |
| `LearnProofs/MCFindHighest.cfg` | the module TLAPS | 150 |
| `LoopInvariance/MCBinarySearch.cfg` | the module TLAPS | 150 |
| `LoopInvariance/MCQuicksort.cfg` | the module FiniteSetTheorems; the module SequenceTheorems; the module TLAPS | 150 |
| `MisraReachability/MCReachabilityTestAllGraphs.cfg` | the module NaturalsInduction; the module TLAPS; the operator RandomElement | 150 |
| `MisraReachability/MCReachabilityTestRandomGraphs.cfg` | the module NaturalsInduction; the module TLAPS; the operator RandomElement | 150 |
| `Paxos/MCConsensus.cfg` | the module FiniteSetTheorems; the module TLAPS | 150 |
| `Paxos/MCPaxos.cfg` | the module FiniteSetTheorems; the module TLAPS | 150 |
| `Paxos/MCVoting.cfg` | the module FiniteSetTheorems; the module TLAPS | 150 |
| `PaxosHowToWinATuringAward/MCConsensus.cfg` | the module FiniteSetTheorems; the module TLAPS | 150 |
| `PaxosHowToWinATuringAward/MCPaxosTiny.cfg` | the module FiniteSetTheorems; the module TLAPS | 150 |
| `PaxosHowToWinATuringAward/MCVoting.cfg` | the module FiniteSetTheorems; the module TLAPS | 150 |
| `SDP_Verification/SDP_Attack_New_Solution_Spec/MC.cfg` | the module Bitwise, from the TLA+ CommunityModules; the module Functions, from the TLA+ CommunityModules | 150 |
| `SDP_Verification/SDP_Attack_Spec/MC.cfg` | the module Bitwise, from the TLA+ CommunityModules; the module Functions, from the TLA+ CommunityModules | 150 |
| `SlidingPuzzles/SlidingPuzzles_anim.cfg` | TLCGet; the configuration keyword ALIAS; the module SVG, from the TLA+ CommunityModules; the module SequencesExt, from the TLA+ CommunityModules | 150 |
| `SpanningTree/SpanTreeRandom.cfg` | the operator RandomElement | 0 |
| `SpanningTree/SpanTreeTest4Nodes.cfg` | the module Randomization | 0 |
| `TLC/TestGraphs.cfg` | the module IOUtils, from the TLA+ CommunityModules | 150 |
| `TeachingConcurrency/Simple.cfg` | the module TLAPS | 150 |
| `TeachingConcurrency/SimpleRegular.cfg` | the module TLAPS | 150 |
| `TwoPhase/MCTwoPhase.cfg` | the module TLAPS | 150 |
| `YoYo/MCYoYoNoPruning.cfg` | the module UndirectedGraphs, from the TLA+ CommunityModules | 150 |
| `YoYo/MCYoYoPruning.cfg` | the module UndirectedGraphs, from the TLA+ CommunityModules | 150 |
| `YoYo/YoYoAllGraphs.cfg` | the module UndirectedGraphs, from the TLA+ CommunityModules | 150 |
| `barriers/Barriers.cfg` | the module FiniteSetTheorems; the module TLAPS | 150 |
| `bcastByz/bcastByz.cfg` | the module FiniteSetTheorems; the module FunctionTheorems; the module Functions, from the TLA+ CommunityModules; the module NaturalsInduction; the module SequenceTheorems; the module TLAPS | 150 |
| `bcastByz/bcastByzNoBcast.cfg` | the module FiniteSetTheorems; the module FunctionTheorems; the module Functions, from the TLA+ CommunityModules; the module NaturalsInduction; the module SequenceTheorems; the module TLAPS | 150 |
| `braf/BufferedRandomAccessFile.cfg` | a module after the end of the first; the configuration keyword ALIAS | 255 |
| `btree/MCbtree.cfg` | the module Relation | 150 |
| `byzpaxos/Consensus.cfg` | the module FiniteSetTheorems; the module TLAPS | 150 |
| `byzpaxos/VoteProof.cfg` | the module FiniteSetTheorems; the module NaturalsInduction; the module TLAPS; the module WellFoundedInduction | 150 |
| `ewd426/TokenRing.cfg` | the configuration keyword ALIAS | 151 |
| `ewd840/EWD840.cfg` | the module TLAPS | 150 |
| `ewd840/EWD840_json.cfg` | TLCSet; the module Json, from the TLA+ CommunityModules; the module TLAPS; the module TLCExt | 150 |
| `ewd998/EWD998ChanID.cfg` | the module Functions, from the TLA+ CommunityModules; the module SequencesExt, from the TLA+ CommunityModules; the module TLAPS; the number 1.3; the number 10.1; the number 2.3 | 150 |
| `ewd998/EWD998ChanTrace.cfg` | TLCGet; the configuration keyword ALIAS; the configuration keyword POSTCONDITION; the module Functions, from the TLA+ CommunityModules; the module IOUtils, from the TLA+ CommunityModules; the module Json, from the TLA+ CommunityModules; the module SequencesExt, from the TLA+ CommunityModules; the module TLAPS; the module VectorClocks, from the TLA+ CommunityModules; the number 1.3; the number 10.1; the number 2.3; the number 2.8 | 150 |
| `ewd998/EWD998PCal.cfg` | the configuration keyword ALIAS; the module BagsExt, from the TLA+ CommunityModules; the module Functions, from the TLA+ CommunityModules; the module TLAPS; the number 1.3; the number 10.1; the number 2.3 | 150 |
| `locks_auxiliary_vars/Lock.cfg` | the module TLAPS | 150 |
| `locks_auxiliary_vars/LockHS.cfg` | the module NaturalsInduction; the module TLAPS | 150 |
| `locks_auxiliary_vars/Peterson.cfg` | the module TLAPS | 150 |
| `sums_even/MC_sums_even.cfg` | the module TLAPS | 150 |
| `tcp/MCtcp.cfg` | the module SequencesExt, from the TLA+ CommunityModules | 150 |
| `tower_of_hanoi/Hanoi_anim.cfg` | TLCGet; the configuration keyword ALIAS; the module SVG, from the TLA+ CommunityModules | 255 |
