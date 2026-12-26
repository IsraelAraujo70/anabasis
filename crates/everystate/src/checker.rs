//! Explicit-state breadth-first model checker (port of checker.ts).
use crate::ast::{Node, Wrap, E, K, N};
use crate::eval::*;
use crate::intern::*;
use crate::model::*;
use crate::states::{Origin, Origins, States};
use crate::symmetry::Symmetry;
use crate::value::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[derive(Clone)]
pub struct TraceStep {
    pub state: StateRef,
    pub action: Option<usize>,
    pub id: i64,
}
#[derive(Clone, Copy)]
pub struct Outdegree {
    pub min: u32,
    pub avg: u32,
    pub p95: u32,
    pub max: u32,
}
#[derive(Default)]
pub struct CheckResult {
    pub status: &'static str,
    pub name: Option<String>,
    /// liveness: every PROPERTY that the counterexample violates, in the order of the configuration
    /// (TLC's message names them all; `name` is the first)
    pub violated: Vec<String>,
    pub message: Option<String>,
    pub trace: Option<Vec<TraceStep>>,
    /// liveness: index (0-based) of the state the lasso returns to; -1 = stuttering
    pub loop_to: Option<i64>,
    pub loop_action: Option<usize>,
    pub live_branches: usize,
    /// liveness: the counterexample is the trace followed by stuttering, and was found during the search
    /// when its last state was expanded (a safety-shaped temporal property; liveness.rs, `Onfly`). TLC
    /// reports it without a stuttering line and exits with status 12.
    pub finite: bool,
    /// a violation that the search goes on after (`-continue`; `Events::violation`)
    pub continued: bool,
    /// deadlock: the temporal counterexample that the deadlocked state completes as well; TLC prints both
    pub also: Option<Box<CheckResult>>,
    /// TLC-style list of nested expression positions for evaluation errors
    pub call_stack: Option<String>,
    /// `call_stack` comes before the error, as TLC prints it for a predicate of a temporal formula
    /// (Worker.doNextCheckLiveness), and not after the behaviour
    pub stack_first: bool,
    /// the reason TLC gives after "TLC was unable to fingerprint": its second pass met the error in a
    /// function value (`TlaError::in_fcn`)
    pub unfingerprinted: Option<String>,
    /// TLC message code for `message`, when it is not a generic error
    pub code: Option<u32>,
    /// TLC's exit status, when it is not the one of `status` and `code` (an evaluation error: `failed`)
    pub exit: Option<i32>,
    /// TLC's name for the exception it reports the error as, when that is not java.lang.RuntimeException
    pub exception: Option<&'static str>,
    /// an evaluation error of the search, before TLC's second pass over the step (`second_pass`): the
    /// state that was being expanded, and the exit status when that pass meets no error
    pub(crate) redo: Option<(usize, i32)>,
    pub generated: u64,
    pub distinct: u64,
    pub queue: u64,
    pub depth: u32,
    pub init_generated: u64,
    pub init_distinct: u64,
    pub print_summary: bool,
    pub outdegree: Option<Outdegree>,
}

/// Progress notifications (the CLI prints TLC's progress messages from these).
pub trait Events {
    fn init_done(&mut self, _init_generated: u64, _init_distinct: u64) {}
    /// Every 1024 expanded states, and after a level that the workers searched.
    fn progress(&mut self, _depth: u32, _generated: u64, _distinct: u64, _queue: u64) {}
    /// phase: "branches" | "start" | "end"
    fn liveness(&mut self, _phase: &str, _branches: usize, _depth: u32, _generated: u64, _distinct: u64) {}
    /// A remark about the run itself (the parallel search going back to one worker).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    fn note(&mut self, _text: &str) {}
    /// `-continue`: a violation that the search goes on after.
    fn violation(&mut self, _model: &Model, _r: CheckResult) {}
    /// False when the next one would be thrown away: the search need not make its behaviour.
    fn wants_violation(&self) -> bool {
        false
    }
}

/// When temporal properties are checked (TLC's `-lncheck`; see "Periodic liveness checking" in liveness.rs).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum LnCheck {
    /// TLC's default: on the partial state graph during the search, the first time when `first`
    /// states have been expanded, and on the complete graph at the end.
    Periodic { first: usize },
    /// `-lncheck final` (and `seqfinal`): only on the complete graph.
    Final,
    /// `-lncheck off`: never. TLC then reports success whatever the temporal properties say.
    Off,
}
/// The number of expanded states at which the first periodic liveness check runs.
pub const LNCHECK_FIRST: usize = 1 << 16;
impl Default for LnCheck {
    fn default() -> LnCheck {
        LnCheck::Periodic { first: LNCHECK_FIRST }
    }
}

/// anabasis: what was recorded when a watched invariant first evaluated to false.
#[derive(Debug, Clone, Copy)]
pub struct WatchHit {
    pub depth: u64,
    pub distinct: u64,
    pub generated: u64,
}

/// anabasis: non-stopping latched observers for named target invariants of a multi-rule mutant.
///
/// Watched invariants are matched by name after `build_model` (so dropped constant `TRUE`
/// invariants never shift indices): once a watched invariant evaluates to `false` on any
/// reachable state, its slot latches to `true` and it is never evaluated again. The search stops
/// as soon as every watched invariant has been seen `false`.
///
/// Soundness with `StepMemo::known_after`: because `seen` is strictly monotonic (`false -> true`)
/// and every state of level `L` is checked before level `L + 1` begins, any still-unlatched
/// watched invariant held on the parent state `cur` of any transition `cur -> row`.
pub struct Watch {
    /// Names of watched invariants, in slot order (`0..names.len()`).
    names: Vec<String>,
    seen: Vec<std::sync::atomic::AtomicBool>,
    any_seen: std::sync::atomic::AtomicBool,
    remaining: std::sync::atomic::AtomicUsize,
    hits: Vec<std::sync::Mutex<Option<WatchHit>>>,
}

impl Watch {
    /// Watches named target invariants of a multi-rule mutant, stopping once all have violated.
    pub fn multi_rule(names: Vec<String>) -> Watch {
        let count = names.len();
        Watch {
            names,
            seen: (0..count).map(|_| std::sync::atomic::AtomicBool::new(false)).collect(),
            any_seen: std::sync::atomic::AtomicBool::new(false),
            remaining: std::sync::atomic::AtomicUsize::new(count),
            hits: (0..count).map(|_| std::sync::Mutex::new(None)).collect(),
        }
    }

    pub fn slot_of_name(&self, name: &str) -> Option<usize> {
        self.names.iter().position(|n| n == name)
    }

    #[inline]
    pub fn is_slot_skipped(&self, slot: usize) -> bool {
        self.seen[slot].load(std::sync::atomic::Ordering::Acquire)
    }

    #[inline]
    pub fn any_seen(&self) -> bool {
        self.any_seen.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn hit(&self, slot: usize) -> Option<WatchHit> {
        *self.hits[slot].lock().expect("watch hit lock")
    }

    #[inline]
    pub fn should_stop(&self) -> bool {
        self.remaining.load(std::sync::atomic::Ordering::Acquire) == 0
    }

    pub fn note_false(&self, slot: usize, depth: u64, distinct: u64, generated: u64) {
        use std::sync::atomic::Ordering::{AcqRel, Release};
        // Publish `any_seen` and the hit BEFORE flipping `seen[slot]` so no thread can skip `slot`
        // while still believing `any_seen` is false, and any reader after `should_stop()` sees the hit.
        self.any_seen.store(true, Release);
        {
            let mut h = self.hits[slot].lock().expect("watch hit lock");
            if h.is_none() {
                *h = Some(WatchHit { depth, distinct, generated });
            }
        }
        if !self.seen[slot].swap(true, AcqRel) {
            self.remaining.fetch_sub(1, AcqRel);
        }
    }
}

pub struct CheckOptions {
    pub check_deadlock: bool,
    pub record_graph: bool,
    pub lncheck: LnCheck,
    /// parallel breadth-first search (`-workers N`, N > 1); None = one worker
    pub par: Option<ParConfig>,
    /// Where the states are kept; None = in memory. With a store the search runs on one worker, on
    /// values and without the step cache (see `Checker::ext`).
    pub store: Option<Box<dyn crate::store::StateStore>>,
    /// count the states each action generates and finds (`-coverage`; `Checker::coverage`)
    pub coverage: bool,
    /// go on after a violation of an invariant or an action property (`-continue`; continuation.rs)
    pub continuation: bool,
    /// anabasis: non-stopping latched invariant observers (`Watch`).
    pub watch: Option<std::sync::Arc<Watch>>,
}

/// What `-coverage` counts during a search (`Checker::cover`). The states an action found are not
/// here: they are counted at the end, from `Checker::origins`.
#[derive(Default)]
pub(crate) struct Tally {
    /// per action: the successors it generated
    pub(crate) generated: Vec<u64>,
    /// per action: the new states that only TLC's second pass came to (`Checker::second_pass`)
    found_again: Vec<u64>,
    /// per initial predicate: the states it gave, and the complete states it did not hold for
    init: Vec<[u64; 2]>,
    /// how often the initial states were enumerated again: for a behaviour (`Checker::cover_replay`),
    /// or as far as the one that could not be evaluated (`Checker::init_failed`)
    pub(crate) init_again: Cell<u64>,
    /// The actions of the successors of the state the sequential search expanded last, and the
    /// number of states generated before them. They are counted when the next state is expanded or
    /// at the end, as many as the search got to, so that the loop over the successors pays nothing.
    last: Vec<u32>,
    before: u64,
}
impl Tally {
    /// Counts the successors of the state expanded last; `generated` is the search's count now.
    fn settle(&mut self, generated: u64) {
        let n = ((generated - self.before) as usize).min(self.last.len());
        for &a in &self.last[..n] {
            self.generated[a as usize] += 1;
        }
        self.last.clear();
    }
    /// The actions of the successors generated for one state.
    pub(crate) fn count(&mut self, acts: &[u32]) {
        for &a in acts {
            self.generated[a as usize] += 1;
        }
    }
}
/// One line of TLC's coverage report: an initial predicate or an action, with its two counts.
pub struct CoverLine {
    pub label: String,
    pub init: bool,
    /// an action: the new states it found; an initial predicate: the states it gave
    pub distinct: u64,
    /// an action: the states it generated; an initial predicate: also the complete states it did not hold for
    pub generated: u64,
}

/// How to run the search on several threads. Every worker thread builds its own copy of the model
/// (`factory`), because the evaluator, the syntax tree and all values are single-threaded.
#[derive(Clone)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub struct ParConfig {
    pub workers: usize,
    /// anabasis: called with what tells the worker to stop (`par::Engine::stop`)
    pub factory: std::sync::Arc<dyn Fn(std::sync::Arc<std::sync::atomic::AtomicBool>) -> R<Model> + Send + Sync>,
    /// a level is searched in parallel when it has at least this many states
    pub min_frontier: usize,
    /// ... and, unless `eager`, the search has been running for a moment (starting the workers costs
    /// about as much as checking a small model)
    pub eager: bool,
    /// states per unit of work handed to a worker; 0 = chosen per level
    pub chunk: usize,
}

/// Open-addressing hash set of 64-bit fingerprints mapping to state ids.
///
/// One thread writes it while others may read it (the parallel search merges a level while the workers
/// still look fingerprints up): a slot's id is stored before its key, which is stored with release
/// ordering and read with acquire ordering, so a reader that finds a key finds its id. Growing needs
/// `&mut`, so no reader is left; `put_shared` refuses to insert when it would have to grow.
///
/// A large set is cut in `SEGMENTS` segments of consecutive slots, by the top bits of the fingerprint
/// (`segment`, the same whatever the size of the set), and a fingerprint is looked for in its segment
/// only (probing wraps around inside it): threads that insert fingerprints of disjoint sets of segments
/// do not meet (`insert_owned`, the parallel search's merge). The set doubles when it is `full`, a
/// segment at a time: the memory of each segment of the old set is given back once its fingerprints
/// are in the new one (`refill_segment`).
pub struct FpSet {
    keys: Box<[AtomicU64]>, // 0 = empty
    /// The id of each fingerprint's state, or nothing in a set that keeps no ids (`keep_ids`). An id of
    /// 0 is what an untouched slot holds and is never written.
    ids: Box<[AtomicU32]>,
    size: AtomicUsize,
    /// slots per segment - 1, and per segment (a set of one segment: all its slots - 1, and 0)
    seg_mask: usize,
    seg_len: usize,
}
/// The segments of a set of at least `SEGMENTED` slots (a smaller one has one segment: a segment of
/// 1024 slots or more in a set at most `full` is far from full however its share of the fingerprints
/// falls).
pub const SEGMENTS: usize = 64;
const SEGMENTED: usize = SEGMENTS << 10;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering as AtOrd};
// (zeroed memory from the allocator, as `vec![0; n]` gets it: the pages are touched only when used)
pub(crate) fn zeroed_u64(n: usize) -> Box<[AtomicU64]> {
    let b = vec![0u64; n].into_boxed_slice();
    // SAFETY: AtomicU64 has the same size and bit validity as u64, and the same alignment (asserted below)
    unsafe { Box::from_raw(Box::into_raw(b) as *mut [AtomicU64]) }
}
fn zeroed_u32(n: usize) -> Box<[AtomicU32]> {
    let b = vec![0u32; n].into_boxed_slice();
    // SAFETY: AtomicU32 has the same size and bit validity as u32, and the same alignment (asserted below)
    unsafe { Box::from_raw(Box::into_raw(b) as *mut [AtomicU32]) }
}
// (an atomic can be more aligned than its integer, as AtomicU64 is on 32-bit x86; not on any target here)
const _: () = assert!(std::mem::align_of::<AtomicU64>() == std::mem::align_of::<u64>());
const _: () = assert!(std::mem::align_of::<AtomicU32>() == std::mem::align_of::<u32>());
/// Whether a set of `cap` slots with `len` fingerprints must grow before it takes another: it is half
/// full, or 3/4 full once it has `DENSE` slots. (A table that large misses the cache whatever its
/// load, and the longer probes cost less than the memory: 10.3M fingerprints take 128 MB, not 256 MB.
/// A smaller table filled to 3/4 made models of up to 1.7M states 3% slower.)
#[inline(always)]
fn full(len: usize, cap: usize) -> bool {
    if cap < DENSE { len * 2 >= cap } else { len * 4 >= cap * 3 }
}
const DENSE: usize = 1 << 24;
impl FpSet {
    /// (small: it doubles as it fills, and a model of a few states does not zero 768 KB for nothing)
    pub fn new() -> FpSet {
        FpSet::with_capacity(1 << 10)
    }
    /// `cap` must be a power of two.
    pub fn with_capacity(cap: usize) -> FpSet {
        FpSet::sized(cap, true)
    }
    fn sized(cap: usize, ids: bool) -> FpSet {
        let (seg_mask, seg_len) = Self::segs_for(cap);
        let ids = if ids { zeroed_u32(cap) } else { Box::new([]) };
        FpSet { keys: zeroed_u64(cap), ids, size: AtomicUsize::new(0), seg_mask, seg_len }
    }
    /// Whether the set stores the ids it is given, set before anything is inserted: a search that
    /// never asks for them (`Checker::set_id` gives 0 for every state) has a set without (whose `get`
    /// gives 0), which then never allocates an array that zeroing can make resident (the allocator
    /// zeroes memory it reuses).
    pub(crate) fn keep_ids(&mut self, ids: bool) {
        debug_assert!(self.len() == 0);
        if ids == self.ids.is_empty() {
            *self = FpSet::sized(self.keys.len(), ids);
        }
    }
    #[inline(always)]
    fn id(&self, i: usize) -> u32 {
        self.ids.get(i).map_or(0, |x| x.load(AtOrd::Relaxed))
    }
    fn segs_for(cap: usize) -> (usize, usize) {
        if cap >= SEGMENTED { (cap / SEGMENTS - 1, cap / SEGMENTS) } else { (cap - 1, 0) }
    }
    /// Whether the set is cut in segments (see `segment`).
    pub fn segmented(&self) -> bool {
        self.seg_len > 0
    }
    /// The slot where the search for a key starts.
    #[inline(always)]
    fn home(&self, key: u64) -> usize {
        (Self::segment_of(key) * self.seg_len) | (key as usize & self.seg_mask)
    }
    #[inline(always)]
    fn segment_of(key: u64) -> usize {
        (key >> (64 - SEGMENTS.trailing_zeros())) as usize
    }
    /// The slot after `i` in its segment.
    #[inline(always)]
    fn next(&self, i: usize) -> usize {
        (i & !self.seg_mask) | ((i + 1) & self.seg_mask)
    }
    /// The segment of `fp` (below `SEGMENTS`) when the set is `segmented`.
    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    pub fn segment(fp: u64) -> usize {
        Self::segment_of(Self::key(fp))
    }
    pub fn len(&self) -> usize {
        self.size.load(AtOrd::Relaxed)
    }
    #[inline]
    fn key(fp: u64) -> u64 {
        if fp == 0 { 0x9E37_79B9_7F4A_7C15 } else { fp }
    }
    /// The id stored for `fp`, without inserting.
    #[inline]
    pub fn get(&self, fp: u64) -> Option<u32> {
        let fp = Self::key(fp);
        let mut i = self.home(fp);
        loop {
            let k = self.keys[i].load(AtOrd::Acquire);
            if k == 0 {
                return None;
            }
            if k == fp {
                return Some(self.id(i));
            }
            i = self.next(i);
        }
    }
    /// Returns the existing id, or None after inserting `id`.
    #[inline]
    pub fn put(&mut self, fp: u64, id: u32) -> Option<u32> {
        if full(*self.size.get_mut(), self.keys.len()) {
            self.grow();
        }
        let fp = Self::key(fp);
        let mut i = self.home(fp);
        loop {
            let k = *self.keys[i].get_mut();
            if k == 0 {
                if id != 0 {
                    *self.ids[i].get_mut() = id;
                }
                *self.keys[i].get_mut() = fp;
                *self.size.get_mut() += 1;
                return None;
            }
            if k == fp {
                return Some(self.id(i));
            }
            i = self.next(i);
        }
    }
    /// `put` while other threads may be reading; Err(()) when the set would have to grow first.
    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    pub fn put_shared(&self, fp: u64, id: u32) -> Result<Option<u32>, ()> {
        if full(self.size.load(AtOrd::Relaxed), self.keys.len()) {
            return match self.get(fp) {
                Some(x) => Ok(Some(x)),
                None => Err(()),
            };
        }
        Ok(self.insert(fp, id))
    }
    /// Inserts `fp` (with id 0) unless it is there; whether it was not. For threads that insert at once,
    /// each into segments no other touches, while nobody reads, into a set with room for all they insert
    /// (`room`); the size is theirs to update (`add_len`).
    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    pub fn insert_owned(&self, fp: u64) -> bool {
        let fp = Self::key(fp);
        let mut i = self.home(fp);
        loop {
            let k = self.keys[i].load(AtOrd::Relaxed);
            if k == 0 {
                self.keys[i].store(fp, AtOrd::Relaxed);
                return true;
            }
            if k == fp {
                return false;
            }
            i = self.next(i);
        }
    }
    /// Counts `n` fingerprints that `insert_owned` inserted.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn add_len(&self, n: usize) {
        self.size.fetch_add(n, AtOrd::Relaxed);
    }
    /// (only one thread inserts at a time into a segment)
    #[cfg(not(target_arch = "wasm32"))]
    #[inline]
    fn insert(&self, fp: u64, id: u32) -> Option<u32> {
        let fp = Self::key(fp);
        let mut i = self.home(fp);
        loop {
            let k = self.keys[i].load(AtOrd::Relaxed);
            if k == 0 {
                if id != 0 {
                    self.ids[i].store(id, AtOrd::Relaxed);
                }
                self.keys[i].store(fp, AtOrd::Release);
                self.size.fetch_add(1, AtOrd::Relaxed);
                return None;
            }
            if k == fp {
                return Some(self.id(i));
            }
            i = self.next(i);
        }
    }
    /// Whether `fp` is in the set. (`&mut`: nobody else reads it, so the loads need no ordering.)
    #[inline]
    pub fn contains(&mut self, fp: u64) -> bool {
        let fp = Self::key(fp);
        let mut i = self.home(fp);
        loop {
            let k = *self.keys[i].get_mut();
            if k == 0 {
                return false;
            }
            if k == fp {
                return true;
            }
            i = self.next(i);
        }
    }
    /// Starts loading the slot where `fp` would be (a lookup of it soon after then waits less).
    #[inline]
    pub fn prefetch(&self, fp: u64) {
        let i = self.home(Self::key(fp));
        let p = self.keys[i].as_ptr() as *const u8;
        #[cfg(target_arch = "aarch64")]
        // SAFETY: a prefetch only hints the cache; the address is inside the table
        unsafe {
            std::arch::asm!("prfm pldl1keep, [{0}]", in(reg) p, options(nostack, readonly, preserves_flags));
        }
        #[cfg(target_arch = "x86_64")]
        // SAFETY: as above
        unsafe {
            std::arch::x86_64::_mm_prefetch(p as *const i8, std::arch::x86_64::_MM_HINT_T0);
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        let _ = p;
    }
    /// Whether `more` insertions fit without growing.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn room(&self, more: usize) -> bool {
        !full(self.len() + more, self.keys.len())
    }
    pub fn capacity(&self) -> usize {
        self.keys.len()
    }
    /// The capacity a set with `len` fingerprints must have to take `more` without growing (`room`).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn capacity_for(&self, more: usize) -> usize {
        let mut cap = self.capacity();
        while full(self.len() + more, cap) {
            cap *= 2;
        }
        cap
    }
    /// A set of `cap` slots (a power of two, at least this one's, which is segmented) to be filled with
    /// this set's fingerprints by `refill_segment`, for every segment; it counts them already.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn empty_like(&self, cap: usize) -> FpSet {
        debug_assert!(self.segmented() && cap >= self.capacity() && cap.is_power_of_two());
        let mut s = FpSet::sized(cap, !self.ids.is_empty());
        *s.size.get_mut() = self.len();
        s
    }
    /// Puts the fingerprints of segment `seg` of `old` into this set (larger, segmented: they go to the
    /// same segment), and gives the memory of that segment of `old` back (`release`), so that a set
    /// that grows is not in memory twice. Threads that fill different segments at once do not meet.
    pub(crate) fn refill_segment(&self, old: &FpSet, seg: usize) {
        let slots = seg * old.seg_len..(seg + 1) * old.seg_len;
        self.refill(old, slots.clone());
        release(&old.keys[slots.clone()]);
        if !old.ids.is_empty() {
            release(&old.ids[slots]);
        }
    }
    /// Puts the fingerprints in `slots` of `old` into this set.
    fn refill(&self, old: &FpSet, slots: std::ops::Range<usize>) {
        for j in slots {
            let k = old.keys[j].load(AtOrd::Relaxed);
            if k == 0 {
                continue;
            }
            let mut i = self.home(k);
            while self.keys[i].load(AtOrd::Relaxed) != 0 {
                i = self.next(i);
            }
            let id = old.id(j);
            if id != 0 {
                self.ids[i].store(id, AtOrd::Relaxed);
            }
            self.keys[i].store(k, AtOrd::Relaxed);
        }
    }
    pub(crate) fn grow(&mut self) {
        let mut new = FpSet::sized(self.keys.len() * 2, !self.ids.is_empty());
        *new.size.get_mut() = self.len();
        if self.segmented() {
            for seg in 0..SEGMENTS {
                new.refill_segment(self, seg);
            }
        } else {
            new.refill(self, 0..self.keys.len());
        }
        *self = new;
    }
}
/// Gives the memory of the whole pages inside `a` back to the system, where it can be told to (Linux);
/// they read as zeros after. For a part of an array that nothing reads again.
#[cfg(target_os = "linux")]
fn release<T>(a: &[T]) {
    extern "C" {
        fn madvise(addr: *mut std::ffi::c_void, len: usize, advice: i32) -> i32;
        fn sysconf(name: i32) -> std::ffi::c_long;
    }
    const MADV_DONTNEED: i32 = 4;
    const SC_PAGESIZE: i32 = 30;
    static PAGE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    // SAFETY: reads a constant of the system
    let page = *PAGE.get_or_init(|| unsafe { sysconf(SC_PAGESIZE) }.max(1) as usize);
    let (p, len) = (a.as_ptr() as usize, std::mem::size_of_val(a));
    let (start, end) = (p.next_multiple_of(page), (p + len) / page * page);
    if end > start {
        // SAFETY: the pages are inside `a`, which is anonymous memory of this process; whoever reads them
        // after reads zeros (and nobody does)
        unsafe {
            madvise(start as *mut std::ffi::c_void, end - start, MADV_DONTNEED);
        }
    }
}
#[cfg(not(target_os = "linux"))]
fn release<T>(_: &[T]) {}

// ---- state fingerprints ----
// A state's fingerprint is `fp_finish` of the sum (mod 2^64) of one term per variable; a term mixes the
// variable's index with the word of its value (`value_word`: content-based, cached inside composite values).
// Being a sum, the fingerprint of a successor is its parent's with the terms of the changed variables
// replaced, so unchanged variables cost one pointer comparison each.
#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
#[inline]
pub(crate) fn var_term(i: usize, word: u64) -> u64 {
    mix64(word ^ (i as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}
#[inline]
pub(crate) fn fp_finish(sum: u64) -> u64 {
    mix64(sum ^ 0x243F_6A88_85A3_08D3)
}
pub(crate) fn fp_sum(vals: &[Value]) -> R<u64> {
    let mut sum = 0u64;
    for (i, v) in vals.iter().enumerate() {
        sum = sum.wrapping_add(var_term(i, value_word(v)?));
    }
    Ok(sum)
}
/// The two values are certainly equal: the same scalar or the same shared composite.
#[inline]
pub(crate) fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        (Value::Model(x), Value::Model(y)) => x == y,
        (Value::Tuple(x), Value::Tuple(y)) => Rc::ptr_eq(x, y),
        (Value::Record(x), Value::Record(y)) => Rc::ptr_eq(x, y),
        (Value::Fcn(x), Value::Fcn(y)) => Rc::ptr_eq(x, y),
        (Value::Set(x), Value::Set(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}

/// The state with every value replaced by the canonical equal value, where there is one (`hashcons`).
fn canon_state(s: &StateRef, nv: usize) -> StateRef {
    StateData::new(s.snapshot(nv).into_iter().map(crate::hashcons::canon_or_keep).collect())
}

/// The fingerprint terms of the variables of a state whose successors are being fingerprinted.
#[derive(Default)]
pub(crate) struct ParentTerms {
    term: Vec<u64>,
    /// the words the terms were made from
    word: Vec<u64>,
    sum: u64,
}
impl ParentTerms {
    /// What a successor's fingerprint is computed from at a step-cache hit (`compile::cached_rows`).
    pub(crate) fn fp_ctx<'a>(&'a self, seen: &'a FpSet) -> crate::compile::FpCtx<'a> {
        crate::compile::FpCtx { seen, ids: crate::hashcons::Local::get(), words: &self.word, terms: &self.term, sum: self.sum, verify: crate::compile::verify_deltas() }
    }
}

/// Where `successors_with` puts the successors it finds.
trait Sink {
    fn emit(&mut self, vals: &[Value], action: u32);
    fn mark(&self) -> usize;
    /// Forgets the successors emitted since `mark`.
    fn truncate(&mut self, mark: usize);
}

/// Gives `sink` the successor a compiled plan made in `nxt` by action `ai`. One that is not complete
/// is an error without words: the tree-walker, run again on the action, words it.
#[inline]
fn emit_planned(nxt: &StateData, n: usize, ai: usize, sink: &mut dyn Sink) -> R<()> {
    if !nxt.all_defined(n) {
        return Err(Box::new(Fail::Check { status: "incomplete", message: String::new() }));
    }
    nxt.with(|v| sink.emit(&v[..n], ai as u32));
    Ok(())
}
struct StateSink<'a> {
    out: &'a mut Vec<StateRef>,
    act: &'a mut Vec<u32>,
}
impl Sink for StateSink<'_> {
    fn emit(&mut self, vals: &[Value], action: u32) {
        self.out.push(StateData::new(vals.to_vec()));
        self.act.push(action);
    }
    fn mark(&self) -> usize {
        self.act.len()
    }
    fn truncate(&mut self, mark: usize) {
        self.out.truncate(mark);
        self.act.truncate(mark);
    }
}
struct RowSink<'a> {
    out: &'a mut Vec<Value>,
    act: &'a mut Vec<u32>,
    n: usize,
}
impl Sink for RowSink<'_> {
    fn emit(&mut self, vals: &[Value], action: u32) {
        self.out.extend_from_slice(vals);
        self.act.push(action);
    }
    fn mark(&self) -> usize {
        self.act.len()
    }
    fn truncate(&mut self, mark: usize) {
        self.out.truncate(mark * self.n);
        self.act.truncate(mark);
    }
}

/// Successors as rows of ids (see `stepcache::Rows`); a step-cache hit adds to the same rows directly.
struct IdSink<'a> {
    rows: &'a std::cell::RefCell<crate::stepcache::Rows>,
    /// where the rows were at the last mark
    at: Cell<Option<crate::stepcache::RowsMark>>,
}
impl Sink for IdSink<'_> {
    fn emit(&mut self, vals: &[Value], _action: u32) {
        // (the action is `cur_act`, set by `successors_with`)
        self.rows.borrow_mut().push_values(vals);
    }
    fn mark(&self) -> usize {
        let r = self.rows.borrow();
        self.at.set(Some(r.mark()));
        r.len()
    }
    fn truncate(&mut self, _mark: usize) {
        let m = self.at.get().expect("a mark before truncating");
        self.rows.borrow_mut().truncate(m);
    }
}

/// The states of a search whose successors are rows of ids: the row of each state, in state order.
/// A variable whose value cannot be interned is `NOT_INTERNED + i`, `i` an index into `opaque`.
#[derive(Default)]
pub(crate) struct IdStore {
    nv: usize,
    /// the rows of the states from `base` on
    ids: Vec<crate::hashcons::Id>,
    /// the states before `base` have been released, and so have those before `gone` (their rows are
    /// still in `ids` until enough of them make moving the rest worth it)
    base: usize,
    gone: usize,
    opaque: Vec<Value>,
}
impl IdStore {
    fn row(&self, i: usize) -> &[crate::hashcons::Id] {
        &self.ids[(i - self.base) * self.nv..(i - self.base + 1) * self.nv]
    }
    /// The rows of the states from `i` on.
    fn rows_from(&self, i: usize) -> &[crate::hashcons::Id] {
        &self.ids[(i - self.base) * self.nv..]
    }
    /// The rows of the states before `upto` are not needed again.
    fn release(&mut self, upto: usize) {
        self.gone = upto;
        let (dead, held) = (upto - self.base, self.ids.len() / self.nv.max(1));
        if dead >= 1 << 12 && dead * 2 >= held {
            self.ids.drain(..dead * self.nv);
            self.base = upto;
        }
    }
    /// Appends a successor row of `rows`, interning the values it holds as values (those that cannot be
    /// interned stay values, in `opaque`).
    fn push_row(&mut self, row: &[crate::hashcons::Id], rows: &crate::stepcache::Rows) {
        use crate::hashcons::NOT_INTERNED;
        for &x in row {
            if x >= NOT_INTERNED {
                let v = rows.value(x);
                match crate::hashcons::id(&v) {
                    Some(y) => self.ids.push(y),
                    None => {
                        self.opaque.push(v);
                        self.ids.push(NOT_INTERNED + (self.opaque.len() - 1) as u32);
                    }
                }
            } else {
                self.ids.push(x);
            }
        }
    }
    pub(crate) fn push_values(&mut self, vals: &[Value]) {
        for v in &vals[..self.nv] {
            self.push_value(v);
        }
    }
    /// Appends one variable of a row; its id, unless the value cannot be interned.
    #[inline]
    pub(crate) fn push_value(&mut self, v: &Value) -> Option<crate::hashcons::Id> {
        use crate::hashcons::NOT_INTERNED;
        let x = crate::hashcons::id(v);
        match x {
            Some(x) => self.ids.push(x),
            None => {
                self.opaque.push(v.clone());
                self.ids.push(NOT_INTERNED + (self.opaque.len() - 1) as u32);
            }
        }
        x
    }
    /// Appends one variable of a row, by the id of its value.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn push_id(&mut self, x: crate::hashcons::Id) {
        self.ids.push(x);
    }
    /// The fingerprint terms of the state whose row is `row` (as `Checker::parent_terms` gets them from
    /// its values).
    fn parent_terms(&self, row: &[crate::hashcons::Id], nv: usize, pt: &mut ParentTerms) -> R<()> {
        use crate::hashcons::NOT_INTERNED;
        pt.term.resize(nv, 0);
        pt.word.resize(nv, 0);
        pt.sum = 0;
        let ids = crate::hashcons::Local::get();
        for (k, &x) in row[..nv].iter().enumerate() {
            let w = if x >= NOT_INTERNED { value_word(&self.opaque[(x - NOT_INTERNED) as usize])? } else { ids.word(x) };
            pt.word[k] = w;
            pt.term[k] = var_term(k, w);
            pt.sum = pt.sum.wrapping_add(pt.term[k]);
        }
        Ok(())
    }
    fn values(&self, row: &[crate::hashcons::Id]) -> Vec<Value> {
        use crate::hashcons::NOT_INTERNED;
        crate::hashcons::with_ids(|ids| row.iter().map(|&x| if x >= NOT_INTERNED { self.opaque[(x - NOT_INTERNED) as usize].clone() } else { ids.value(x) }).collect())
    }
    pub(crate) fn state(&self, i: usize) -> StateRef {
        StateData::new(self.values(self.row(i)))
    }
    /// The values variable `k` has in the states before `n`, each once, but of the integers and
    /// Booleans held in their ids (`hashcons::IMMEDIATE`) only one of each: enough for a `Shape`.
    fn column(&self, k: usize, n: usize) -> Vec<Value> {
        use crate::hashcons::NOT_INTERNED;
        // (a bit by id: the ids of the values of the table are numbers from 0; an immediate id is
        // 2^30 or more, which would make the bits 128 MB)
        let (mut bits, mut other, mut imm) = (Vec::<u64>::new(), vec![], [None; 2]);
        for &x in self.ids[..(n - self.base) * self.nv].iter().skip(k).step_by(self.nv) {
            if x >= NOT_INTERNED {
                other.push(self.opaque[(x - NOT_INTERNED) as usize].clone());
                continue;
            }
            if crate::hashcons::is_immediate(x) {
                imm[crate::hashcons::int_of(x).is_some() as usize].get_or_insert(x);
                continue;
            }
            let w = x as usize / 64;
            if w >= bits.len() {
                bits.resize(w + 1, 0);
            }
            bits[w] |= 1 << (x % 64);
        }
        crate::hashcons::with_ids(|ids| {
            other.extend(imm.iter().flatten().map(|&x| ids.value(x)));
            for (w, &b) in bits.iter().enumerate() {
                let mut b = b;
                while b != 0 {
                    other.push(ids.value((w * 64) as crate::hashcons::Id + b.trailing_zeros()));
                    b &= b - 1;
                }
            }
        });
        other
    }
    /// Does comparing the values of `vars` in states `i` and `j` fail, in their order up to the first
    /// that differs (as v' # v compares them)?
    fn compare_fails(&self, i: usize, j: usize, vars: &[usize]) -> bool {
        use crate::hashcons::NOT_INTERNED;
        let (a, b) = (self.row(i), self.row(j));
        for &k in vars {
            if a[k] != b[k] {
                let value = |x: crate::hashcons::Id| if x >= NOT_INTERNED { self.opaque[(x - NOT_INTERNED) as usize].clone() } else { crate::hashcons::with_ids(|ids| ids.value(x)) };
                return crate::value::val_eq(&value(b[k]), &value(a[k])).is_err();
            }
        }
        false
    }
    /// Makes `st` state `i` (`StateData::refill_with`: for a state nothing else holds on to).
    fn refill(&self, i: usize, st: &StateData) {
        use crate::hashcons::NOT_INTERNED;
        let row = self.row(i);
        crate::hashcons::with_ids(|ids| st.refill_with(|v| v.extend(row.iter().map(|&x| if x >= NOT_INTERNED { self.opaque[(x - NOT_INTERNED) as usize].clone() } else { ids.value(x) }))));
    }
    /// The number of states whose rows were pushed (the released ones included).
    pub(crate) fn count(&self) -> usize {
        self.base + if self.nv == 0 { 0 } else { self.ids.len() / self.nv }
    }
}

/// The recorded state graph: the steps of every expanded state, in the order the search took them,
/// in flat arrays (a vector per state costs more than the steps it holds). States are expanded in the
/// order of their numbers, so the steps of state `i` are those from `start[i]` to `start[i + 1]` (to
/// the end for the state expanded last); a state that is not expanded yet has no steps.
#[derive(Default)]
pub struct Steps {
    start: Vec<usize>,
    to: Vec<u32>,
    act: Vec<u32>,
    /// how many steps are no longer in `to` and `act` (`forget`); `start` counts them
    gone: usize,
    /// the real successor state of each step, as a row of ids (only with VIEW/SYMMETRY + liveness)
    real: Option<IdStore>,
}
impl Steps {
    /// How many states have begun their steps.
    pub(crate) fn begun(&self) -> usize {
        self.start.len()
    }
    /// State `sid` is about to be expanded: the steps pushed from here on are its steps.
    #[inline]
    pub(crate) fn begin(&mut self, sid: usize) {
        assert_eq!(self.start.len(), sid, "the state graph is recorded in the order of the states");
        self.start.push(self.gone + self.to.len());
    }
    /// The steps pushed so far are not read again: only how many each state had is kept (`of`).
    fn forget(&mut self) {
        self.gone += self.to.len();
        self.to.clear();
        self.act.clear();
    }
    #[inline]
    pub(crate) fn push(&mut self, to: u32, act: u32) {
        self.to.push(to);
        self.act.push(act);
    }
    /// (with `keep_real`: once for every step, after `push`)
    #[inline]
    pub(crate) fn push_real(&mut self, t: impl FnOnce() -> StateRef) {
        if let Some(r) = &mut self.real {
            t().with(|v| r.push_values(v));
        }
    }
    /// The real successor state of every step is kept too (`nv` variables).
    pub(crate) fn keep_real(&mut self, nv: usize) {
        self.real = Some(IdStore { nv, ..Default::default() });
    }
    pub(crate) fn keeps_real(&self) -> bool {
        self.real.is_some()
    }
    pub(crate) fn clear(&mut self) {
        self.gone = 0;
        self.start.clear();
        self.to.clear();
        self.act.clear();
        if let Some(r) = &mut self.real {
            *r = IdStore { nv: r.nv, ..Default::default() };
        }
    }
    /// The numbers of the steps of state `i`, among all steps.
    #[inline]
    pub fn of(&self, i: usize) -> std::ops::Range<usize> {
        let start = |i: usize| self.start.get(i).copied().unwrap_or(self.gone + self.to.len());
        start(i)..start(i + 1)
    }
    /// Where the steps of state `i` are in `to` and `act`.
    #[inline]
    fn held(&self, i: usize) -> std::ops::Range<usize> {
        let steps = self.of(i);
        assert!(steps.start >= self.gone, "the steps of a state that were not kept");
        steps.start - self.gone..steps.end - self.gone
    }
    /// The states the steps of state `i` lead to, and the actions they are steps of.
    #[inline]
    pub fn to(&self, i: usize) -> &[u32] {
        &self.to[self.held(i)]
    }
    #[inline]
    pub fn act(&self, i: usize) -> &[u32] {
        &self.act[self.held(i)]
    }
    /// The real successor state of step `j` (a position in `of`), when those are kept.
    pub(crate) fn real(&self, j: usize) -> Option<StateRef> {
        self.real.as_ref().map(|r| r.state(j))
    }
}

pub struct Checker<'a> {
    pub model: &'a Model,
    pub ev: &'static Evaluator,
    pub opts: CheckOptions,
    pub states: States,
    pub(crate) origins: Origins,
    /// The id of the first state of each level (level 1: the initial states). States are numbered level
    /// by level, so this gives every state's level (`level_of`) without a number per state.
    pub(crate) level_first: Vec<u32>,
    /// the recorded graph (if record_graph)
    pub steps: Steps,
    pub inits: Vec<u32>,
    pub(crate) fps: FpSet,
    pub generated: u64,
    pub init_generated: u64,
    pub init_distinct: u64,
    /// `-coverage`: the counts per action and initial predicate; None without it
    pub(crate) cover: Option<Box<Tally>>,
    pub(crate) cont: crate::continuation::Continuation,
    pub head: usize,
    pub depth: u32,
    nvars: usize,
    symmetry: Option<RefCell<Symmetry>>,
    pub(crate) outdeg: Vec<u64>,
    pub(crate) cur_level: u32,
    /// Also the placeholder in `states` for a state that the parallel search holds in serialized form
    /// only (see `state_at`).
    pub(crate) empty: StateRef,
    /// Index of the first state of the next level (or of the rest of a level the workers paused in, for a
    /// periodic liveness check) while the search may still go parallel; usize::MAX otherwise.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) level_end: usize,
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) t_start: f64,
    /// The temporal formulas that will be checked, with their graph so far, and the number of
    /// expanded states (`head`) at which the next periodic check runs; usize::MAX = never, which is
    /// all a model without temporal properties pays (one comparison per expanded state).
    pub(crate) live: Option<Box<crate::liveness::PreparedLiveness>>,
    pub(crate) live_next: usize,
    /// Nothing reads the recorded graph but the checks of `live`, if any, which have it in a form of their
    /// own: the steps of a state go there when the next state is expanded, and `steps` does not keep them.
    pub(crate) steps_to_live: bool,
    /// Safety-shaped temporal properties, checked as each state is expanded (liveness.rs, `Onfly`); None
    /// when the model has none, which is all other models pay (one test per expanded state).
    pub(crate) onfly: Option<Box<crate::liveness::Onfly>>,
    /// Under a VIEW: the branch whose counterexample TLC could not print during the search, and the
    /// state that was expanded then (liveness.rs, `expanded`); the graphs TLC checks afterwards lack
    /// what that cost them (`Liveness::view_product`).
    pub(crate) onfly_lost: Option<(usize, usize)>,
    /// A temporal formula reads TLCGet("level"): the level is the one TLC has where it evaluates,
    /// so the formulas are checked on the graph TLC builds, as under a VIEW, and every step keeps
    /// the state it leads to (liveness.rs, `Liveness::lvl`).
    pub(crate) live_levels: bool,
    /// Temporal properties whose predicates are evaluated as each state is expanded (liveness.rs,
    /// `LiveBits`): the graph is recorded there with their values, not in `steps`, and the states are
    /// released as in `lean`.
    pub(crate) bits: Option<Box<crate::liveness::LiveBits>>,
    /// A check of temporal properties ended the search: how many states TLC had evaluated the
    /// formulas in by then (all those expanded, `liveness::expanded`), or usize::MAX after a periodic
    /// check, which has looked at all of them (`liveness::model_check` looks again otherwise).
    pub(crate) live_ended: Option<usize>,
    /// what the check of `onfly` found while the parallel search was merging a level
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) live_hit: Option<CheckResult>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) par: Option<Box<crate::par::Par>>,
    /// Successors are kept as rows of a reusable buffer and a state is allocated only when its fingerprint
    /// is new. Possible when nothing but the fingerprint set looks at a generated state: no
    /// ACTION_CONSTRAINT, VIEW, SYMMETRY, action property or recorded graph. Otherwise every successor is
    /// allocated before it is looked up. A CONSTRAINT that gives the same every time in the same state
    /// is no obstacle: a state outside it is never put in the set, so a successor found in the set is
    /// inside it, and only one that may be new is built and has the constraint evaluated.
    flat: bool,
    /// the action `successors_with` is evaluating, or evaluated last
    act_now: Cell<u32>,
    /// an action of the state `successors_with` expanded last needed the state's values, or was found
    /// disabled by a test on them (`Plans::disabled`)
    vals_needed: Cell<bool>,
    /// the buffer `successors_with` assigned the successors of the last state in, for the next one
    nxt_spare: Cell<Option<StateRef>>,
    /// the compiled actions and invariants (see compile.rs); None with EVERYSTATE_EVAL=tree
    plans: Option<crate::compile::Plans>,
    /// Flat and one worker: states are kept as rows of value ids (`IdStore`), successors are found as
    /// rows of ids, and a state is rebuilt as values only to be expanded or checked. `states` then holds
    /// the placeholder `empty` for every state.
    idmode: bool,
    pub(crate) store: IdStore,
    /// The states of a recorded graph are all kept, and read again by the temporal properties and
    /// `-dump`: as rows of value ids in `store` too, though the search runs on values. (A state kept as
    /// values takes several times the memory, and one the parallel search found shares no value with
    /// any other.) The rows are those of the first `store.count()` states, for which `states` holds
    /// the placeholder `empty`: all states while one thread searches, and those the parallel search
    /// has handed over (`Par::to_rows`).
    pub(crate) rows: bool,
    /// The state store, when the states are not kept in memory (`CheckOptions::store`). `states` then
    /// holds the placeholder `empty` for every state, as in `idmode`: a new state goes to the store as
    /// bytes, and is read back to be expanded (`Stored::next`) or looked at (`state_at`). Nothing may
    /// keep every state alive then, so the search runs on values, values are not interned, and the
    /// step cache, whose keys are ids of interned values, is off.
    pub(crate) ext: Option<Box<crate::store::Stored>>,
    /// A state is not kept once it has been expanded (`search` decides). A safety check reads such a
    /// state again only to print a counterexample, and `rebuild_trace` gets it back by taking the steps
    /// of the trace again. `state_at` gives the placeholder `empty` for a state that was released.
    pub(crate) lean: bool,
    /// The search on ids: one per action property, None for one that is evaluated on every step.
    step_memo: std::cell::RefCell<Vec<Option<crate::stepmemo::StepMemo>>>,
    /// The search on ids: for every invariant its conjuncts (`stepmemo::conjuncts`), None for one that
    /// is evaluated on every new state; and whether the invariant has to be evaluated on the state
    /// last asked about (`invariants_known`).
    inv_memo: std::cell::RefCell<Vec<Vec<Option<crate::stepmemo::StepMemo>>>>,
    inv_need: std::cell::RefCell<Vec<bool>>,
    /// the address of each conjunct of `inv_memo` in no context, else 0
    inv_nodes: std::cell::RefCell<Vec<Vec<usize>>>,
    /// The search on ids: for every state constraint the memos of its conjuncts as for an invariant,
    /// and one of the value combinations for which the whole constraint was found false
    /// (`constraints_known`).
    con_memo: std::cell::RefCell<(Vec<Vec<Option<crate::stepmemo::StepMemo>>>, Vec<Option<crate::stepmemo::StepMemo>>)>,
    /// Whether asking those memos pays: states asked about and known in the current window, states not
    /// to ask about, and how many that will be after another window that did not pay; `con_asked`: the
    /// memos were asked about the state last given to `constraints_known`.
    con_pay: std::cell::Cell<(u32, u32, u64, u64)>,
    con_asked: std::cell::Cell<bool>,
    /// A model that uses `Trace`: every state the search has numbered, with its parent, where the
    /// evaluator can read them (`Evaluator::trace`). Such a model keeps its states and is searched by
    /// one worker, on values: `Trace` may be asked for in any state, and its value is the order of
    /// the search.
    tlog: Option<Rc<TraceLog>>,
    /// anabasis: maps `Model::invariants[i]` by name to its slot in `opts.watch`, if watched.
    watch_slots: Vec<Option<usize>>,
}

pub const NO_PARENT: u32 = u32::MAX;

/// Everything of a model but its actions that is evaluated on the states of the search.
fn preds_of(m: &Model) -> Vec<&Pred> {
    m.inits.iter().chain(&m.invariants).chain(&m.implied_inits).chain(&m.implied_actions).chain(&m.constraints).chain(&m.action_constraints).chain(&m.fairness).chain(&m.live_props).chain(&m.view).collect()
}

/// The state store could not take a state: the search stops with what the provider said.
#[cold]
fn store_failed(e: String) -> R<()> {
    Err(Box::new(Fail::Check { status: "error", message: format!("The state store failed: {}", e) }))
}

impl<'a> Checker<'a> {
    pub fn new(model: &'a Model, mut opts: CheckOptions) -> Checker<'a> {
        let cover = opts.coverage.then(|| Box::new(Tally { generated: vec![0; model.actions.len()], found_again: vec![0; model.actions.len()], ..Default::default() }));
        let ev = model.ev;
        let ext = opts.store.take().map(|p| Box::new(crate::store::Stored::new(p, model.vars.len())));
        let opts_record = opts.record_graph;
        crate::hashcons::reset();
        ev.stats.active.set(true);
        ev.stats.check_deadlock.set(opts.check_deadlock);
        {
            // TLCGet("spec"): the structure of TLC's record, without coverage statistics (built on demand)
            type Item = (String, Loc, String);
            let root = model.root_name.clone();
            let preds = |ps: &[Pred]| -> Vec<Item> { ps.iter().map(|p| (p.name.clone(), p.e.loc, p.e.module_str().unwrap_or_else(|| root.clone()))).collect() };
            let cats: Vec<Vec<Item>> = vec![
                preds(&model.inits),
                model.actions.iter().map(|a| (a.name.clone(), a.loc, a.module.clone())).collect(),
                preds(&model.invariants),
                preds(&model.implied_inits),
                preds(&model.implied_actions),
                preds(&model.live_props),
                preds(&model.fairness),
                preds(&model.constraints),
                preds(&model.action_constraints),
                model.vars.iter().map(|v| (v.name.to_string(), [0; 4], v.module.to_string())).collect(),
            ];
            *ev.spec_info.borrow_mut() = Some(Box::new(move || {
                use crate::stdlib::js_names;
                let mut sets = vec![];
                for c in &cats {
                    let mut items = vec![];
                    for (nm, loc, module) in c {
                        let inner = make_record(
                            &js_names(&["beginLine", "beginColumn", "endLine", "endColumn", "module"]),
                            vec![Value::Int(loc[0] as i64), Value::Int(loc[1] as i64), Value::Int(loc[2] as i64), Value::Int(loc[3] as i64), Value::Str(str_id(module))],
                        );
                        items.push(make_record(&js_names(&["name", "location"]), vec![Value::Str(str_id(nm)), inner]));
                    }
                    sets.push(mk_set(items)?);
                }
                Ok(make_record(&js_names(&["inits", "actions", "invariants", "impliedinits", "impliedactions", "impliedtemporals", "temporals", "constraints", "actionconstraints", "variables"]), sets))
            }));
        }
        let empty = StateData::blank(0);
        let watch_slots = match &opts.watch {
            Some(w) => model.invariants.iter().map(|p| w.slot_of_name(&p.name)).collect(),
            None => Vec::new(),
        };
        Checker {
            model,
            ev,
            opts,
            states: States::new(empty.clone()),
            origins: Origins::default(),
            level_first: vec![],
            steps: Steps::default(),
            inits: vec![],
            fps: FpSet::new(),
            generated: 0,
            init_generated: 0,
            init_distinct: 0,
            cover,
            cont: Default::default(),
            head: 0,
            depth: 0,
            nvars: model.vars.len(),
            symmetry: model.symmetry.as_deref().map(|perms| RefCell::new(Symmetry::new(perms))),
            outdeg: vec![],
            cur_level: 0,
            empty,
            plans: if crate::compile::enabled() { Some(crate::compile::compile(model, ext.is_none())) } else { None },
            act_now: Cell::new(0),
            vals_needed: Cell::new(false),
            nxt_spare: Cell::new(None),
            flat: !opts_record && model.constraints.iter().all(|c| crate::compile::same_again_in(c.e, &c.ctx)) && model.action_constraints.is_empty() && model.view.is_none() && model.symmetry.is_none(),
            idmode: false,
            store: IdStore { nv: model.vars.len(), ..Default::default() },
            rows: false,
            ext,
            lean: false,
            step_memo: Default::default(),
            inv_memo: Default::default(),
            inv_need: Default::default(),
            inv_nodes: Default::default(),
            con_memo: Default::default(),
            con_pay: Default::default(),
            con_asked: Default::default(),
            tlog: {
                let preds = preds_of(model);
                (preds.iter().any(|p| crate::compile::reads_trace(p.e, &p.ctx)) || model.actions.iter().any(|a| crate::compile::reads_trace(a.e, &a.ctx))).then(Default::default)
            },
            level_end: usize::MAX,
            t_start: 0.0,
            live: None,
            live_next: usize::MAX,
            steps_to_live: false,
            onfly: None,
            onfly_lost: None,
            live_levels: false,
            bits: None,
            live_hit: None,
            live_ended: None,
            #[cfg(not(target_arch = "wasm32"))]
            par: None,
            watch_slots,
        }
    }

    #[inline]
    fn watch_slot(&self, i: usize) -> Option<usize> {
        self.watch_slots.get(i).copied().flatten()
    }

    #[inline]
    fn watch_skips(&self, i: usize) -> bool {
        match (self.opts.watch.as_deref(), self.watch_slot(i)) {
            (Some(w), Some(slot)) => w.is_slot_skipped(slot),
            _ => false,
        }
    }

    #[inline]
    pub(crate) fn is_watched(&self, i: usize) -> bool {
        self.watch_slot(i).is_some()
    }

    /// State `i`. The states found by the parallel search are kept serialized and rebuilt on demand.
    pub fn state_at(&self, i: usize) -> StateRef {
        if self.idmode {
            return if i < self.store.gone { self.empty.clone() } else { self.store.state(i) };
        }
        if let Some(st) = &self.ext {
            return st.get(i).unwrap_or_else(|e| crate::store::fatal(&e));
        }
        if i < self.store.count() {
            // (`rows`: a state of the recorded graph)
            return self.store.state(i);
        }
        let s = &self.states[i];
        #[cfg(not(target_arch = "wasm32"))]
        if Rc::ptr_eq(s, &self.empty) {
            if let Some(t) = self.par.as_ref().and_then(|p| p.load(i, self.nvars)) {
                return t;
            }
        }
        s.clone()
    }

    /// `IdStore::column` for the recorded graph; None when its rows are not all kept.
    pub(crate) fn column(&self, k: usize, n: usize) -> Option<Vec<Value>> {
        if self.idmode || self.ext.is_some() || n > self.store.count() || self.store.base > 0 || self.store.nv == 0 {
            return None;
        }
        Some(self.store.column(k, n))
    }
    /// `IdStore::compare_fails` for two states of the recorded graph; None when their rows are not kept.
    pub(crate) fn compare_fails(&self, i: usize, j: usize, vars: &[usize]) -> Option<bool> {
        if self.idmode || self.ext.is_some() || i.max(j) >= self.store.count() || i.min(j) < self.store.base {
            return None;
        }
        Some(self.store.compare_fails(i, j, vars))
    }
    /// State `i` is a row of the recorded graph: `state_at` builds a new state for it.
    pub(crate) fn is_row(&self, i: usize) -> bool {
        !self.idmode && self.ext.is_none() && i < self.store.count()
    }
    /// `state_at(i)` in `st`, a state that nothing but the evaluator still holds, when state `i` is kept as
    /// a row of the recorded graph: no state is allocated. False when it is not (`st` is as it was).
    pub(crate) fn state_into(&self, i: usize, st: &StateData) -> bool {
        if !self.is_row(i) {
            return false;
        }
        self.store.refill(i, st);
        true
    }

    /// anabasis: the result of a run that `Host::cancelled` stops here, with the counts it reached.
    fn stopped(&self) -> Option<CheckResult> {
        if !crate::eval::cancel_enabled() {
            return None;
        }
        self.sync_stats();
        let stop = self.ev.host.borrow().cancelled();
        stop.then(|| self.result("cancelled"))
    }
    pub(crate) fn sync_stats(&self) {
        let st = &self.ev.stats;
        st.level.set(self.cur_level as i64);
        st.distinct.set(self.states.len() as i64);
        st.generated.set(self.generated as i64);
        st.queue.set(self.states.len() as i64 - self.head as i64);
        st.diameter.set(self.depth as i64);
    }
    pub(crate) fn set_level(&mut self, l: u32) {
        self.cur_level = l;
        self.ev.stats.level.set(l as i64);
    }
    /// The model uses `Trace` (see `tlog`).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn reads_trace(&self) -> bool {
        self.tlog.is_some()
    }
    /// A new state has its number: `Trace` may be asked for in it.
    #[inline]
    fn log_state(&self, parent: u32, s: &StateRef) {
        if let Some(log) = &self.tlog {
            log.push(parent, s);
        }
    }
    /// What is evaluated next is evaluated in `s`, which is state `id`, or in a successor of it:
    /// `Trace` is the behaviour by which the search reached state `id`.
    #[inline]
    pub(crate) fn trace_here(&self, id: usize, s: &StateRef) {
        if let Some(log) = &self.tlog {
            self.ev.trace_at.replace(TraceAt::At { log: log.clone(), id: id as u32, here: s.clone() });
        }
    }

    /// The values that identify a state: the VIEW value, or all variables, of its least image under SYMMETRY.
    pub fn fingerprint_input(&self, s: &StateRef) -> R<Vec<Value>> {
        let m = self.model;
        let canon = match &self.symmetry {
            Some(sym) => sym.borrow_mut().least_image(&s.snapshot(self.nvars), m.view.is_some())?,
            None => None,
        };
        if let Some(view) = &m.view {
            let t = match canon {
                Some(c) => StateData::new(c),
                None => s.clone(),
            };
            self.ev.set_state(&t, None);
            self.ev.init_mode.set(false);
            return Ok(vec![self.ev.eval(view.e, &view.ctx).map_err(not_in_fcn)?]);
        }
        Ok(match canon {
            Some(c) => c,
            None => s.snapshot(self.nvars),
        })
    }

    pub fn fingerprint(&self, s: &StateRef) -> R<u64> {
        let sum = match (&self.model.view, &self.symmetry) {
            (Some(_), _) => fp_sum(&self.fingerprint_input(s)?)?,
            (None, Some(sym)) => s.with(|vals| sym.borrow_mut().orbit_sum(&vals[..self.nvars]))?,
            (None, None) => s.with(|vals| fp_sum(&vals[..self.nvars]))?,
        };
        Ok(fp_finish(sum))
    }

    /// Successors can be kept as rows and looked up before a state is built for them (see `flat`).
    /// (With action properties every step is still looked at, also one to a known state:
    /// `step_holds_ids` on rows of ids, `step_holds` on rows of values.)
    /// (The workers of the parallel search evaluate the constraints on a successor that may be new, which
    /// `flat` allows only where they give the same every time.)
    pub(crate) fn is_flat(&self) -> bool {
        self.flat
    }
    /// EVERYSTATE_EVAL_STATS: what the compiled evaluator and the step cache of this checker did.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn eval_report(&self) -> Option<String> {
        self.plans.as_ref().filter(|_| std::env::var_os("EVERYSTATE_EVAL_STATS").is_some()).map(|p| {
            let mut out = p.report();
            for (p, m) in self.model.implied_actions.iter().zip(self.step_memo.borrow().iter()) {
                out += &format!("action property {}: {}\n", p.name, m.as_ref().map_or("evaluated on every step".into(), |m| m.report()));
            }
            for (p, parts) in self.model.invariants.iter().zip(self.inv_memo.borrow().iter()) {
                for (k, m) in parts.iter().enumerate() {
                    out += &format!("invariant {}, conjunct {}: {}\n", p.name, k + 1, m.as_ref().map_or("evaluated on every new state".into(), |m| m.report_state()));
                }
            }
            let con = self.con_memo.borrow();
            for ((p, parts), no) in self.model.constraints.iter().zip(con.0.iter()).zip(con.1.iter()) {
                for (k, m) in parts.iter().enumerate() {
                    out += &format!("constraint {}, conjunct {}: {}\n", p.name, k + 1, m.as_ref().map_or("evaluated on every new state".into(), |m| m.report_state()));
                }
                out += &format!("constraint {}, false: {}\n", p.name, no.as_ref().map_or("evaluated on every new state".into(), |m| m.report_state()));
            }
            out
        })
    }
    /// See `Plans::verdicts` and `Plans::adopt`.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn verdicts(&self) -> Vec<crate::compile::Verdict> {
        self.plans.as_ref().map(|p| p.verdicts()).unwrap_or_default()
    }
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn adopt(&self, vs: &[crate::compile::Verdict]) {
        if let Some(p) = &self.plans {
            p.adopt(vs);
        }
    }
    /// See `Plans::spare`.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn spare(&self, on: bool) {
        if let Some(p) = &self.plans {
            p.spare(on);
        }
    }
    /// The step cache is on: successors can be found as rows of ids (`successors_ids`).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn caching(&self) -> bool {
        self.plans.as_ref().is_some_and(|p| p.caching())
    }
    /// The terms of `s`, for `row_fingerprint`. (The state was fingerprinted when it was found: the words
    /// of its values are cached.)
    pub(crate) fn parent_terms(&self, s: &StateRef, pt: &mut ParentTerms) -> R<()> {
        let nv = self.nvars;
        pt.term.resize(nv, 0);
        pt.word.resize(nv, 0);
        pt.sum = 0;
        s.with(|pv| {
            for k in 0..nv {
                pt.word[k] = value_word(&pv[k])?;
                pt.term[k] = var_term(k, pt.word[k]);
                pt.sum = pt.sum.wrapping_add(pt.term[k]);
            }
            Ok(())
        })
    }
    /// `parent_terms` of the state whose variables have the ids `cur` (all interned).
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn id_terms(&self, cur: &[crate::hashcons::Id], pt: &mut ParentTerms) -> R<()> {
        let nv = self.nvars;
        pt.term.resize(nv, 0);
        pt.word.resize(nv, 0);
        pt.sum = 0;
        let ids = crate::hashcons::Local::get();
        for k in 0..nv {
            debug_assert!(cur[k] < crate::hashcons::NOT_INTERNED);
            pt.word[k] = ids.word(cur[k]);
            pt.term[k] = var_term(k, pt.word[k]);
            pt.sum = pt.sum.wrapping_add(pt.term[k]);
        }
        Ok(())
    }
    /// The row of a successor that `successors_ids` noted as a recipe (see `compile::cached_rows`), into
    /// `row`; false when its changes do not apply after all.
    pub(crate) fn build_recipe(&self, r: &crate::stepcache::Recipe, cur: &[crate::hashcons::Id], row: &mut Vec<crate::hashcons::Id>) -> bool {
        self.plans.as_ref().is_some_and(|p| p.build_recipe(self.ev, r, cur, self.nvars, row))
    }
    /// The fingerprint of a successor of `s` given as a row of variables (no VIEW, no SYMMETRY): the
    /// fingerprint of `s` with the terms of the changed variables replaced. Equal to `fingerprint` of the
    /// state with these variables.
    #[inline]
    pub(crate) fn row_fingerprint(&self, s: &StateRef, pt: &ParentTerms, row: &[Value]) -> R<u64> {
        s.with(|pv| {
            let mut sum = pt.sum;
            for k in 0..self.nvars {
                if !same_value(&row[k], &pv[k]) {
                    sum = sum.wrapping_sub(pt.term[k]).wrapping_add(var_term(k, value_word(&row[k])?));
                }
            }
            Ok(fp_finish(sum))
        })
    }

    /// The fingerprints of the successor rows of `s` (whose ids are `cur`), as `row_fingerprint` computes
    /// them from values: a changed variable is one whose id differs. None where a value has no word (the
    /// error is reported when the successor is fingerprinted from its values).
    pub(crate) fn id_fingerprints(&self, s: &StateRef, cur: &[crate::hashcons::Id], pt: &ParentTerms, rows: &crate::stepcache::Rows, out: &mut Vec<Option<u64>>) {
        use crate::hashcons::NOT_INTERNED;
        let nv = self.nvars;
        out.clear();
        crate::hashcons::with_words(|ids| {
            s.with(|pv| {
                for ri in 0..rows.len() {
                    if rows.meta.found[ri].fp != 0 {
                        out.push(Some(rows.meta.found[ri].fp));
                        continue;
                    }
                    let row = rows.row(ri, nv).expect("a successor without a fingerprint has a row");
                    let mut sum = pt.sum;
                    let mut ok = true;
                    for k in 0..nv {
                        let x = row[k];
                        if x == cur[k] && x < NOT_INTERNED {
                            continue;
                        }
                        let w = if x < NOT_INTERNED {
                            ids.word(x)
                        } else {
                            let v = &rows.opaque[(x - NOT_INTERNED) as usize];
                            if same_value(v, &pv[k]) {
                                continue;
                            }
                            match value_word(v) {
                                Ok(w) => w,
                                Err(_) => {
                                    ok = false;
                                    break;
                                }
                            }
                        };
                        sum = sum.wrapping_sub(pt.term[k]).wrapping_add(var_term(k, w));
                    }
                    out.push(if ok { Some(fp_finish(sum)) } else { None });
                }
            })
        });
    }

    pub fn result(&self, status: &'static str) -> CheckResult {
        CheckResult {
            status,
            name: None,
            violated: vec![],
            message: None,
            trace: None,
            loop_to: None,
            loop_action: None,
            live_branches: 0,
            finite: false,
            continued: false,
            also: None,
            call_stack: None,
            stack_first: false,
            unfingerprinted: None,
            code: None,
            exit: None,
            exception: None,
            redo: None,
            generated: self.generated,
            distinct: self.states.len() as u64,
            queue: (self.states.len() - self.head.min(self.states.len())) as u64,
            depth: self.depth,
            init_generated: self.init_generated,
            init_distinct: self.init_distinct,
            print_summary: true,
            outdegree: self.outdegree(),
        }
    }
    pub fn error(&self, message: String, trace: Option<Vec<TraceStep>>) -> CheckResult {
        let mut r = self.result("error");
        r.message = Some(message);
        r.trace = trace;
        r
    }
    /// The result for the step from state `sid` to `t` by action `ai`, which violates `p`. With
    /// `-continue` it has no counts and its trace is that step alone, for `go_on` to complete.
    pub(crate) fn violation(&self, status: &'static str, p: &Pred, sid: usize, t: &StateRef, ai: usize, id: i64) -> CheckResult {
        let name = Some(p.name.clone());
        if self.opts.continuation {
            return CheckResult { status, name, trace: Some(vec![TraceStep { state: t.clone(), action: Some(ai), id }]), continued: true, ..Default::default() };
        }
        CheckResult { name, trace: Some(self.trace_plus(sid, t, ai, id)), ..self.result(status) }
    }
    /// The result when the steps to a violation could not be taken again.
    pub(crate) fn not_rebuilt(&self, e: &Fail) -> CheckResult {
        self.error(format!("The counterexample could not be rebuilt.\n{}", self.describe_err(e, false)), None)
    }
    /// The result for an evaluation that failed while state `sid` was expanded: in an action, a
    /// constraint or the VIEW (ModelChecker.doNextFailed). `named`: the message, its code and its exit
    /// status when TLC says what it was evaluating (an invariant, an action property).
    ///
    /// TLC's exit status is that of the last error code it has, and it expands the state once more
    /// to find the expressions that failed (`second_pass`), which usually ends with another code:
    ///   - a stack overflow is reported as it is, without a second pass (255);
    ///   - an exception of the second pass that is the error of a module's operator has that error's
    ///     code: 14 for an Assert that fails, 255 for every other one;
    ///   - any other exception of the second pass is "the nested expressions" (75);
    ///   - a second pass that meets no error leaves the code of the first report: that of `named`,
    ///     and without it 14 for an Assert and 255 for anything else.
    fn failed(&self, e: &Fail, named: Option<(String, u32, i32)>, trace: Vec<TraceStep>, sid: usize) -> CheckResult {
        let kind = match e {
            Fail::Tla(t) => t.kind,
            _ => "",
        };
        if kind == "stack" || kind == "deep" {
            // (TLC's worker does not know which successor it was looking at)
            let mut r = self.error(self.describe_err(e, true), Some(self.trace_to(sid)));
            r.exit = Some(255);
            return r;
        }
        if !matches!(e, Fail::Tla(_)) {
            return self.error(self.describe_err(e, true), Some(trace));
        }
        let mut r = match named {
            Some((text, code, quiet)) => {
                let mut r = self.error(text, Some(trace));
                r.code = Some(code);
                r.redo = Some((sid, quiet));
                r
            }
            None => {
                let mut r = self.error(self.describe_err(e, true), Some(trace));
                r.redo = Some((sid, Self::first_exit(e)));
                r
            }
        };
        if r.code.is_none() && (kind == "module" || kind == "assert") {
            // (TLC prints the error of a module's operator as it is, under the error's own code)
            r.code = Some(if kind == "assert" { 2132 } else { 1000 });
        }
        r.exception = exception_of(e);
        r
    }
    /// The result for a predicate of a temporal formula that cannot be evaluated: TLC evaluates it when
    /// it has expanded state `s` (Worker.doNextCheckLiveness) or found the initial state `s` (`init`),
    /// and stops there, with the states it has by then. Without `s` it is not known where.
    /// `again`: the states were not kept (`bits`); those found again so far. `reached`: how many states
    /// the steps of the states up to `s` lead to. `stack`: the nested expressions of the evaluation
    /// that failed, which TLC prints first where it has expanded a state (and only there says where).
    pub(crate) fn live_failed(&self, e: &Fail, init: bool, s: Option<usize>, mut again: Option<&mut std::collections::HashMap<u32, StateRef>>, reached: usize, stack: Option<String>) -> CheckResult {
        let Some(s) = s else {
            let mut r = self.error(self.describe_err(e, true), None);
            r.exit = Some(Self::first_exit(e));
            return r;
        };
        let lost = again.is_some();
        let mut state = |i: usize| -> R<StateRef> {
            match &mut again {
                Some(memo) => self.state_again(i, memo),
                None => Ok(self.state_at(i)),
            }
        };
        let rebuilt = |e: Box<Fail>| self.not_rebuilt(&e);
        if init {
            // (TLC goes through the initial states once more, and has them all in the end)
            let first = match state(s) {
                Ok(first) => first,
                Err(e) => return rebuilt(e),
            };
            let mut r = self.error(self.describe_err(e, false), Some(vec![TraceStep { state: first, action: None, id: -1 }]));
            r.exit = Some(255);
            r.generated = self.init_generated;
            r.distinct = self.init_distinct;
            r.queue = self.init_distinct;
            r.depth = 1;
            return r;
        }
        let mut trace = self.trace_to(s);
        for t in trace.iter_mut().filter(|t| Rc::ptr_eq(&t.state, &self.empty)) {
            match state(t.id as usize) {
                Ok(found) => t.state = found,
                Err(e) => return rebuilt(e),
            }
        }
        let mut r = self.error(self.describe_err(e, false), Some(trace));
        r.stack_first = stack.is_some();
        r.call_stack = stack;
        if matches!(e, Fail::Tla(t) if t.kind == "module" || t.kind == "assert") {
            r.code = Some(if Self::first_exit(e) == 14 { 2132 } else { 1000 });
        }
        r.exit = Some(Self::first_exit(e));
        // the states found when `s` had been expanded: those its steps and the steps before lead to
        let m = self.model;
        let distinct = reached.max(self.init_distinct as usize);
        let mut generated = self.init_generated + self.steps.of(s).end as u64;
        let constrained = !m.constraints.is_empty() || !m.action_constraints.is_empty();
        if constrained || lost {
            // (a step out of the model is not recorded, and counts as a state generated; without the
            // states the steps are not recorded either, and are taken again to be counted)
            let (mut succs, mut acts) = (vec![], vec![]);
            let mut all = self.init_generated;
            for i in 0..=s {
                succs.clear();
                acts.clear();
                let from = match state(i) {
                    Ok(from) => from,
                    Err(e) => return rebuilt(e),
                };
                if self.successors(&from, &mut succs, &mut acts).is_err() {
                    all = generated;
                    break;
                }
                let extra = self.ev.extra_generated.replace(0);
                all += succs.len() as u64 + if constrained { extra } else { 0 };
            }
            generated = all;
        }
        r.generated = generated;
        r.distinct = distinct as u64;
        r.queue = (distinct - (s + 1).min(distinct)) as u64;
        r.depth = self.level_of(distinct.max(1) - 1);
        r
    }
    /// The exit status of an evaluation error that TLC reports as it is: the Assert of the TLC module
    /// has an exit status of its own.
    pub(crate) fn first_exit(e: &Fail) -> i32 {
        if matches!(e, Fail::Tla(t) if t.kind == "assert") { 14 } else { 255 }
    }
    /// The exit status when TLC's second pass ends with this error (`failed`).
    fn thrown_exit(e: &Fail) -> i32 {
        match e {
            // (TLC_FINGERPRINT_EXCEPTION, whatever the error in the function value)
            Fail::Tla(t) if t.in_fcn => 75,
            Fail::Tla(t) if t.kind == "assert" => 14,
            Fail::Tla(t) if t.kind == "module" => 255,
            _ => 75,
        }
    }
    /// TLC's second pass over the step of an evaluation error (ModelChecker.modelCheckImpl: `doNext`
    /// with a CallStackTool, which records the expressions being evaluated). It takes the successors
    /// of state `sid` again, one action after the other, and does with each what the search does, but
    /// reports nothing: it ends at a violation, and at the first evaluation that fails. What it does
    /// shows all the same. A successor the search had not come to is in TLC's set of fingerprints after
    /// it, and in the queue when nothing was wrong with it; and the exit status is that of the
    /// exception that ended the pass, if one did (`failed`).
    ///
    /// True when it was an action that failed, before the state had any successor: TLC's worker then
    /// takes the state for a deadlock too, which matters to `-coverage` only (`run`).
    fn second_pass(&mut self, r: &mut CheckResult, sid: usize, quiet: i32) -> bool {
        let s = self.state_at(sid);
        let lvl = self.level_of(sid);
        self.set_level(lvl);
        let (mut succs, mut acts) = (vec![], vec![]);
        let found = self.successors(&s, &mut succs, &mut acts);
        self.ev.extra_generated.set(0);
        // (TLC computes all successors by one action before it looks at any: of an action that cannot
        // be evaluated it has none, and of one that leaves a variable undefined all up to that state)
        let whole = match &found {
            Err(e) if !matches!(**e, Fail::Check { .. }) => acts.iter().take_while(|&&a| a < self.act_now.get()).count(),
            _ => acts.len(),
        };
        let mut new: std::collections::HashSet<u64> = Default::default();
        let mut pass: R<bool> = Ok(true);
        let mut looked = 0;
        let mut fresh = vec![];
        for (t, &a) in succs.iter().zip(&acts).take(whole) {
            looked += 1;
            let distinct = r.distinct;
            pass = self.second_look(r, &s, t, lvl, &mut new);
            if r.distinct > distinct {
                fresh.push(a);
            }
            if !matches!(pass, Ok(true)) {
                break;
            }
        }
        if let Some(c) = self.cover.as_deref_mut() {
            c.count(&acts[..looked]);
            for a in fresh {
                c.found_again[a as usize] += 1;
            }
        }
        let stuck = succs.is_empty() && matches!(&found, Err(e) if !matches!(**e, Fail::Check { .. }));
        let thrown = match (&pass, &found) {
            (Err(e), _) => Some(e),
            (Ok(true), Err(e)) if !matches!(**e, Fail::Check { .. }) => Some(e),
            _ => None,
        };
        let (own, more) = match (&pass, &found) {
            (Ok(true), Err(e)) => {
                let act = self.act_now.get();
                self.kl_own(&s, e, act as usize, acts.iter().filter(|&&a| a == act).count())
            }
            _ => (false, 0),
        };
        r.generated += more;
        r.exit = Some(thrown.map_or(quiet, |e| match &**e {
            Fail::Tla(t) if own => Self::thrown_exit(&Fail::Tla(TlaError { in_fcn: false, ..t.clone() })),
            _ => Self::thrown_exit(e),
        }));
        if let (Some(e), false) = (thrown, own) {
            r.unfingerprinted = self.unfingerprinted(e);
        }
        stuck
    }
    /// TLC evaluates the function of an application keep-lazy (Tool's OPCODE_fa): a function constructor
    /// anywhere under it is not built there, and the value it makes has no source (CallStackTool drops
    /// it). What fails when that function is built later is "unable to fingerprint" only when a value that
    /// has a source builds it: a tuple, set or record the step made, as it is fingerprinted, compared or
    /// asked for a member. Built by itself (a variable's value, applied, on the left of `=`) the error is
    /// its own. So for an error in a function value (`in_fcn`) in action `act` from `s`, the actions are
    /// evaluated once more as TLC does (`Evaluator::kl`, `kl_again`), and when the same error comes
    /// unmarked it is the error's own (`.0`). `.1`: the successors TLC's search counted that ours did not
    /// (`known` of that action): it fingerprints a successor as its action gives it, so it counts one that
    /// cannot be fingerprinted. Only on this path: the search pays nothing. Not for an action with an
    /// effect, which would be seen again.
    fn kl_own(&self, s: &StateRef, e: &Fail, act: usize, known: usize) -> (bool, u64) {
        let m = self.model;
        if !matches!(e, Fail::Tla(t) if t.in_fcn) || self.ev.gen.get() || m.actions.iter().any(|a| crate::compile::may_have_effect(a.e)) {
            return (false, 0);
        }
        let same = |r: &R<()>| match (e, r.as_ref().map_err(|x| &**x)) {
            (Fail::Tla(t), Err(Fail::Tla(u))) => u.msg == t.msg && u.loc == t.loc && u.module == t.module && u.kind == t.kind,
            _ => false,
        };
        let (r, at, _) = self.kl_again(s, false);
        let own = at == act && same(&r) && matches!(r.as_ref().map_err(|x| &**x), Err(Fail::Tla(u)) if !u.in_fcn);
        let (r, at, given) = self.kl_again(s, true);
        (own, if at == act && same(&r) { given.saturating_sub(known) as u64 } else { 0 })
    }
    /// The actions from `s` evaluated as TLC does (`kl`), up to the first error: as TLC's search, which
    /// fingerprints each successor as its action gives it (`first`), or as its second pass, which does
    /// once the action has given them all (`Evaluator::kl_built`). A variable's value is fingerprinted as
    /// a value's own unless something else looks at the successor first (constraints, a view, symmetry).
    /// Gives the error, the action it came in and how many successors that action gave.
    fn kl_again(&self, s: &StateRef, first: bool) -> (R<()>, usize, usize) {
        let m = self.model;
        let ev = self.ev;
        let own = m.constraints.is_empty() && m.action_constraints.is_empty() && m.view.is_none() && m.symmetry.is_none();
        let n = self.nvars;
        let extra = ev.extra_generated.get();
        ev.kl.set(1);
        let (mut at, mut given) = (0, 0);
        let r = (|| -> R<()> {
            for (ai, a) in m.actions.iter().enumerate() {
                (at, given) = (ai, 0);
                let nxt = StateData::blank(n);
                ev.set_state(s, Some(&nxt));
                ev.reset_top();
                let mut succs: Vec<Vec<Value>> = vec![];
                ev.enumerate(a.e, &a.ctx, &mut || {
                    if !nxt.all_defined(n) {
                        return Err(Box::new(Fail::Check { status: "incomplete", message: String::new() }));
                    }
                    given += 1;
                    let t = nxt.with(|v| v[..n].to_vec());
                    if first {
                        return t.iter().try_for_each(|v| ev.kl_built(v, own));
                    }
                    succs.push(t);
                    Ok(())
                })?;
                for t in &succs {
                    t.iter().try_for_each(|v| ev.kl_built(v, own))?;
                }
            }
            Ok(())
        })();
        ev.kl.set(0);
        ev.extra_generated.set(extra);
        (r, at, given)
    }
    /// TLC's reason for "TLC was unable to fingerprint", when `e` is an error in a function value.
    fn unfingerprinted(&self, e: &Fail) -> Option<String> {
        matches!(e, Fail::Tla(t) if t.in_fcn).then(|| self.describe_err(e, false))
    }

    /// `second_pass`: the successor `t` of `s`. False at a violation, where the pass ends (not with
    /// `-continue`).
    fn second_look(&mut self, r: &mut CheckResult, s: &StateRef, t: &StateRef, lvl: u32, new: &mut std::collections::HashSet<u64>) -> R<bool> {
        let m = self.model;
        self.set_level(lvl + 1);
        let mut in_model = true;
        for c in &m.constraints {
            if !self.eval_pred(c, t, None)? {
                in_model = false;
                break;
            }
        }
        self.set_level(lvl);
        if in_model {
            for c in &m.action_constraints {
                if !self.eval_pred(c, s, Some(t))? {
                    in_model = false;
                    break;
                }
            }
        }
        self.set_level(lvl + 1);
        // (TLC checks the invariants of a state outside the model, too)
        let mut unseen = true;
        if in_model {
            let fp = self.fingerprint(t)?;
            unseen = !self.fps.contains(fp) && new.insert(fp);
            if unseen {
                r.distinct += 1;
            }
        }
        if unseen {
            match self.broken_invariant(t, None) {
                Some((_, Err(e))) => return Err(e),
                Some(_) if !self.opts.continuation => return Ok(false),
                _ => {}
            }
        }
        self.set_level(lvl);
        for p in &m.implied_actions {
            if !self.eval_pred(p, s, Some(t))? {
                if self.opts.continuation {
                    break;
                }
                return Ok(false);
            }
        }
        if in_model && unseen {
            r.queue += 1;
        }
        Ok(true)
    }

    /// The lines of TLC's coverage report after a search with `CheckOptions::coverage`: the initial
    /// predicates, then the actions in the order of where they are written, an action of TLC once
    /// (`model::Cover`). TLC reports one action per position and leaves out a later one written at
    /// the same position (another operator of the same INSTANCE statement); so does this.
    pub fn coverage(&self) -> Option<Vec<CoverLine>> {
        let c = self.cover.as_deref()?;
        let m = self.model;
        if m.actions.is_empty() {
            return None;
        }
        let mut generated = c.generated.clone();
        let n = ((self.generated.saturating_sub(c.before)) as usize).min(c.last.len());
        for &a in &c.last[..n] {
            generated[a as usize] += 1;
        }
        let mut found = vec![0u64; m.actions.len()];
        for (_, a) in self.origins.iter().filter_map(|o| o.from) {
            found[a] += 1;
        }
        for (n, more) in found.iter_mut().zip(&c.found_again) {
            *n += more;
        }
        let mut lines: Vec<CoverLine> = vec![];
        for (i, label) in m.init_labels.iter().enumerate() {
            let [states, unsat] = c.init.get(i).map_or([0; 2], |x| x.map(|n| n * (1 + c.init_again.get())));
            lines.push(CoverLine { label: label.label(), init: true, distinct: states, generated: states + unsat });
        }
        // the lines of TLC's report, each with the first of our actions that is counted in it
        let mut of_key: std::collections::HashMap<usize, usize> = Default::default();
        let mut groups: Vec<(usize, u64, u64)> = vec![];
        for (i, a) in m.actions.iter().enumerate() {
            let g = *of_key.entry(a.cover.key).or_insert_with(|| {
                groups.push((i, 0, 0));
                groups.len() - 1
            });
            groups[g].1 += found[i];
            groups[g].2 += generated[i];
        }
        // (TLC compares the modules of two positions by when it first met their names)
        let place = |g: &(usize, u64, u64)| {
            let at = &m.actions[g.0].cover.at;
            (at.0 .0, at.1)
        };
        groups.sort_by_key(|g| (place(g), g.0));
        groups.dedup_by_key(|g| place(g));
        for g in &groups {
            lines.push(CoverLine { label: m.actions[g.0].cover.label(), init: false, distinct: g.1, generated: g.2 });
        }
        Some(lines)
    }

    /// For each action of the model, the action of TLC's that it is, or is a part of (`Cover::held`),
    /// numbered in the order of the model's.
    pub(crate) fn tlc_actions(&self) -> Vec<usize> {
        let mut of_key: std::collections::HashMap<usize, usize> = Default::default();
        let mut n = 0;
        let mut of = vec![];
        for a in &self.model.actions {
            let fresh = !a.cover.held || !of_key.contains_key(&a.cover.key);
            of.push(if fresh { n } else { of_key[&a.cover.key] });
            if fresh {
                of_key.insert(a.cover.key, n);
                n += 1;
            }
        }
        of
    }

    /// `successors` for a state the search has expanded (`-coverage`, `-continue`): what the actions
    /// print is not printed again.
    pub(crate) fn successors_again(&self, s: &StateRef, out: &mut Vec<StateRef>, out_act: &mut Vec<u32>) -> R<()> {
        let host = self.ev.host.borrow().clone();
        let host = self.ev.host.replace(Rc::new(crate::host::Quiet(host)));
        let r = self.successors(s, out, out_act);
        self.ev.host.replace(host);
        self.ev.extra_generated.set(0);
        r
    }

    /// `-coverage`: what TLC counts when it generates the states of a behaviour again, to print it or
    /// to hand it to a POSTCONDITION. It enumerates the initial states (`init`: whether it does), and
    /// for each step the successors of the first state by one action after the other, all of them, up
    /// to the action that gives the second state (Tool.getState). It knows the second state by its
    /// fingerprint, and the last one, with `last_known`, by its values.
    fn cover_replay(&mut self, init: bool, steps: &[(StateRef, StateRef)], last_known: bool) {
        let of = self.tlc_actions();
        let mut more = vec![0u64; of.len()];
        let (mut succs, mut acts) = (vec![], vec![]);
        for (j, (s, t)) in steps.iter().enumerate() {
            succs.clear();
            acts.clear();
            // (an action that cannot be evaluated here could not be in the search either)
            let _ = self.successors_again(s, &mut succs, &mut acts);
            let known = last_known && j + 1 == steps.len();
            let fp = self.fingerprint(t).ok();
            let is = |u: &StateRef| match known {
                true => (0..self.nvars).all(|k| matches!(val_eq(&u.get(k), &t.get(k)), Ok(true))),
                false => fp.is_some() && self.fingerprint(u).ok() == fp,
            };
            let upto = succs.iter().zip(&acts).filter(|(u, _)| is(u)).map(|(_, &a)| of[a as usize]).min();
            for &a in &acts {
                if upto.is_none_or(|g| of[a as usize] <= g) {
                    more[a as usize] += 1;
                }
            }
        }
        if let Some(c) = self.cover.as_deref_mut() {
            c.settle(self.generated);
            c.before = self.generated;
            c.init_again.set(c.init_again.get() + init as u64);
            for (n, m) in c.generated.iter_mut().zip(more) {
                *n += m;
            }
        }
    }

    /// `-coverage`: TLC's counts for the behaviour of the violation `r` (`cover_replay`).
    ///  - A step that violates an invariant or an action property, and a deadlock: the behaviour is
    ///    generated to be printed (TLCTrace.printTrace: not when it is the step from an initial state,
    ///    which is only looked up, or an initial state alone), and once more for the postconditions
    ///    (Worker.doPostCondition), whether there are any or not.
    ///  - A temporal counterexample: once, with the step that closes the loop (LiveWorker.printTrace).
    ///  - A successor with a variable left undefined: TLC has counted it for its action. It generates
    ///    the behaviour once, to print it, and that state as the last one: all successors of the
    ///    actions before, and those of its action. (Of that action only the ones up to it are counted
    ///    here, and no part of the same action of TLC's that comes later in the model.)
    ///
    /// An evaluation error has its own way (`second_pass`).
    pub(crate) fn cover_behaviour(&mut self, r: &CheckResult) {
        let (true, Some(tr)) = (self.cover.is_some(), &r.trace) else { return };
        let mut steps: Vec<(StateRef, StateRef)> = tr.windows(2).map(|w| (w[0].state.clone(), w[1].state.clone())).collect();
        match r.status {
            "invariant" | "action-property" if !steps.is_empty() => {
                self.cover_replay(steps.len() > 1, &steps, true);
                self.cover_replay(true, &steps, true);
            }
            "deadlock" => {
                if !steps.is_empty() {
                    self.cover_replay(true, &steps, false);
                }
                self.cover_replay(true, &steps, false);
            }
            "incomplete" => {
                let Some(s) = tr.last().map(|x| x.state.clone()) else { return };
                if !steps.is_empty() {
                    self.cover_replay(true, &steps, false);
                }
                let (mut succs, mut acts) = (vec![], vec![]);
                if self.successors_again(&s, &mut succs, &mut acts).is_err() {
                    // (the one in the search, and the one generated again)
                    acts.extend([self.act_now.get(); 2]);
                }
                if let Some(c) = self.cover.as_deref_mut() {
                    c.count(&acts);
                }
            }
            "liveness" => {
                if let Some(to) = r.loop_to.filter(|&to| to >= 0 && (to as usize) + 1 < tr.len()) {
                    steps.push((tr[tr.len() - 1].state.clone(), tr[to as usize].state.clone()));
                }
                self.cover_replay(true, &steps, false);
            }
            _ => {}
        }
    }

    fn outdegree(&self) -> Option<Outdegree> {
        // (`outdeg[d]`: how many states have `d` new successors; the figures are those of the sorted list)
        let n: u64 = self.outdeg.iter().sum();
        if n == 0 {
            return None;
        }
        let sum: u64 = self.outdeg.iter().enumerate().map(|(d, c)| d as u64 * c).sum();
        let avg = (sum as f64 / n as f64 + 0.5).floor() as u32;
        let p = ((n as f64 * 0.95).ceil() as u64).saturating_sub(1).min(n - 1);
        let (mut seen, mut p95) = (0u64, 0u32);
        for (d, c) in self.outdeg.iter().enumerate() {
            seen += c;
            if seen > p {
                p95 = d as u32;
                break;
            }
        }
        let min = self.outdeg.iter().position(|c| *c > 0).unwrap_or(0) as u32;
        Some(Outdegree { min, avg, p95, max: self.outdeg.len() as u32 - 1 })
    }
    /// A state has been expanded and has `d` new successors.
    #[inline]
    pub(crate) fn note_outdeg(&mut self, d: u32) {
        if self.outdeg.len() <= d as usize {
            self.outdeg.resize(d as usize + 1, 0);
        }
        self.outdeg[d as usize] += 1;
    }
    /// The state just appended is of level `lvl` (only the first state of a level is noted), was found
    /// `from` a state by an action (None: an initial state) and has fingerprint `fp`.
    #[inline]
    pub(crate) fn note_state(&mut self, lvl: u32, from: Option<(usize, usize)>, fp: u64) {
        debug_assert!(lvl as usize <= self.level_first.len() + 1);
        if lvl as usize > self.level_first.len() {
            self.level_first.push(self.states.len() as u32 - 1);
        }
        // (`-continue` with workers: `steps_again` knows the new states by it, released or not)
        let keep_fp = self.lean || self.opts.continuation && self.opts.par.is_some();
        self.origins.push(Origin { from, fp: keep_fp.then_some(fp) });
    }
    /// The id the fingerprint set is given for the state about to be appended: none when nothing
    /// will ask the set for it.
    #[inline]
    pub(crate) fn set_id(&self) -> u32 {
        if self.set_ids() { self.states.len() as u32 } else { 0 }
    }
    /// Whether the fingerprint set is given ids (`set_id`), and so keeps them (`FpSet::keep_ids`).
    #[inline]
    fn set_ids(&self) -> bool {
        // (a recorded graph names the state every step leads to)
        !self.lean || self.opts.record_graph
    }
    /// State `sid` of the recorded graph is about to be expanded (`Steps::begin`).
    pub(crate) fn begin_steps(&mut self, sid: usize) {
        if self.steps_to_live {
            if let Some(live) = &mut self.live {
                live.add_steps(&self.steps, sid);
            }
            self.steps.forget();
        }
        self.steps.begin(sid);
    }
    /// The level of state `i` (1: an initial state).
    pub fn level_of(&self, i: usize) -> u32 {
        self.level_first.partition_point(|&f| f as usize <= i) as u32
    }

    /// The states on the search's way to state `id`, from it back to an initial state, with the
    /// action that led to each.
    fn way_back(&self, id: usize) -> impl Iterator<Item = (usize, Option<usize>)> + '_ {
        let mut next = Some(id);
        std::iter::from_fn(move || {
            let i = next?;
            let (parent, action) = self.origins.get(i).from.unzip();
            next = parent;
            Some((i, action))
        })
    }
    pub fn trace_to(&self, id: usize) -> Vec<TraceStep> {
        let mut out: Vec<TraceStep> = self.way_back(id).map(|(i, action)| TraceStep { state: self.state_at(i), action, id: i as i64 }).collect();
        out.reverse();
        out
    }
    fn trace_plus(&self, sid: usize, t: &StateRef, a: usize, id: i64) -> Vec<TraceStep> {
        let mut tr = self.trace_to(sid);
        tr.push(TraceStep { state: t.clone(), action: Some(a), id });
        tr
    }

    pub fn eval_pred(&self, p: &Pred, s: &StateRef, t: Option<&StateRef>) -> R<bool> {
        self.eval_pred_at(p.e, &p.ctx, s, t)
    }
    pub fn eval_pred_at(&self, e: N, ctx: &C, s: &StateRef, t: Option<&StateRef>) -> R<bool> {
        let ev = self.ev;
        ev.set_state(s, t);
        ev.reset_top();
        if t.is_some() {
            // a predicate on a step between two complete states
            return ev.with_pair(|| ev.eval_bool(e, ctx));
        }
        ev.eval_bool(e, ctx)
    }

    /// Re-run a failing evaluation while recording the chain of nested expressions being evaluated.
    pub fn nested_expressions(&self, p: &Pred, s: &StateRef, t: Option<&StateRef>) -> String {
        self.nested_at(p.e, &p.ctx, s, t, false)
    }
    /// `nested_expressions` of expression `e`, with `e` itself as the first position (`own`: TLC lists
    /// the predicate of a temporal formula, not the invariant).
    pub(crate) fn nested_at(&self, e: N, ctx: &C, s: &StateRef, t: Option<&StateRef>, own: bool) -> String {
        let ev = self.ev;
        ev.trace_stack.borrow_mut().clear();
        ev.set_tracing(true);
        let _ = self.eval_pred_at(e, ctx, s, t);
        ev.set_tracing(false);
        let stack = std::mem::take(&mut *ev.trace_stack.borrow_mut());
        let mut lines: Vec<String> = vec![];
        let mut last: Option<N> = None;
        for n in stack {
            if (!own && std::ptr::eq(n, e)) || last.map_or(false, |l| std::ptr::eq(l, n)) || n.loc[0] == 0 || matches!(n.e, E::Num(_) | E::Str(..)) {
                continue;
            }
            last = Some(n);
            lines.push(format!(
                "{}. Line {}, column {} to line {}, column {} in {}",
                lines.len(),
                n.loc[0],
                n.loc[1],
                n.loc[2],
                n.loc[3],
                n.module_str().unwrap_or_else(|| self.model.root_name.clone())
            ));
        }
        if lines.is_empty() { "    The error call stack is empty.\n".to_string() } else { lines.join("\n") + "\n" }
    }

    pub fn check_assumptions(&self) -> Option<CheckResult> {
        let ev = self.ev;
        for a in &self.model.root.assumes {
            if a.axiom {
                continue; // TLC does not evaluate AXIOMs
            }
            ev.set_state(&self.empty, None);
            ev.init_mode.set(false);
            // (a list of one item is the list, as in SANY: from its bullet)
            let loc = match a.e.wraps.first() {
                Some(Wrap::Bullet(_, l)) => *l,
                _ => a.e.loc,
            };
            let at = loc_str(&loc, &a.module.to_string());
            match ev.eval(a.e, &None) {
                Err(e) => {
                    let mut r = match *e {
                        // (TLC has no report of its own for a stack overflow in an assumption)
                        Fail::Tla(t) if t.kind == "stack" || t.kind == "deep" => {
                            let mut r = self.error(self.describe_err(&Fail::Tla(t), true), None);
                            r.exit = Some(255);
                            r.print_summary = false;
                            return Some(r);
                        }
                        Fail::Tla(t) => self.error(format!("Evaluating assumption {} failed.\n{}", at, t.msg), None),
                        _ => self.error(format!("Evaluating assumption {} failed.", at), None),
                    };
                    r.code = Some(2105);
                    r.print_summary = false;
                    return Some(r);
                }
                Ok(Value::Bool(true)) => {}
                Ok(Value::Bool(false)) => {
                    let mut r = self.result("assumption");
                    r.message = Some(format!("Assumption {} is false.", at));
                    r.print_summary = false;
                    return Some(r);
                }
                Ok(_) => {
                    let mut r = self.error(format!("The assumption {} was not a boolean.", at), None);
                    r.print_summary = false;
                    return Some(r);
                }
            }
        }
        None
    }

    pub fn describe_err(&self, e: &Fail, with_loc: bool) -> String {
        match e {
            Fail::Tla(t) => {
                if t.kind == "stack" {
                    return "Stack overflow while evaluating the specification (recursion too deep). Re-run with a larger stack.".into();
                }
                let mut m = t.msg.clone();
                if with_loc {
                    if let Some(l) = t.loc {
                        // (a message that ends with this place, as those in TLC's words do, has said where)
                        let at = crate::model::loc_str(&l, t.module.as_deref().unwrap_or("?"));
                        if l[0] > 0 && !m.ends_with(&at) {
                            m += &format!("\n(evaluating the expression at {})", at);
                        }
                    }
                }
                m
            }
            Fail::Found => "internal error: unexpected control flow".into(),
            Fail::Check { message, .. } => message.clone(),
        }
    }

    pub fn missing(&self, s: &StateData) -> Vec<String> {
        let mut v: Vec<String> = self.model.vars.iter().enumerate().filter(|(j, _)| s.is_undef(*j)).map(|(_, d)| d.name.to_string()).collect();
        v.sort();
        v
    }

    /// Calls `each` with every state satisfying the initial predicate, in enumeration order (duplicates
    /// included), as soon as it is found. `each` may evaluate other predicates on other states; an error
    /// from it ends the enumeration.
    ///
    /// With `tally` (`-coverage`) it counts, per initial predicate, what TLC counts: a state for the
    /// predicate in which its last variable got a value (`done`), and for that one too a complete state
    /// that a later conjunct does not hold for (`Evaluator::init_unsat`).
    fn each_init(ev: &Evaluator, model: &Model, nvars: usize, plans: Option<&crate::compile::InitPlans>, tally: Option<&RefCell<Vec<[u64; 2]>>>, each: &mut dyn FnMut(StateRef) -> R<()>) -> R<()> {
        Self::each_init_of(ev, model, nvars, plans, None, tally, each)
    }
    /// `each_init` with `leaves`: only the leaves it takes are gone on with (see `Leaves`).
    pub(crate) fn each_init_of(ev: &Evaluator, model: &Model, nvars: usize, plans: Option<&crate::compile::InitPlans>, leaves: Option<&Leaves>, tally: Option<&RefCell<Vec<[u64; 2]>>>, each: &mut dyn FnMut(StateRef) -> R<()>) -> R<()> {
        let buf = StateData::blank(nvars);
        ev.set_state(&buf, None);
        ev.init_mode.set(true);
        ev.prime_depth.set(0);
        ev.n_assigned.set(0);
        ev.init_unsat.set(0);
        ev.init_held.borrow_mut().clear();
        let en = InitEnum { ev, model, nvars, plans: plans.filter(|p| p.has_inits()), leaves, buf: &buf, tally, parts: RefCell::default(), given: RefCell::default(), invs: Default::default() };
        let r = en.go(0, None, each);
        ev.init_mode.set(false);
        ev.init_sets.borrow_mut().clear();
        r
    }

    /// The plans of the parts of the initial predicate.
    fn init_plans(&self) -> Option<&crate::compile::InitPlans> {
        self.plans.as_ref().map(|p| &*p.inits)
    }

    /// `each_init` that goes on with the leaves `leaves` takes only.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn each_init_leaves(&self, leaves: &Leaves, each: &mut dyn FnMut(StateRef) -> R<()>) -> R<()> {
        Self::each_init_of(self.ev, self.model, self.nvars, self.init_plans(), Some(leaves), None, each)
    }

    /// All states satisfying the initial predicate, in enumeration order (duplicates included).
    pub fn enumerate_init(&self) -> R<Vec<StateRef>> {
        let mut found: Vec<StateRef> = vec![];
        Self::each_init(self.ev, self.model, self.nvars, self.init_plans(), None, &mut |s| {
            found.push(s);
            Ok(())
        })?;
        Ok(found)
    }

    /// As `enumerate_init`, with a failure already turned into a result; no initial predicate gives no states.
    pub fn init_states(&self) -> Result<Vec<StateRef>, CheckResult> {
        if self.model.inits.is_empty() {
            return Ok(vec![]);
        }
        self.enumerate_init().map_err(|e| match *e {
            Fail::Check { status, message } => {
                let mut r = self.result(status);
                r.message = Some(message);
                r
            }
            ref other => self.error(self.describe_err(other, true), None),
        })
    }

    // Enumerate initial states.
    fn compute_init(&mut self, events: &mut dyn Events) -> Option<CheckResult> {
        let m = self.model;
        if m.inits.is_empty() {
            return None;
        }
        // One worker checks every initial state as it is found, as TLC does: a violation is reported
        // before a later state is computed (or cannot be), and the candidates are never all in memory.
        // Several workers share them out, so they are collected first, unless finding or checking a state
        // may have an effect: then the order of the two matters. So it does to `-coverage`, which counts
        // the states found up to the one the run ends with.
        #[cfg(not(target_arch = "wasm32"))]
        let collect = self.par.is_some() && self.cover.is_none() && !m.inits.iter().chain(&m.constraints).chain(&m.invariants).chain(&m.implied_inits).chain(&m.view).any(|p| crate::compile::may_have_effect(p.e));
        #[cfg(target_arch = "wasm32")]
        let collect = false;
        let mut found: Vec<StateRef> = vec![];
        let mut stop: Option<CheckResult> = None;
        let tally = self.cover.is_some().then(|| RefCell::new(vec![[0u64; 2]; m.inits.len()]));
        // (apart from the checker, which `init_state` changes while the enumeration holds them)
        let plans = self.plans.as_ref().map(|p| p.inits.clone());
        #[cfg_attr(target_arch = "wasm32", allow(unused_mut))]
        let mut first: Option<R<()>> = None;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(eager) = crate::par::may_enumerate(self).filter(|_| collect) {
            // An enumeration that takes one thread more than 50 ms is left to the workers, who share
            // it out (`par::init_enum`).
            let (ev, t0, long) = (self.ev, self.ev.host.borrow().now_ms(), Cell::new(eager));
            let take = |i: u64| -> R<bool> {
                if i % 1024 == 1023 && ev.host.borrow().now_ms() - t0 >= 50.0 {
                    long.set(true);
                    return Err(Box::new(Fail::Found));
                }
                Ok(true)
            };
            let leaves = Leaves::new(&take);
            let r = if eager {
                Ok(())
            } else {
                Self::each_init_of(self.ev, m, self.nvars, plans.as_deref(), Some(&leaves), None, &mut |s| {
                    found.push(s);
                    Ok(())
                })
            };
            if !long.get() {
                first = Some(r);
            } else {
                found.clear();
                if crate::par::init_enum(self, events) {
                    self.set_level(1);
                    self.sync_stats();
                    return None;
                }
            }
        }
        let r = match first {
            Some(r) => r,
            None => Self::each_init(self.ev, m, self.nvars, plans.as_deref(), tally.as_ref(), &mut |s| {
                if collect {
                    found.push(s);
                    return Ok(());
                }
                self.set_level(1);
                stop = self.init_state(s, events);
                self.set_level(0);
                if stop.is_some() {
                    return Err(Box::new(Fail::Found));
                }
                Ok(())
            }),
        };
        if let (Some(c), Some(t)) = (self.cover.as_deref_mut(), tally) {
            c.init = t.into_inner();
        }
        if stop.is_some() {
            return stop;
        }
        self.set_level(1);
        if let Err(e) = r {
            // (the states collected before the failure are checked first, as one worker has done by now)
            for s in found {
                if let Some(r) = self.init_state(s, events) {
                    return Some(r);
                }
            }
            return Some(match *e {
                Fail::Check { status, message } => {
                    let mut r = self.result(status);
                    r.message = Some(message);
                    r
                }
                ref other => self.init_failed(other, None),
            });
        }
        // the workers may take the initial states up to one the sequential code has to look at
        #[cfg(not(target_arch = "wasm32"))]
        let found = {
            let done = crate::par::init(self, &found, events);
            self.sync_stats();
            if let Some(r) = self.stopped() {
                return Some(r);
            }
            found.into_iter().skip(done)
        };
        for s in found {
            if let Some(r) = self.init_state(s, events) {
                return Some(r);
            }
        }
        None
    }

    /// The result for an evaluation that failed while the initial states were computed (`state`: in
    /// that state, which the initial predicate gave). TLC computes them once more to find the
    /// expressions that failed, fails again, and exits with the status of that: 75, whatever failed.
    fn init_failed(&self, e: &Fail, state: Option<Vec<TraceStep>>) -> CheckResult {
        // TLC reports the error with the state, and a state it cannot print (a set whose elements
        // cannot be put in order) ends the run there with the error of printing it: no second pass
        // and no summary.
        if let (Fail::Tla(_), Some(st)) = (e, &state) {
            let s = &st[0].state;
            let bad = (0..self.nvars).filter(|&i| !s.is_undef(i)).find_map(|i| crate::value::fmt_state_checked(&s.get(i)).err());
            if let Some(pe) = bad {
                let mut r = self.error(self.describe_err(&pe, false), None);
                r.exit = Some(255);
                r.print_summary = false;
                return r;
            }
        }
        let mut r = self.error(self.describe_err(e, true), state);
        if matches!(e, Fail::Tla(_)) {
            r.exit = Some(75);
            r.unfingerprinted = self.unfingerprinted(e);
            if let Some(c) = self.cover.as_deref() {
                c.init_again.set(c.init_again.get() + 1);
            }
        }
        r
    }

    /// Counts, stores and checks one initial state; a result when the run ends with it.
    fn init_state(&mut self, s: StateRef, events: &mut dyn Events) -> Option<CheckResult> {
        let m = self.model;
        // (with a state store no value is interned: the table of interned values only grows)
        let s = if self.ext.is_some() { s } else { canon_state(&s, self.nvars) };
        self.generated += 1;
        self.init_generated += 1;
        let mut unseen = true;
        let mut id: i64 = -1;
        let step: R<()> = (|| {
            let mut in_model = true;
            for c in 0..m.constraints.len() {
                if !self.eval_constraint(c, &s)? {
                    in_model = false;
                    break;
                }
            }
            if in_model {
                let fp = self.fingerprint(&s)?;
                let nid = self.states.len();
                id = nid as i64;
                unseen = self.fps.put(fp, self.set_id()).is_none();
                if unseen {
                    if self.idmode || self.rows {
                        debug_assert_eq!(self.store.count(), nid);
                        s.with(|v| self.store.push_values(v));
                        self.states.push(self.empty.clone());
                    } else if let Some(st) = &mut self.ext {
                        st.push(&s, NO_PARENT, -1).or_else(store_failed)?;
                        self.states.push(self.empty.clone());
                    } else {
                        self.states.push(s.clone());
                    }
                    self.log_state(NO_PARENT, &s);
                    self.note_state(1, None, fp);
                    self.inits.push(nid as u32);
                    self.depth = self.depth.max(1);
                    self.init_distinct += 1;
                }
            }
            Ok(())
        })();
        self.sync_stats();
        let one = |id: i64| Some(vec![TraceStep { state: s.clone(), action: None, id }]);
        if let Err(e) = step {
            return Some(self.init_failed(&e, one(-1)));
        }
        if unseen {
            // (asked by ids, as a new state of the search on ids is: an initial state with the values
            // of the conjuncts of an invariant that an initial state held for is not evaluated again)
            let mut ids = vec![];
            if self.ext.is_none() && !m.invariants.is_empty() {
                s.with(|v| crate::stepcache::ids_of(&v[..self.nvars], &mut ids));
                // (the parts of the initial predicate that held in it, while it is being enumerated)
                self.invariants_known(None, &ids, &self.ev.init_held.borrow());
            }
            let mut broken = self.broken_invariant(&s, if ids.is_empty() { None } else { Some(&ids) });
            while let Some((ii, res)) = broken {
                let inv = &m.invariants[ii];
                match res {
                    // (TLC does not say which invariant: the error, and the state)
                    Err(e) => return Some(self.init_failed(&e, one(-1))),
                    Ok(_) => {
                        let mut r = self.result("invariant-init");
                        r.name = Some(inv.name.clone());
                        r.trace = one(id);
                        r.print_summary = false;
                        if !self.opts.continuation {
                            return Some(r);
                        }
                        r.continued = true;
                        events.violation(m, r);
                    }
                }
                // TLC goes on to the other invariants of an initial state. (By the tree-walker: a plan
                // counts on the invariants before its own.)
                broken = (ii + 1..m.invariants.len()).map(|i| (i, self.eval_pred(&m.invariants[i], &s, None))).find(|(_, res)| !matches!(res, Ok(true)));
            }
            if self.opts.watch.as_ref().is_some_and(|w| w.should_stop()) {
                self.sync_stats();
                return Some(self.result("cancelled"));
            }
            for p in &m.implied_inits {
                match self.eval_pred(p, &s, None) {
                    Err(e) => return Some(self.init_failed(&e, one(-1))),
                    Ok(false) => {
                        let mut r = self.result("implied-init");
                        r.name = Some(p.name.clone());
                        r.trace = one(id);
                        r.print_summary = false;
                        return Some(r);
                    }
                    Ok(true) => {}
                }
            }
        }
        None
    }

    // Successors of one state, as (state, action index) pairs in action order.
    pub fn successors(&self, s: &StateRef, out: &mut Vec<StateRef>, out_act: &mut Vec<u32>) -> R<()> {
        self.successors_with(s, None, None, None, None, &mut StateSink { out, act: out_act })
    }
    /// As `successors`, without allocating a state per successor: the variables of each successor are
    /// appended to `out` (`nvars` values per successor).
    pub(crate) fn successors_flat(&self, s: &StateRef, out: &mut Vec<Value>, out_act: &mut Vec<u32>) -> R<()> {
        self.successors_with(s, None, None, None, None, &mut RowSink { out, act: out_act, n: self.nvars })
    }
    /// As `successors`, as rows of ids in `rows` (cleared first). `cur` are the ids of `s` as the store
    /// has them; a value that is not interned is renumbered into `rows` (so that a row copied from `cur`
    /// means what it says). `fill`, when given, puts the state's values into `s` (which does not have them
    /// yet): it is called only when something has to be evaluated on values. With `fpx`, a successor found
    /// from a step-cache entry is fingerprinted at once and, when it is a known state, only counted
    /// (`Rows::dups`).
    pub(crate) fn successors_ids(&self, s: &StateRef, fill: Option<&dyn Fn()>, cur: &mut [crate::hashcons::Id], rows: &std::cell::RefCell<crate::stepcache::Rows>, fpx: Option<&crate::compile::FpCtx>) -> R<()> {
        use crate::hashcons::NOT_INTERNED;
        {
            let mut r = rows.borrow_mut();
            r.clear();
            for (k, x) in cur.iter_mut().enumerate() {
                if *x >= NOT_INTERNED {
                    if let Some(f) = fill {
                        f();
                    }
                    r.opaque.push(s.get(k));
                    *x = NOT_INTERNED + (r.opaque.len() - 1) as u32;
                }
            }
        }
        self.successors_with(s, fill, Some(cur), Some(rows), fpx, &mut IdSink { rows, at: Cell::new(None) })
    }
    /// `cur`: the ids of the variables of `s` when known; `rows`: where the sink collects rows of ids, if
    /// it does (a step-cache hit then adds to it directly).
    fn successors_with(&self, s: &StateRef, fill: Option<&dyn Fn()>, cur: Option<&[crate::hashcons::Id]>, rows: Option<&std::cell::RefCell<crate::stepcache::Rows>>, fpx: Option<&crate::compile::FpCtx>, sink: &mut dyn Sink) -> R<()> {
        if let Some(plans) = &self.plans {
            plans.tick();
        }
        let ev = self.ev;
        let m = self.model;
        let n = self.nvars;
        let actions = &m.actions;
        // The buffer is all-unassigned again after the actions of a state: the next state takes it,
        // unless something kept a reference to it (as for the actions of one state, below; the
        // evaluator has one while the buffer is its next state).
        let mut nxt = match self.nxt_spare.take() {
            Some(b) if Rc::strong_count(&b) == 1 + ev.nxt.borrow().as_ref().is_some_and(|x| Rc::ptr_eq(x, &b)) as usize => b,
            _ => StateData::blank(n),
        };
        debug_assert!((0..n).all(|i| nxt.is_undef(i)));
        let mut own_ids = vec![];
        // the state's values, when it does not have them yet
        let filled = Cell::new(fill.is_none());
        let have_values = || {
            if !filled.get() {
                filled.set(true);
                (fill.unwrap())();
            }
        };
        // (where the last state needed its values, or its tests used them, this one is given them at
        // once: its first actions are then tested as the others are, see `Plans::disabled` below)
        if cur.is_none() || self.vals_needed.get() {
            have_values();
        }
        let needed = Cell::new(false);
        let cur: &[crate::hashcons::Id] = match cur {
            Some(c) => c,
            None if self.plans.as_ref().is_some_and(|p| p.caching_now()) => {
                s.with(|v| crate::stepcache::ids_of(&v[..n], &mut own_ids));
                &own_ids
            }
            None => &[],
        };
        // (the actions all run in the state `s`: one number for them, see `compile::FnMemo`)
        let _run = self.plans.as_ref().filter(|p| p.fn_memo()).map(|_| ev.plan_scope());
        for (ai, a) in actions.iter().enumerate() {
            self.act_now.set(ai as u32);
            if let Some(r) = rows {
                r.borrow_mut().meta.cur_act = ai as u32;
            }
            // The buffer is all-unassigned again after an enumeration; reuse it unless a lazy value kept a
            // reference to it (ours plus the evaluator's make two).
            if Rc::strong_count(&nxt) > 2 {
                nxt = StateData::blank(n);
            }
            ev.reset_top();
            // most actions are not enabled in a state: where the conditions an action starts with can
            // be tested on the state's values, a false one is found without running the plan (the
            // values are not made for that: a state whose actions all run on ids does without them)
            if filled.get() && self.plans.as_ref().is_some_and(|p| p.disabled(ev, ai, s)) {
                // (the values paid for themselves: the next state is to have them for its tests too)
                needed.set(true);
                continue;
            }
            let mut compiled = true;
            if let (Some(plans), Some(r)) = (&self.plans, rows) {
                if plans.has_skel(ai) && !cur.is_empty() {
                    // the action runs on ids; the state's values are made when something needs them
                    // (the sink's rows are `r`: where they are is noted here, without a call per action)
                    let mark = r.borrow().mark();
                    let set = Cell::new(false);
                    let vals = || {
                        if !set.get() {
                            set.set(true);
                            needed.set(true);
                            have_values();
                            ev.set_state(s, Some(&nxt));
                        }
                    };
                    let attempt = plans.run_skel(ev, ai, s, cur, &nxt, n, r, fpx, &vals, &mut || emit_planned(&nxt, n, ai, &mut *sink));
                    match attempt {
                        Some(Ok(())) => continue,
                        Some(Err(_)) => {
                            // as for a failed compiled attempt below: the tree-walker evaluates the action
                            r.borrow_mut().truncate(mark);
                            nxt = StateData::blank(n);
                            ev.reset_top();
                            compiled = false;
                        }
                        None => {}
                    }
                }
            }
            needed.set(true);
            have_values();
            ev.set_state(s, Some(&nxt));
            if let (Some(plans), true) = (&self.plans, compiled) {
                let mark = sink.mark();
                let attempt = plans.run_action(ev, ai, s, cur, &nxt, n, rows, fpx, &mut || emit_planned(&nxt, n, ai, &mut *sink));
                match attempt {
                    Some(Ok(())) => continue,
                    Some(Err(_)) => {
                        // The compiled attempt failed: forget what it produced and let the tree-walker
                        // evaluate the action from the start (it decides whether, and how, this is an error).
                        sink.truncate(mark);
                        nxt = StateData::blank(n);
                        ev.set_state(s, Some(&nxt));
                        ev.reset_top();
                    }
                    None => {}
                }
            }
            let nxt = &nxt;
            let mut found = || {
                if !nxt.all_defined(n) {
                    let missing = self.missing(nxt);
                    let which = if actions.len() == 1 { "the next-state action".to_string() } else { format!("action {} of the next-state relation", a.name) };
                    return Err(Box::new(Fail::Check {
                        status: "incomplete",
                        message: format!(
                            "Successor state is not completely specified by {}. The following variable{} not defined: {}.",
                            which,
                            if missing.len() > 1 { "s are" } else { " is" },
                            missing.join(", ")
                        ),
                    }));
                }
                nxt.with(|v| sink.emit(&v[..n], ai as u32));
                Ok(())
            };
            ev.enumerate(a.e, &a.ctx, &mut found)?;
        }
        self.vals_needed.set(needed.get());
        self.nxt_spare.set(Some(nxt));
        Ok(())
    }

    /// The action properties on the step from `s` (state `sid`) to `t` by action `ai`: None when they
    /// hold, else the result (for `go_on`). `new`: `t` is a new state, not yet in the queue count.
    fn step_holds(&self, s: &StateRef, t: &StateRef, sid: usize, ai: usize, id: i64, new: bool) -> Option<CheckResult> {
        self.model.implied_actions.iter().find_map(|p| self.step_holds_one(p, s, t, sid, ai, id, new))
    }
    fn step_holds_one(&self, p: &Pred, s: &StateRef, t: &StateRef, sid: usize, ai: usize, id: i64, new: bool) -> Option<CheckResult> {
        match self.eval_pred(p, s, Some(t)) {
            Err(e) => {
                let text = format!("Evaluating action property {} failed.\n{}", p.name, self.describe_err(&e, true));
                let mut r = self.failed(&e, Some((text, 2113, 13)), self.trace_plus(sid, t, ai, id), sid);
                if new {
                    r.queue = r.queue.saturating_sub(1); // the new state has not been enqueued yet
                }
                Some(r)
            }
            Ok(false) => {
                let mut r = self.violation("action-property", p, sid, t, ai, id);
                if new {
                    r.queue = r.queue.saturating_sub(1);
                }
                Some(r)
            }
            Ok(true) => None,
        }
    }
    /// The search on ids: gives the state being expanded (`sid`) its values, unless it has them (`full`).
    fn fill_state(&self, s: &StateRef, full: &Cell<bool>, sid: usize) {
        if !full.replace(true) {
            self.store.refill(sid, s);
        }
    }
    /// `step_holds` in a search on ids, which has the two states of a step as rows of ids (`ids`: of
    /// `s`, of the successor, and what the latter's ids mean). A property is evaluated only on a step
    /// that `StepMemo` does not know. Only then are the values of `s` made (`fill`) and those of the
    /// successor: `t`, or `buf` when no state was built for it. `fail`: evaluates a property that was
    /// not found to hold, and gives what ends the search if it does not.
    pub(crate) fn step_holds_ids<T>(&self, s: &StateRef, fill: &dyn Fn(), t: Option<&StateRef>, buf: &mut StateRef, ids: (&[crate::hashcons::Id], &[crate::hashcons::Id], &crate::stepcache::Rows), fail: impl Fn(&Pred, &StateRef) -> Option<T>) -> Option<T> {
        let (cur, row, rows) = ids;
        let props = &self.model.implied_actions;
        let mut memo = self.step_memo.borrow_mut();
        if memo.len() != props.len() {
            let room = Rc::default();
            *memo = props.iter().map(|p| crate::stepmemo::StepMemo::of(self.ev, p, self.nvars, &room)).collect();
        }
        let mut made = false;
        for (p, memo) in props.iter().zip(memo.iter_mut()) {
            // (with debug assertions a known step is evaluated all the same, and must hold)
            let known = memo.as_mut().is_some_and(|m| m.known(cur, row));
            if known && !cfg!(debug_assertions) {
                continue;
            }
            fill();
            if t.is_none() && !made {
                // (the buffer is used again unless something kept it: ours and the evaluator's make two)
                if Rc::strong_count(buf) > 2 {
                    *buf = StateData::blank(self.nvars);
                }
                buf.refill_with(|v| v.extend(row.iter().map(|&x| rows.value(x))));
                made = true;
            }
            let t = t.unwrap_or(buf);
            if known {
                assert!(matches!(self.eval_pred(p, s, Some(t)), Ok(true)) || self.ev.host.borrow().cancelled(), "action property {}: a step known to satisfy it does not", p.name);
                continue;
            }
            // (`[A]_v`, in its two parts: a step that satisfies it is noted with what `A` gave)
            if let (Some(m), E::Op(K::BoxAct, a)) = (memo.as_mut(), &p.e.e) {
                let ev = self.ev;
                ev.set_state(s, Some(t));
                ev.reset_top();
                if let Ok((a, true)) = ev.with_pair(|| ev.box_act(a, &p.ctx)) {
                    m.note(a, cur, row);
                    continue;
                }
            }
            // (also a step found not to satisfy a property with a memo: evaluated again, for the report)
            if let Some(r) = fail(p, t) {
                return Some(r);
            }
        }
        None
    }
    /// A search on ids: whether every invariant is known to hold in the new state with ids `row`, which a
    /// step from the state with ids `cur` leads to, without evaluating any: each of its conjuncts
    /// reads nothing the step changed, or was found to hold with the values it reads (`StepMemo`).
    /// When not, `invariant_needed` says which invariants have to be evaluated; `invariant_holds` is
    /// to be told of each that was found to hold.
    /// `held`: for an initial state, the conjuncts of the initial predicate found to hold in it
    /// (`Evaluator::init_held`). Such a conjunct of an invariant that gives the same every time (one
    /// with a memo) is known to hold.
    pub(crate) fn invariants_known(&self, cur: Option<&[crate::hashcons::Id]>, row: &[crate::hashcons::Id], held: &[usize]) -> bool {
        // (with `-continue` the state a step comes from may violate an invariant: it tells nothing)
        let cur = cur.filter(|_| !self.opts.continuation);
        let invs = &self.model.invariants;
        let mut memo = self.inv_memo.borrow_mut();
        if memo.len() != invs.len() {
            let parts: Vec<Vec<(N, C)>> = invs
                .iter()
                .map(|p| {
                    let mut out = vec![];
                    crate::stepmemo::conjuncts(self.ev, p.e, &p.ctx, 0, &mut out);
                    out
                })
                .collect();
            let room = Rc::default();
            *memo = parts.iter().map(|p| p.iter().map(|(e, ctx)| crate::stepmemo::StepMemo::of_state(self.ev, e, ctx, self.nvars, &room)).collect()).collect();
            *self.inv_nodes.borrow_mut() = parts.iter().map(|p| p.iter().map(|(e, ctx)| if ctx.is_none() { *e as *const Node as usize } else { 0 }).collect()).collect();
        }
        let mut need = self.inv_need.borrow_mut();
        need.clear();
        if !held.is_empty() {
            self.known_held(&mut memo, &mut need, cur, row, held);
            return !need.contains(&true);
        }
        for (i, parts) in memo.iter_mut().enumerate() {
            if self.watch_skips(i) {
                need.push(false);
                continue;
            }
            // (every conjunct is asked, so that each one that is not known can be noted)
            let mut all = true;
            for m in parts.iter_mut() {
                all &= m.as_mut().is_some_and(|m| m.known_after(cur, row));
            }
            need.push(!all);
        }
        !need.contains(&true)
    }
    /// `invariants_known` of an initial state with the conjuncts `held`.
    #[inline(never)]
    fn known_held(&self, memo: &mut [Vec<Option<crate::stepmemo::StepMemo>>], need: &mut Vec<bool>, cur: Option<&[crate::hashcons::Id]>, row: &[crate::hashcons::Id], held: &[usize]) {
        let nodes = self.inv_nodes.borrow();
        for (i, (parts, nodes)) in memo.iter_mut().zip(nodes.iter()).enumerate() {
            if self.watch_skips(i) {
                need.push(false);
                continue;
            }
            let mut all = true;
            for (m, &n) in parts.iter_mut().zip(nodes) {
                all &= m.as_mut().is_some_and(|m| {
                    if n != 0 && held.contains(&n) {
                        // (nothing to note: the memo was not asked)
                        m.not_asked();
                        return true;
                    }
                    m.known_after(cur, row)
                });
            }
            need.push(!all);
        }
    }
    /// The memos of the conjuncts of each of `preds` (predicates on one state), made the first time.
    fn state_memos(&self, preds: &[Pred], memo: &mut Vec<Vec<Option<crate::stepmemo::StepMemo>>>) {
        if memo.len() != preds.len() {
            let parts: Vec<Vec<(N, C)>> = preds
                .iter()
                .map(|p| {
                    let mut out = vec![];
                    crate::stepmemo::conjuncts(self.ev, p.e, &p.ctx, 0, &mut out);
                    out
                })
                .collect();
            let room = Rc::default();
            *memo = parts.iter().map(|p| p.iter().map(|(e, ctx)| crate::stepmemo::StepMemo::of_state(self.ev, e, ctx, self.nvars, &room)).collect()).collect();
        }
    }
    /// A search on ids: what the state constraints are known to give in the new state with ids `row`,
    /// which a step from the state with ids `cur` leads to, without evaluating any: true when each
    /// holds, as an invariant in `invariants_known`; false when those before one hold and it was found
    /// false with the values it reads; None when they have to be evaluated (`eval_constraints`). Sound
    /// because the state a step comes from satisfies the constraints (no other state is expanded),
    /// and the search evaluates them only where they give the same every time (`flat`).
    pub(crate) fn constraints_known(&self, cur: &[crate::hashcons::Id], row: &[crate::hashcons::Id]) -> Option<bool> {
        // (where the values recur too seldom for the memos to pay, the constraints are evaluated without
        // asking them for a while, as a memo leaves itself: `StepMemo::count`)
        const WINDOW: u32 = 1 << 13;
        let (mut asked, mut hits, pause, mut wait) = self.con_pay.get();
        self.con_asked.set(pause == 0);
        if pause > 0 {
            self.con_pay.set((asked, hits, pause - 1, wait));
            return None;
        }
        let known = self.constraints_memo(cur, row);
        asked += 1;
        hits += known.is_some() as u32;
        let mut pause = 0;
        if asked == WINDOW {
            if hits < WINDOW / 8 {
                wait = (wait * 2).max(WINDOW as u64);
                pause = wait;
            } else {
                wait = 0;
            }
            (asked, hits) = (0, 0);
        }
        self.con_pay.set((asked, hits, pause, wait));
        known
    }
    /// Whether `constraints_known` leaves the memos for now (and a search need not intern the values of
    /// a state to ask them).
    pub(crate) fn constraints_paused(&self) -> bool {
        self.con_pay.get().2 > 0
    }
    /// (`constraints_known`, asking the memos)
    fn constraints_memo(&self, cur: &[crate::hashcons::Id], row: &[crate::hashcons::Id]) -> Option<bool> {
        let mut memo = self.con_memo.borrow_mut();
        let (parts, no) = &mut *memo;
        if parts.len() != self.model.constraints.len() {
            self.state_memos(&self.model.constraints, parts);
            let room = Rc::default();
            *no = self.model.constraints.iter().map(|p| crate::stepmemo::StepMemo::of_state_false(self.ev, p.e, &p.ctx, self.nvars, &room)).collect();
        }
        let mut known = Some(true);
        for (parts, no) in parts.iter_mut().zip(no.iter_mut()) {
            // (every constraint is asked, so that each one evaluated can be noted; whether it is false
            // first, unless the step changed nothing it reads, so that the memos of its conjuncts count
            // only the states it may hold in)
            if no.as_mut().is_some_and(|m| !m.unchanged(cur, row) && m.known(&[], row)) {
                if known == Some(true) {
                    known = Some(false);
                }
                continue;
            }
            let mut all = true;
            for m in parts.iter_mut() {
                all &= m.as_mut().is_some_and(|m| m.known_after(Some(cur), row));
            }
            if !all && known == Some(true) {
                known = None;
            }
        }
        known
    }
    /// Whether the state `t` satisfies the state constraints, evaluated in order up to the first that
    /// does not hold. `row`: its ids, after `constraints_known` gave None about it; each constraint
    /// evaluated is noted, when the memos were asked.
    pub(crate) fn eval_constraints(&self, t: &StateRef, row: Option<&[crate::hashcons::Id]>) -> R<bool> {
        for c in 0..self.model.constraints.len() {
            let res = self.eval_constraint(c, t)?;
            if let Some(row) = row.filter(|_| self.con_asked.get()) {
                let mut memo = self.con_memo.borrow_mut();
                if res {
                    for m in memo.0[c].iter_mut().flatten() {
                        m.note(true, &[], row);
                    }
                } else if let Some(m) = &mut memo.1[c] {
                    // (asked about: the conjuncts of a constraint that does not hold are not all known)
                    m.note(true, &[], row);
                }
            }
            if !res {
                return Ok(false);
            }
        }
        Ok(true)
    }
    /// After `invariants_known`: invariant `i` has to be evaluated.
    pub(crate) fn invariant_needed(&self, i: usize) -> bool {
        self.inv_need.borrow().get(i).copied().unwrap_or(true)
    }
    /// After `invariants_known` about a row whose values were interned for it (`Rows::interned`), `row`
    /// being the row before that: an invariant is known that reads a variable `row` holds as a value,
    /// so interning saved its evaluation.
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub(crate) fn interning_paid(&self, row: &[crate::hashcons::Id]) -> bool {
        let need = self.inv_need.borrow();
        self.inv_memo.borrow().iter().zip(need.iter()).any(|(parts, &need)| !need && parts.iter().flatten().any(|m| m.reads_value(row)))
    }
    /// After `invariants_known`: invariant `i` was evaluated in that state, and holds.
    pub(crate) fn invariant_holds(&self, i: usize, row: &[crate::hashcons::Id]) {
        if let Some(parts) = self.inv_memo.borrow_mut().get_mut(i) {
            for m in parts.iter_mut().flatten() {
                m.note(true, &[], row);
            }
        }
    }
    /// The first invariant that does not hold in `s`, with what evaluating it gave (false or the
    /// failure); None when all hold. An invariant is evaluated only where those before it hold in `s`,
    /// which its compiled plan counts on (`compile::compile`). The search checks every new state with
    /// this, an initial state too. `ids`: the ids of `s` in a search on ids, after `invariants_known`
    /// was asked about it: an invariant known to hold is not evaluated then, and one found to hold is
    /// noted.
    pub(crate) fn broken_invariant(&self, s: &StateRef, ids: Option<&[crate::hashcons::Id]>) -> Option<(usize, R<bool>)> {
        let watch = self.opts.watch.as_deref();
        for i in 0..self.model.invariants.len() {
            let slot = self.watch_slot(i);
            if let (Some(w), Some(slot)) = (watch, slot) {
                if w.is_slot_skipped(slot) {
                    continue;
                }
            }
            let known = ids.is_some() && !self.invariant_needed(i);
            // (with debug assertions an invariant known to hold is evaluated all the same)
            if known && !cfg!(debug_assertions) {
                continue;
            }
            // Compiled plans for invariant `i` may assume invariants `0..i` held; once any watched
            // invariant has been seen false, evaluate later watched invariants via the tree-walker.
            let res = if slot.is_some() && watch.is_some_and(Watch::any_seen) {
                self.eval_pred(&self.model.invariants[i], s, None)
            } else {
                self.eval_invariant(i, s)
            };
            // (a run stopped from outside fails to evaluate anything)
            assert!(!known || matches!(res, Ok(true)) || self.ev.host.borrow().cancelled(), "invariant {}: a state known to satisfy it does not", self.model.invariants[i].name);
            match (res, ids) {
                (Ok(true), Some(row)) if !known => self.invariant_holds(i, row),
                (Ok(true), _) => {}
                (Ok(false), _) if slot.is_some() => {
                    let w = watch.expect("watched");
                    let slot = slot.expect("watched");
                    // Workers do not latch hits because they do not know the exact sequential
                    // distinct/generated counts; hand back to the sequential loop via
                    // Event::WatchHit so counts and --max-states verdicts are identical for any --workers.
                    if crate::intern::is_worker() {
                        return Some((i, Ok(false)));
                    }
                    let depth = self.ev.stats.level.get().max(1) as u64;
                    w.note_false(slot, depth, self.states.len() as u64, self.generated);
                }
                (res, _) => return Some((i, res)),
            }
        }
        None
    }
    /// An invariant in a state where those before it hold: compiled code when there is some and it
    /// succeeds, else the tree-walker.
    fn eval_invariant(&self, i: usize, s: &StateRef) -> R<bool> {
        if let Some(plans) = &self.plans {
            self.before_plan(s);
            if let Some(b) = plans.run_invariant(self.ev, i, s, self.nvars) {
                return Ok(b);
            }
        }
        self.eval_pred(&self.model.invariants[i], s, None)
    }
    /// The same for a state constraint.
    pub(crate) fn eval_constraint(&self, i: usize, s: &StateRef) -> R<bool> {
        if let Some(plans) = &self.plans {
            self.before_plan(s);
            if let Some(b) = plans.run_constraint(self.ev, i, s, self.nvars) {
                return Ok(b);
            }
        }
        self.eval_pred(&self.model.constraints[i], s, None)
    }
    /// The evaluator as `eval_pred` leaves it for a predicate on the state `s`.
    fn before_plan(&self, s: &StateRef) {
        let ev = self.ev;
        ev.set_state(s, None);
        ev.reset_top();
    }

    /// Puts back the states of `trace` that were released (`lean`), in order: an initial state is the
    /// first one the initial predicate gives with the state's fingerprint, and a later state the first
    /// successor of the state before it, by the step's action, with the state's fingerprint. That is
    /// the state the search stored, because it stored the first state it met with that fingerprint.
    fn rebuild_trace(&self, trace: &mut [TraceStep]) -> R<()> {
        let m = self.model;
        for j in 0..trace.len() {
            if !Rc::ptr_eq(&trace[j].state, &self.empty) {
                continue;
            }
            let fp = self.origins.get(trace[j].id as usize).fp;
            // the search's own test of a state it is about to store
            let is = |from: Option<&StateRef>, t: &StateRef| -> R<bool> {
                for c in &m.constraints {
                    if !self.eval_pred(c, t, None)? {
                        return Ok(false);
                    }
                }
                if let Some(from) = from {
                    for c in &m.action_constraints {
                        if !self.eval_pred(c, from, Some(t))? {
                            return Ok(false);
                        }
                    }
                }
                Ok(Some(self.fingerprint(t)?) == fp)
            };
            let mut found: Option<StateRef> = None;
            if j == 0 {
                let r = Self::each_init(self.ev, m, self.nvars, self.init_plans(), None, &mut |s| {
                    if is(None, &s)? {
                        found = Some(s);
                        return Err(Box::new(Fail::Found));
                    }
                    Ok(())
                });
                if found.is_none() {
                    r?;
                }
            } else {
                let (from, act) = (trace[j - 1].state.clone(), trace[j].action);
                let (mut succs, mut acts) = (vec![], vec![]);
                self.successors(&from, &mut succs, &mut acts)?;
                for (t, a) in succs.iter().zip(&acts) {
                    if Some(*a as usize) == act && is(Some(&from), t)? {
                        found = Some(t.clone());
                        break;
                    }
                }
            }
            match found {
                Some(s) => trace[j].state = s,
                None => return Err(Box::new(Fail::Check { status: "error", message: format!("state {} of the trace was not found again", j + 1) })),
            }
        }
        Ok(())
    }

    /// State `id`, which was released (`lean`), found again: the states on the search's way to it, as
    /// `rebuild_trace` finds them. `memo`: the states found again so far.
    pub(crate) fn state_again(&self, id: usize, memo: &mut std::collections::HashMap<u32, StateRef>) -> R<StateRef> {
        if let Some(s) = memo.get(&(id as u32)) {
            return Ok(s.clone());
        }
        // the search's way to it, back to the last state on it that is at hand (the states of a
        // counterexample share most of their ways, which are long in a deep graph)
        let mut tr = vec![];
        for (i, action) in self.way_back(id) {
            let state = match memo.get(&(i as u32)) {
                Some(s) => s.clone(),
                None => self.state_at(i),
            };
            let known = !Rc::ptr_eq(&state, &self.empty);
            tr.push(TraceStep { state, action, id: i as i64 });
            if known {
                break;
            }
        }
        tr.reverse();
        // (the search may go on after this: what it counts stays as it is)
        let extra = self.ev.extra_generated.get();
        if Rc::ptr_eq(&tr[0].state, &self.empty) && self.inits.len() > 1 {
            // an initial state: all of them are found again at once, as a check asks for each (one
            // by one, each would take the initial predicate's states up to it, which is quadratic)
            let r = self.inits_again(memo);
            if let Err(e) = r {
                self.ev.extra_generated.set(extra);
                return Err(e);
            }
            if let Some(s) = memo.get(&(tr[0].id as u32)) {
                tr[0].state = s.clone();
            }
        }
        let r = self.rebuild_trace(&mut tr);
        self.ev.extra_generated.set(extra);
        r?;
        for t in &tr {
            memo.insert(t.id as u32, t.state.clone());
        }
        Ok(tr.pop().unwrap().state)
    }
    /// The initial states that were released, found again into `memo` in one pass of the initial
    /// predicate: for each, the first state it gives with the state's fingerprint that the
    /// constraints allow, as `rebuild_trace` finds it.
    fn inits_again(&self, memo: &mut std::collections::HashMap<u32, StateRef>) -> R<()> {
        let mut want: std::collections::HashMap<u64, u32> = std::collections::HashMap::new();
        // (the initial states are the first states)
        for (&i, origin) in self.inits.iter().zip(self.origins.iter()) {
            if !memo.contains_key(&i) && Rc::ptr_eq(&self.state_at(i as usize), &self.empty) {
                want.insert(origin.fp.expect("a released state has its fingerprint"), i);
            }
        }
        if want.is_empty() {
            return Ok(());
        }
        let m = self.model;
        let r = Self::each_init(self.ev, m, self.nvars, self.init_plans(), None, &mut |t| {
            // (the constraints first, as the search tests them: a VIEW may fail on a state they leave out)
            for c in &m.constraints {
                if !self.eval_pred(c, &t, None)? {
                    return Ok(());
                }
            }
            let Some(id) = want.remove(&self.fingerprint(&t)?) else { return Ok(()) };
            memo.insert(id, t);
            if want.is_empty() {
                return Err(Box::new(Fail::Found));
            }
            Ok(())
        });
        match r {
            Err(e) if !matches!(*e, Fail::Found) => Err(e),
            _ => Ok(()),
        }
    }
    /// The state that step number `place` of state `from` leads to, of its steps inside the model in
    /// the order the search takes them.
    pub(crate) fn step_again(&self, from: &StateRef, place: usize) -> R<StateRef> {
        let m = self.model;
        let (mut succs, mut acts) = (vec![], vec![]);
        let extra = self.ev.extra_generated.get();
        let r = self.successors(from, &mut succs, &mut acts);
        self.ev.extra_generated.set(extra);
        r?;
        let mut k = 0;
        'next: for t in &succs {
            for c in &m.constraints {
                if !self.eval_pred(c, t, None)? {
                    continue 'next;
                }
            }
            for c in &m.action_constraints {
                if !self.eval_pred(c, from, Some(t))? {
                    continue 'next;
                }
            }
            if k == place {
                return Ok(t.clone());
            }
            k += 1;
        }
        Err(Box::new(Fail::Check { status: "error", message: "a step of the state graph was not found again".into() }))
    }
    /// The steps of `from` inside the model, in the order the search takes them: the states they lead
    /// to, their actions, and the number of the state the search kept for each fingerprint (u32::MAX:
    /// one it never met, which a state that is not kept for its own fingerprint may lead to).
    pub(crate) fn steps_from(&self, from: &StateRef) -> R<(Vec<StateRef>, Vec<u32>, Vec<u32>)> {
        let m = self.model;
        let (mut succs, mut acts) = (vec![], vec![]);
        let extra = self.ev.extra_generated.get();
        let r = self.successors(from, &mut succs, &mut acts);
        self.ev.extra_generated.set(extra);
        r?;
        let (mut to, mut by, mut class) = (vec![], vec![], vec![]);
        'next: for (t, a) in succs.into_iter().zip(acts) {
            for c in &m.constraints {
                if !self.eval_pred(c, &t, None)? {
                    continue 'next;
                }
            }
            for c in &m.action_constraints {
                if !self.eval_pred(c, from, Some(&t))? {
                    continue 'next;
                }
            }
            class.push(self.fps.get(self.fingerprint(&t)?).unwrap_or(u32::MAX));
            to.push(t);
            by.push(a);
        }
        Ok((to, by, class))
    }
    /// What `rebuild_trace` evaluates (the initial predicate, the actions, the constraints, the VIEW)
    /// gives the same states and has no effect when evaluated again, with what a LET around it or an
    /// operator's argument means looked at too. `lean` and `can_take_again` both ask here.
    fn same_states_again(&self) -> bool {
        let m = self.model;
        m.inits.iter().chain(&m.constraints).chain(&m.action_constraints).chain(&m.view).all(|p| crate::compile::same_again_in(p.e, &p.ctx))
            && m.actions.iter().all(|a| crate::compile::same_again_in(a.e, &a.ctx))
    }
    /// Taking the steps of the search again gives the same states and has no effect, and nothing
    /// reads the states the search has left behind: a state that was released can be found again.
    pub(crate) fn can_take_again(&self) -> bool {
        let m = self.model;
        let rest = m.invariants.iter().chain(&m.implied_inits).chain(&m.implied_actions).chain(&m.fairness).chain(&m.live_props);
        self.ext.is_none() && self.tlog.is_none() && self.same_states_again() && rest.into_iter().all(|p| crate::compile::same_again_in(p.e, &p.ctx))
    }

    pub fn run(&mut self, events: &mut dyn Events) -> CheckResult {
        let mut r = self.search(events);
        let mut failed_at = None;
        if let Some((sid, quiet)) = r.redo.take() {
            let stuck = self.second_pass(&mut r, sid, quiet);
            failed_at = Some((self.level_of(sid) as usize, stuck));
        }
        self.ev.trace_at.take();
        #[cfg(not(target_arch = "wasm32"))]
        crate::par::finish(self, r.status == "cancelled");
        if self.lean {
            if let Some(Err(e)) = r.trace.as_mut().map(|t| self.rebuild_trace(t)) {
                r = self.not_rebuilt(&e);
            }
        }
        if let (true, Some((lvl, stuck)), Some(tr)) = (self.cover.is_some(), failed_at, &r.trace) {
            // an evaluation error: TLC printed the behaviour before its second pass, up to the state
            // it was expanding, and the successor if the error was in one (`cover_behaviour`)
            let steps: Vec<(StateRef, StateRef)> = tr.windows(2).map(|w| (w[0].state.clone(), w[1].state.clone())).collect();
            self.cover_replay(lvl > 1, &steps, steps.len() == lvl);
            if stuck && self.opts.check_deadlock {
                // (a state without successors so far: the worker goes on to its deadlock report, which
                // prints nothing after an error but generates the behaviour for the postconditions)
                self.cover_replay(true, &steps, true);
            }
        }
        if let Some(report) = self.eval_report() {
            eprint!("{}", report);
        }
        r
    }

    fn search(&mut self, events: &mut dyn Events) -> CheckResult {
        let m = self.model;
        self.t_start = self.ev.host.borrow().now_ms();
        if let Some(r) = self.check_assumptions() {
            return r;
        }
        // (a state store is read and written by one thread, in state order)
        #[cfg(not(target_arch = "wasm32"))]
        if self.ext.is_none() {
            crate::par::prepare(self);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let parallel = self.par.is_some();
        #[cfg(target_arch = "wasm32")]
        let parallel = false;
        self.idmode = self.flat && !parallel && self.ext.is_none() && self.tlog.is_none();
        self.rows = self.opts.record_graph && self.ext.is_none() && self.bits.is_none();
        let props = !m.implied_actions.is_empty();
        // (the steps of a trace are taken again only when that can have no effect, and the states are
        // all kept when something reads them later: the recorded graph of temporal properties and -dump)
        self.lean = self.bits.is_some()
            || !self.opts.record_graph
            && !self.steps.keeps_real()
            && self.ext.is_none()
            && self.tlog.is_none()
            && self.same_states_again();
        self.fps.keep_ids(self.set_ids());
        if let Some(p) = &self.plans {
            // (workers that search on ids intern every state: they take this thread's verdicts as they are)
            p.spare(self.lean && !self.idmode && !(parallel && self.is_flat() && !self.opts.record_graph));
        }
        if self.tlog.is_some() {
            self.ev.trace_at.replace(TraceAt::Init);
        }
        if let Some(r) = self.compute_init(events) {
            return r;
        }
        // anabasis: the initial states count for a limit of states too
        if let Some(r) = self.stopped() {
            return r;
        }
        if self.opts.continuation && self.lean {
            // (the behaviour of every violation starts in one of them)
            let mut inits = IdStore { nv: self.nvars, ..Default::default() };
            (0..self.states.len()).for_each(|i| self.state_at(i).with(|v| inits.push_values(v)));
            self.cont.inits = inits;
        }
        events.init_done(self.init_generated, self.init_distinct);
        let mut succs: Vec<StateRef> = vec![];
        let mut succ_act: Vec<u32> = vec![];
        let flat = self.flat;
        let nv = self.nvars;
        // flat mode: the variables of all successors of the current state, and the fingerprint terms of
        // the current state's variables
        let mut rows: Vec<Value> = vec![];
        let mut pterms = ParentTerms::default();
        // id mode: the ids of the state being expanded, its successors as rows of ids, their fingerprints
        let idmode = self.idmode;
        let mut cur_ids: Vec<crate::hashcons::Id> = vec![];
        let idrows = std::cell::RefCell::new(crate::stepcache::Rows::default());
        // the row of a successor noted as a recipe (`compile::cached_rows`), when it is a new state
        let mut recipe_row: Vec<crate::hashcons::Id> = vec![];
        // the row of a new state that was found on values, as ids (`Rows::interned`)
        let mut key_row: Vec<crate::hashcons::Id> = vec![];
        let mut idbuf = StateData::blank(nv);
        // id mode: the state being expanded has its values
        let s_full = Cell::new(false);
        // with action properties: the successor of a step to a state seen before
        let mut stepbuf = StateData::blank(nv);
        let mut row_fps: Vec<Option<u64>> = vec![];
        let record = self.opts.record_graph;
        // with `bits`: the states the steps of the state being expanded lead to, when the steps are
        // told apart by them
        let mut step_states: Vec<StateRef> = vec![];
        let keep_steps = self.bits.as_ref().is_some_and(|b| b.real || cfg!(debug_assertions));
        let ev = self.ev;
        if m.inits.is_empty() {
            return self.result("ok");
        }
        // (TLC says so only when there is a state to expand)
        if m.actions.is_empty() && self.head < self.states.len() {
            let mut r = self.error("No next state actions defined to generate successor states from.".into(), None);
            r.code = Some(2115);
            r.print_summary = false;
            return r;
        }
        while self.head < self.states.len() && !ev.stats.stop_requested.get() {
            let sid = self.head;
            if sid == self.live_next {
                // a periodic liveness check is due before state `sid` is expanded (the workers pause
                // here too, so that the check sees the same graph with any number of them)
                self.sync_stats();
                #[cfg(not(target_arch = "wasm32"))]
                crate::par::hand_over(self);
                if let Some(r) = crate::liveness::periodic(self, events) {
                    return r;
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            if sid == self.level_end {
                // a level starts here (or goes on after that check): it is searched by the workers when that pays
                self.level_end = self.states.len();
                let searched = crate::par::level(self, events);
                // anabasis: after a level of the workers (whether they finished it or not)
                if let Some(r) = self.stopped() {
                    return r;
                }
                if searched {
                    if let Some(r) = self.live_hit.take().or_else(|| self.report_marked(events)) {
                        return r;
                    }
                    // (the others are behind a state the workers stopped at, and are expanded here)
                    self.cont.marked.clear();
                    continue;
                }
            }
            self.head += 1;
            let s = if idmode {
                cur_ids.clear();
                cur_ids.extend_from_slice(self.store.row(sid));
                // the values of the state are made only if something needs them (`fill`), in a buffer that
                // is reused unless something kept it (ours plus the evaluator's make two)
                if Rc::strong_count(&idbuf) > 2 {
                    idbuf = StateData::blank(nv);
                }
                s_full.set(false);
                idbuf.clone()
            } else if let Some(st) = &mut self.ext {
                match st.next(sid) {
                    Ok(s) => s,
                    Err(e) => {
                        self.head -= 1;
                        return self.error(format!("The state store failed: {}", e), None);
                    }
                }
            } else if self.rows {
                self.store.state(sid)
            } else {
                self.state_at(sid)
            };
            if record && self.bits.is_none() {
                self.begin_steps(sid);
            }
            step_states.clear();
            let lvl = self.level_of(sid);
            if idmode && lvl != self.cur_level {
                // (the states are rows of ids: the table holds the nodes of values no state is made of)
                crate::hashcons::sweep(self.store.rows_from(sid));
            }
            self.cur_level = lvl;
            self.sync_stats();
            if let Some(log) = &self.tlog {
                // (a state numbered without `log_state` would give every later one another's behaviour)
                assert_eq!(log.len(), self.states.len(), "the states Trace reads");
                self.trace_here(sid, &s);
            }
            succs.clear();
            succ_act.clear();
            rows.clear();
            let generated = if idmode {
                let r = match self.store.parent_terms(&cur_ids, nv, &mut pterms) {
                    Ok(()) => {
                        let fill = || self.fill_state(&s, &s_full, sid);
                        // (a graph is recorded with every successor's id, and an action property looks at
                        // every step: no successor is dropped)
                        let fpx = pterms.fp_ctx(&self.fps);
                        self.successors_ids(&s, Some(&fill), &mut cur_ids, &idrows, if record || props { None } else { Some(&fpx) })
                    }
                    Err(e) => Err(e),
                };
                succ_act.extend(idrows.borrow().meta.found.iter().map(|f| f.act));
                r
            } else if flat {
                self.successors_flat(&s, &mut rows, &mut succ_act)
            } else {
                self.successors(&s, &mut succs, &mut succ_act)
            };
            // An action that cannot be evaluated: TLC has by then dealt with every successor found
            // before (a worker takes each one as it is found), so they are looked at first, each as a
            // state of its own, and the error is reported after them (`failed`, below).
            let mut failed: Option<Box<Fail>> = None;
            let generated_failed = generated.is_err();
            if let Err(e) = generated {
                failed = Some(e);
                if idmode || flat {
                    if idmode {
                        self.fill_state(&s, &s_full, sid);
                    }
                    succs.clear();
                    succ_act.clear();
                    ev.extra_generated.set(0);
                    failed = self.successors(&s, &mut succs, &mut succ_act).err();
                }
            }
            // (how the successors of this state are held: as values when they were computed again, also
            // when that went through, since the rows of the first attempt are not all of them)
            let again = generated_failed && (idmode || flat);
            let (idmode, flat, late) = (idmode && !again, flat && !again, idmode && again);
            let extra = ev.extra_generated.replace(0);
            if let Some(c) = self.cover.as_deref_mut() {
                c.settle(self.generated);
                c.last.extend_from_slice(&succ_act);
                c.before = self.generated + extra;
            }
            self.generated += extra;
            let mut fresh = 0u32;
            if idmode && !succ_act.is_empty() {
                // (`pterms` are the parent's, from its ids: see above)
                self.id_fingerprints(&s, &cur_ids, &pterms, &idrows.borrow(), &mut row_fps);
            } else if flat && !succ_act.is_empty() {
                if let Err(e) = self.parent_terms(&s, &mut pterms) {
                    return self.error(self.describe_err(&e, true), Some(self.trace_to(sid)));
                }
            }
            if idmode && !succ_act.is_empty() {
                // (the lookups of the seen set below miss the cache: start them all now; those of the
                // successors noted as recipes were started when they were found)
                let r = idrows.borrow();
                for (fp, f) in row_fps.iter().zip(r.meta.found.iter()) {
                    if let Some(fp) = fp.filter(|_| f.src < crate::stepcache::RECIPE) {
                        self.fps.prefetch(fp);
                    }
                }
            }
            let mut next = 0;
            while next < succ_act.len() {
                let i = next;
                next += 1;
                let ai = succ_act[i] as usize;
                let mut known_fp: Option<u64> = None;
                let mut keyed = false;
                let mut cons_known = None;
                let t = if idmode {
                    let seen = row_fps[i].is_some_and(|fp| self.fps.contains(fp));
                    if seen && !props {
                        self.generated += 1;
                        continue;
                    }
                    // a new state (or one to be told so from its values): its row, built now if it is a
                    // recipe
                    let built = {
                        let r = idrows.borrow();
                        match r.meta.recipe_of(i) {
                            None => true,
                            Some(rc) => self.build_recipe(rc, &cur_ids, &mut recipe_row),
                        }
                    };
                    if !built {
                        // (its changes did not apply after all: the successors of the state are found
                        // again, each with its row, in the same order, and this one is taken again)
                        let fill = || self.fill_state(&s, &s_full, sid);
                        if let Err(e) = self.successors_ids(&s, Some(&fill), &mut cur_ids, &idrows, None) {
                            return self.failed(&e, None, self.trace_to(sid), sid);
                        }
                        assert_eq!(idrows.borrow().len(), succ_act.len(), "the successors of a state, found again");
                        self.id_fingerprints(&s, &cur_ids, &pterms, &idrows.borrow(), &mut row_fps);
                        next = i;
                        continue;
                    }
                    self.generated += 1;
                    let r = idrows.borrow();
                    let row: &[crate::hashcons::Id] = r.row(i, nv).unwrap_or(&recipe_row);
                    if seen {
                        // (only an action property looks at this step)
                        ev.stats.generated.set(self.generated as i64);
                        self.set_level(lvl);
                        let res = self.step_holds_ids(&s, &|| self.fill_state(&s, &s_full, sid), None, &mut stepbuf, (&cur_ids, row, &r), |p, t| self.step_holds_one(p, &s, t, sid, ai, -1, false));
                        if let Some(res) = res.and_then(|res| self.go_on(res, sid, events)) {
                            return res;
                        }
                        continue;
                    }
                    // (the invariants and constraints are asked about by ids; the values are those the
                    // state is kept with)
                    keyed = (!m.invariants.is_empty() || !m.constraints.is_empty() && !self.constraints_paused()) && r.interned(i, nv, &mut key_row);
                    let ids = if keyed { &key_row } else { row };
                    // (with debug assertions an invariant known to hold is evaluated all the same)
                    let quiet = m.invariants.is_empty() || self.invariants_known(Some(&cur_ids), ids, &[]) && !cfg!(debug_assertions);
                    // (the constraints likewise; when they are not known they are evaluated below, on the
                    // state built)
                    cons_known = if m.constraints.is_empty() { Some(true) } else { self.constraints_known(&cur_ids, ids) };
                    let debug = cfg!(debug_assertions) && !m.constraints.is_empty();
                    if cons_known == Some(false) && quiet && !props && !debug {
                        // outside the constraints, and its invariants are known to hold: nothing to do
                        continue;
                    }
                    let quiet = quiet && cons_known == Some(true) && !debug;
                    match row_fps[i] {
                        Some(fp) if quiet => {
                            // a new state that nothing looks at, or whose invariants are known to hold
                            // (`invariants_known`): no values are built for it
                            self.fps.put(fp, self.set_id());
                            self.store.push_row(ids, &r);
                            self.states.push(self.empty.clone());
                            self.note_state(lvl + 1, Some((sid, ai)), fp);
                            if lvl + 1 > self.depth {
                                self.depth = lvl + 1;
                                ev.stats.diameter.set(self.depth as i64);
                            }
                            fresh += 1;
                            ev.stats.distinct.set(self.states.len() as i64);
                            ev.stats.queue.set(self.states.len() as i64 - self.head as i64);
                            if props {
                                ev.stats.generated.set(self.generated as i64);
                                self.set_level(lvl);
                                let id = self.states.len() as i64 - 1;
                                let res = self.step_holds_ids(&s, &|| self.fill_state(&s, &s_full, sid), None, &mut stepbuf, (&cur_ids, row, &r), |p, t| self.step_holds_one(p, &s, t, sid, ai, id, true));
                                if let Some(res) = res.and_then(|res| self.go_on(res, sid, events)) {
                                    return res;
                                }
                            }
                            continue;
                        }
                        Some(fp) => known_fp = Some(fp),
                        None => {}
                    }
                    StateData::new(row.iter().map(|&x| r.value(x)).collect())
                } else if flat {
                    self.generated += 1;
                    let row = &rows[i * nv..(i + 1) * nv];
                    match self.row_fingerprint(&s, &pterms, row) {
                        // seen before: only an action property looks at this successor, in a state that
                        // is used again for the next one (unless something has kept it)
                        Ok(fp) if self.fps.contains(fp) => {
                            if !m.implied_actions.is_empty() {
                                if Rc::strong_count(&stepbuf) > 2 {
                                    stepbuf = StateData::blank(nv);
                                }
                                stepbuf.refill_from(row);
                                ev.stats.generated.set(self.generated as i64);
                                self.set_level(lvl);
                                if let Some(r) = self.step_holds(&s, &stepbuf, sid, ai, -1, false).and_then(|r| self.go_on(r, sid, events)) {
                                    return r;
                                }
                            }
                            continue;
                        }
                        Ok(fp) => known_fp = Some(fp),
                        Err(_) => {} // reported below, as when every successor is a state
                    }
                    StateData::new(row.to_vec())
                } else {
                    self.generated += 1;
                    succs[i].clone()
                };
                ev.stats.generated.set(self.generated as i64);
                let mut in_model = true;
                let mut unseen = true;
                let mut id: i64 = -1;
                // the VIEW of the state cannot be evaluated
                let mut no_fp = false;
                let step: R<()> = (|| {
                    self.set_level(lvl + 1);
                    // (with debug assertions constraints known are evaluated all the same)
                    in_model = match cons_known {
                        Some(known) if !cfg!(debug_assertions) => known,
                        _ if idmode && cons_known.is_none() => {
                            let r = idrows.borrow();
                            self.eval_constraints(&t, Some(if keyed { &key_row } else { r.row(i, nv).unwrap_or(&recipe_row) }))?
                        }
                        _ => self.eval_constraints(&t, None)?,
                    };
                    assert!(cons_known.is_none_or(|k| k == in_model), "a state known to satisfy the constraints or not does otherwise");
                    self.set_level(lvl);
                    if in_model {
                        for c in &m.action_constraints {
                            if !self.eval_pred(c, &s, Some(&t))? {
                                in_model = false;
                                break;
                            }
                        }
                    }
                    self.set_level(lvl + 1);
                    if in_model {
                        let fp = match known_fp {
                            Some(fp) => fp,
                            None => self.fingerprint(&t).inspect_err(|_| no_fp = true)?,
                        };
                        let nid = self.states.len();
                        match self.fps.put(fp, self.set_id()) {
                            None => {
                                id = nid as i64;
                                if idmode {
                                    let r = idrows.borrow();
                                    let row = if keyed { &key_row } else { r.row(i, nv).unwrap_or(&recipe_row) };
                                    self.store.push_row(row, &r);
                                    self.states.push(self.empty.clone());
                                } else if late {
                                    // (a search on ids: the state as a row all the same)
                                    canon_state(&t, nv).with(|v| self.store.push_values(v));
                                    self.states.push(self.empty.clone());
                                } else if let Some(st) = &mut self.ext {
                                    st.push(&t, sid as u32, ai as i32).or_else(store_failed)?;
                                    self.states.push(self.empty.clone());
                                } else if self.rows {
                                    debug_assert_eq!(self.store.count(), nid);
                                    t.with(|v| self.store.push_values(v));
                                    self.states.push(self.empty.clone());
                                } else if self.plans.as_ref().is_some_and(|p| p.caching_now()) {
                                    // a new state keeps canonical values (`hashcons`): shared with every
                                    // other state that has them, and found by id in the step cache
                                    self.states.push(canon_state(&t, nv));
                                } else {
                                    // (nothing would look its values up by id: interning them costs ~5%
                                    // of the search; the step cache interns a state it meets later)
                                    self.states.push(t.clone());
                                }
                                self.log_state(sid as u32, &t);
                                self.note_state(lvl + 1, Some((sid, ai)), fp);
                                if lvl + 1 > self.depth {
                                    self.depth = lvl + 1;
                                    ev.stats.diameter.set(self.depth as i64);
                                }
                                fresh += 1;
                                ev.stats.distinct.set(self.states.len() as i64);
                                ev.stats.queue.set(self.states.len() as i64 - self.head as i64);
                            }
                            Some(ex) => {
                                unseen = false;
                                id = ex as i64;
                            }
                        }
                        if let Some(b) = &mut self.bits {
                            // (the class of the step: see `LiveBits`)
                            let before = if b.real && b.seen.seen(id as u64) { (0..b.to.len()).find(|&i| b.to[i] == id as u32 && crate::liveness::same_state(&step_states[i], &t)) } else { None };
                            let class = if b.real { before.unwrap_or(b.to.len()) } else { 0 };
                            b.to.push(id as u32);
                            b.act.push(ai as u32);
                            b.aux.push(b.plan.step_word(&s, &t, ai) | class as u64);
                            if b.plan.view {
                                let mut b = self.bits.take().unwrap();
                                b.plan.eval_step(self, &t, &mut b.srow);
                                self.bits = Some(b);
                            }
                            if keep_steps {
                                step_states.push(t.clone());
                            }
                        } else if record {
                            self.steps.push(id as u32, ai as u32);
                            self.steps.push_real(|| t.clone());
                        }
                    }
                    Ok(())
                })();
                if let Err(e) = step {
                    // (after a failure of the state store the states of a trace cannot be read back)
                    if self.ext.as_ref().is_some_and(|st| st.failed().is_some()) {
                        return self.error(self.describe_err(&e, true), None);
                    }
                    // (TLC prints a state by its fingerprint, and has none for this one)
                    let trace = if no_fp { self.trace_to(sid) } else { self.trace_plus(sid, &t, ai, -1) };
                    return self.failed(&e, None, trace, sid);
                }
                if unseen {
                    // (the search on ids: an invariant known to hold in this state is not evaluated)
                    let rows = idrows.borrow();
                    let ids = if idmode { Some(if keyed { &key_row } else { rows.row(i, nv).unwrap_or(&recipe_row) }) } else { None };
                    if let Some((ii, res)) = self.broken_invariant(&t, ids) {
                        let inv = &m.invariants[ii];
                        match res {
                            Err(e) => {
                                let text = format!("Evaluating invariant {} failed.\n{}", inv.name, self.describe_err(&e, false));
                                let mut r = self.failed(&e, Some((text, 2111, 76)), self.trace_plus(sid, &t, ai, id), sid);
                                if !in_model && r.redo.is_some() {
                                    r.call_stack = Some(self.nested_expressions(inv, &t, None));
                                }
                                if in_model {
                                    r.queue = r.queue.saturating_sub(1); // the new state has not been enqueued yet
                                }
                                return r;
                            }
                            Ok(_) => {
                                let mut r = self.violation("invariant", inv, sid, &t, ai, id);
                                if in_model {
                                    r.queue = r.queue.saturating_sub(1);
                                }
                                if let Some(r) = self.go_on(r, sid, events) {
                                    return r;
                                }
                            }
                        }
                    }
                    if self.opts.watch.as_ref().is_some_and(|w| w.should_stop()) {
                        self.sync_stats();
                        return self.result("cancelled");
                    }
                }
                self.set_level(lvl);
                let res = if idmode && props {
                    let r = idrows.borrow();
                    let row = r.row(i, nv).unwrap_or(&recipe_row);
                    self.step_holds_ids(&s, &|| self.fill_state(&s, &s_full, sid), Some(&t), &mut stepbuf, (&cur_ids, row, &r), |p, t| self.step_holds_one(p, &s, t, sid, ai, id, in_model && unseen))
                } else {
                    self.step_holds(&s, &t, sid, ai, id, in_model && unseen)
                };
                if let Some(r) = res.and_then(|r| self.go_on(r, sid, events)) {
                    return r;
                }
            }
            if let Some(e) = failed {
                return match *e {
                    Fail::Check { status, message } => {
                        let mut r = self.result(status);
                        r.message = Some(message);
                        r.trace = Some(self.trace_to(sid));
                        r.queue = (self.states.len() - self.head) as u64;
                        if status == "incomplete" {
                            r.generated += 1; // (TLC counts the successor before it looks at it)
                        }
                        r
                    }
                    ref other => self.failed(other, None, self.trace_to(sid), sid),
                };
            }
            self.note_outdeg(fresh);
            let dead = succ_act.is_empty() && self.opts.check_deadlock;
            // state `sid` is expanded: does it complete a counterexample to a safety-shaped temporal
            // property? (par.rs: the same call in the merge.) TLC reports a deadlock first and then this.
            let mut also = None;
            if self.onfly.is_some() {
                self.sync_stats();
                match crate::liveness::expanded(self, sid) {
                    Some(r) if !dead => return r,
                    Some(r) if r.status == "liveness" => also = Some(Box::new(r)),
                    _ => {}
                }
            }
            if dead {
                let mut r = self.result("deadlock");
                r.trace = Some(self.trace_to(sid));
                r.also = also;
                return r;
            }
            if let Some(mut b) = self.bits.take() {
                // state `sid` is expanded: the predicates of the temporal properties in it and on its
                // steps (par.rs: the workers evaluate them, the merge makes the same call)
                #[cfg(debug_assertions)]
                b.plan.verify(self, &s, &step_states, &b.act, &b.aux);
                b.plan.eval_state(self, &s, &mut b.row);
                b.state_done(sid);
                self.bits = Some(b);
            }
            if self.lean {
                if idmode {
                    self.store.release(sid + 1);
                } else {
                    self.states.release(sid + 1);
                }
            }
            if sid & 1023 == 0 {
                // anabasis: every 1024 expanded states of the one-worker search
                if let Some(r) = self.stopped() {
                    return r;
                }
                events.progress(self.depth, self.generated, self.states.len() as u64, (self.states.len() - self.head) as u64);
            }
        }
        self.sync_stats();
        self.result("ok")
    }
}

/// Which leaves of the enumeration of the initial states to go on with. A leaf is a point at which
/// every variable has just got a value: what follows it (the rest of the initial predicate, which is
/// evaluated, and the state) depends on nothing that follows another leaf, and the leaves come in the
/// same order in every thread. So threads that each go on with some of them find, together, the
/// states one thread finds, and in that order once the leaves are put back in order (`par.rs`,
/// `init_enum`).
pub(crate) struct Leaves<'a> {
    /// leaves met so far
    pub n: Cell<u64>,
    /// in what follows a leaf (until the enumeration comes back to it)
    open: Cell<bool>,
    /// whether to go on with the leaf of this number; an error ends the enumeration
    take: &'a dyn Fn(u64) -> R<bool>,
}
impl<'a> Leaves<'a> {
    #[cfg_attr(target_arch = "wasm32", allow(dead_code))]
    pub fn new(take: &'a dyn Fn(u64) -> R<bool>) -> Leaves<'a> {
        Leaves { n: Cell::new(0), open: Cell::new(false), take }
    }
}

/// One enumeration of the initial states (`Checker::each_init_of`).
struct InitEnum<'a> {
    ev: &'a Evaluator,
    model: &'a Model,
    nvars: usize,
    plans: Option<&'a crate::compile::InitPlans>,
    leaves: Option<&'a Leaves<'a>>,
    buf: &'a StateRef,
    tally: Option<&'a RefCell<Vec<[u64; 2]>>>,
    /// `held`: the conjuncts of a part, by the part's address
    parts: RefCell<std::collections::HashMap<usize, Rc<[usize]>>>,
    /// `given`, by the part's address
    given: RefCell<Vec<(usize, Rc<[usize]>)>>,
    /// the conjuncts of the invariants (in no context), by address
    invs: std::cell::OnceCell<std::collections::HashSet<usize>>,
}
impl InitEnum<'_> {
    /// `f`, unless this is a leaf (see `Leaves`) that is not taken.
    #[inline]
    fn leaf(&self, f: &mut dyn FnMut() -> R<()>) -> R<()> {
        crate::eval::cancel_point()?; // anabasis
        match self.leaves {
            Some(l) if !l.open.get() && self.ev.n_assigned.get() == self.nvars as i64 => {
                let i = l.n.get();
                l.n.set(i + 1);
                if !(l.take)(i)? {
                    return Ok(());
                }
                l.open.set(true);
                let r = f();
                l.open.set(false);
                r
            }
            _ => f(),
        }
    }

    /// `Evaluator::enumerate` of `e`, except that a part of the predicate met once every variable
    /// has a value is evaluated by its plan where it has one (`InitPlans::run_init`). It takes the steps
    /// `enumerate` takes down to such a part, conjunctions and definitions without parameters, and
    /// leaves the rest to it.
    fn walk(&self, plans: &crate::compile::InitPlans, e: N, ctx: &C, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        let ev = self.ev;
        if ev.n_assigned.get() == self.nvars as i64 {
            return self.leaf(&mut || {
                if ctx.is_none() && !e.is_k(K::Cdot) {
                    if let Some(b) = plans.run_init(ev, e, self.buf, self.nvars) {
                        if b {
                            return self.held(e, k);
                        }
                        ev.init_unsat.set(ev.init_unsat.get() + 1);
                        return Ok(());
                    }
                }
                ev.enumerate(e, ctx, k)
            });
        }
        match &e.e {
            E::Op(K::And, a) => self.conj(plans, a, 0, ctx, k),
            E::App { args, r, .. } if args.is_empty() && ctx.is_none() && crate::compile::init_body(r.get()).is_some() => match ev.expand_app(e, ctx)? {
                Some((b, c)) => self.walk(plans, b, &c, k),
                None => ev.enumerate(e, ctx, k),
            },
            // a part that gives variables their values (`num \in [Procs -> Nat]`): it holds wherever the
            // enumeration goes on from it, with the values given so far, and reads no variable given later
            _ if ctx.is_none() => {
                let parts = self.given(e);
                // (most models: no invariant has such a part)
                if parts.is_empty() {
                    return ev.enumerate(e, ctx, k);
                }
                ev.enumerate(e, ctx, &mut || {
                    let n = ev.init_held.borrow().len();
                    ev.init_held.borrow_mut().extend_from_slice(&parts);
                    let r = k();
                    ev.init_held.borrow_mut().truncate(n);
                    r
                })
            }
            _ => ev.enumerate(e, ctx, k),
        }
    }
    /// `parts_of` a part that gives variables their values, those only that are conjuncts of an invariant.
    fn given(&self, e: N) -> Rc<[usize]> {
        let id = e as *const Node as usize;
        // (a few parts, asked for at every step of the enumeration)
        if let Some((_, p)) = self.given.borrow().iter().find(|(n, _)| *n == id) {
            return p.clone();
        }
        let invs = self.invs.get_or_init(|| {
            let mut out = vec![];
            for p in &self.model.invariants {
                crate::stepmemo::conjuncts(self.ev, p.e, &p.ctx, 0, &mut out);
            }
            out.iter().filter(|(_, c)| c.is_none()).map(|(n, _)| *n as *const Node as usize).collect()
        });
        let p: Rc<[usize]> = self.parts_of(e).iter().copied().filter(|n| invs.contains(n)).collect();
        self.given.borrow_mut().push((id, p.clone()));
        p
    }
    /// The conjuncts of the part `e` (in no context), by address.
    fn parts_of(&self, e: N) -> Rc<[usize]> {
        let id = e as *const Node as usize;
        self.parts.borrow_mut().entry(id).or_insert_with(|| {
            let mut out = vec![];
            crate::stepmemo::conjuncts(self.ev, e, &None, 0, &mut out);
            out.iter().filter(|(_, c)| c.is_none()).map(|(n, _)| *n as *const Node as usize).collect()
        }).clone()
    }
    /// `k` with the conjuncts of `e`, found to hold in the state as it is, noted in `init_held`.
    fn held(&self, e: N, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        let parts = self.parts_of(e);
        let n = self.ev.init_held.borrow().len();
        self.ev.init_held.borrow_mut().extend_from_slice(&parts);
        let r = k();
        self.ev.init_held.borrow_mut().truncate(n);
        r
    }
    fn conj(&self, plans: &crate::compile::InitPlans, a: &'static [Node], i: usize, ctx: &C, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        if i == a.len() {
            return k();
        }
        if i == a.len() - 1 {
            return self.walk(plans, &a[i], ctx, k);
        }
        self.walk(plans, &a[i], ctx, &mut || self.conj(plans, a, i + 1, ctx, &mut *k))
    }

    /// The initial predicates from the `i`th on. `done`: the one that completed the state, if any.
    fn go(&self, i: usize, done: Option<usize>, each: &mut dyn FnMut(StateRef) -> R<()>) -> R<()> {
        self.leaf(&mut || self.go0(i, done, &mut *each))
    }
    fn go0(&self, i: usize, done: Option<usize>, each: &mut dyn FnMut(StateRef) -> R<()>) -> R<()> {
        let (ev, model, nvars, buf, tally) = (self.ev, self.model, self.nvars, self.buf, self.tally);
        let preds = &model.inits;
        if i == preds.len() {
            if (0..nvars).any(|k| buf.is_undef(k)) {
                let mut missing: Vec<String> = model.vars.iter().enumerate().filter(|(j, _)| buf.is_undef(*j)).map(|(_, d)| d.name.to_string()).collect();
                missing.sort();
                let many = missing.len() > 1;
                return Err(Box::new(Fail::Check {
                    status: "init-error",
                    message: format!(
                        "current state is not a legal state\nWhile working on the initial state:\nThe variable{} {} {} not assigned a value by the initial predicate.",
                        if many { "s" } else { "" },
                        missing.join(", "),
                        if many { "are" } else { "is" }
                    ),
                }));
            }
            if let Some(t) = tally {
                t.borrow_mut()[done.unwrap_or(i - 1)][0] += 1;
            }
            let (assigned, depth) = (ev.n_assigned.get(), ev.call_depth.get());
            let r = each(StateData::new(buf.snapshot(nvars)));
            // the enumeration goes on in the state it was building
            ev.set_state(buf, None);
            ev.init_mode.set(true);
            ev.prime_depth.set(0);
            ev.n_assigned.set(assigned);
            ev.call_depth.set(depth);
            ev.init_unsat.set(0);
            return r;
        }
        // (what was counted up to here belongs to the predicate that completed the state, or to this one)
        let me = done.unwrap_or(i);
        let note = |to: usize| {
            if let Some(t) = tally {
                t.borrow_mut()[to][1] += ev.init_unsat.take();
            }
        };
        let mut next = || {
            note(me);
            let done = done.or_else(|| (ev.n_assigned.get() == nvars as i64).then_some(i));
            self.go(i + 1, done, &mut *each)
        };
        let r = match self.plans {
            Some(p) => self.walk(p, preds[i].e, &preds[i].ctx, &mut next),
            None => ev.enumerate(preds[i].e, &preds[i].ctx, &mut next),
        };
        note(me);
        r
    }
}
