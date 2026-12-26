//! Parallel breadth-first search (`-workers N`).
//!
//! Values, the syntax tree and the evaluator are single-threaded (`Rc`, `Cell`), so the workers share
//! nothing but bytes: every worker thread builds its own copy of the model, and states cross threads
//! in a serialized form (string and model-value ids are process-wide, see `intern`).
//!
//! The search stays level-synchronised and its result is the one of the sequential search, state for
//! state. One level at a time:
//!
//! 1. The workers take chunks of the level in increasing order. For every state they compute the
//!    successors, constraints and fingerprints exactly as the sequential loop does, look the
//!    fingerprints up in the fingerprint set (frozen while the workers run), and evaluate the
//!    invariants of every successor that may be new. They report, per state and in successor order,
//!    the candidates for new states.
//! 2. The main thread merges the reports in state order: the first occurrence of a fingerprint gets the
//!    next state id, as in the sequential search, so ids, parents, counts, depth and the state graph
//!    are identical to a one-worker run.
//!
//! Whatever is not this plain path is not handled here at all. When a worker meets a violation, an
//! error, a deadlock, or an operator whose effect depends on the order of exploration (Print, TLCSet,
//! TLCGet of a register or a statistic, RandomElement, I/O, a string that does not exist yet ...), it
//! reports the position of that state and stops; the workers never print, write or decide anything.
//! The level is merged up to that state and the sequential loop of `Checker::search` takes over from
//! exactly there: it re-expands the state and reports what it finds, with its own code. After an
//! order-dependent operator it finishes the level, so that every such effect happens in the sequential
//! order, and the next level goes to (fresh) workers again; the third time the search stays sequential
//! and says so. (With `-continue` a violation stops no worker: see `stops`.)
//!
//! The candidates for initial states are dealt with in the same way (`Par::init`).
//!
//! States found by a parallel level exist as bytes only; `Checker::state_at` rebuilds one when it is
//! read, and those of a state graph that is going to be read (`-dump`, liveness) become rows (`to_rows`).
//!
//! Test hooks (environment): EVERYSTATE_PAR_MIN, EVERYSTATE_PAR_CHUNK (see `cli::par_config`) and
//! EVERYSTATE_PAR_DEBUG (a summary of what the workers did, on standard error).
use crate::checker::{Checker, Events, FpSet, ParConfig, NO_PARENT};
use crate::codec::*;
use crate::eval::{set_stack_limit, StateData, StateRef};
use crate::host::Host;
use crate::intern::*;
use crate::model::{build_model, Model, Pred};
use crate::value::*;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::Hasher as StdHasher;
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;


/// Consecutive states in serialized form: state `base + i` is `bytes[offs[i]..offs[i + 1]]`; or, in
/// numbered form (`nums`), the numbers of its variables' values (`Dict`), `nv` per state.
pub struct Batch {
    base: usize,
    offs: Vec<usize>,
    bytes: Vec<u8>,
    nums: Option<(usize, Vec<u32>)>,
    /// numbered form: the worker that found the states, by runs (first state of the run, worker); it
    /// has their values (see `Job::mine`)
    found_by: Vec<(usize, u32)>,
}
impl Batch {
    fn new(base: usize) -> Batch {
        Batch { base, offs: vec![0], bytes: Vec::new(), nums: None, found_by: vec![] }
    }
    fn numbered(base: usize, nv: usize) -> Batch {
        Batch { base, offs: vec![], bytes: Vec::new(), nums: Some((nv, Vec::new())), found_by: vec![] }
    }
    fn len(&self) -> usize {
        match &self.nums {
            Some((nv, r)) => r.len() / (*nv).max(1),
            None => self.offs.len() - 1,
        }
    }
    fn get(&self, i: usize) -> &[u8] {
        &self.bytes[self.offs[i]..self.offs[i + 1]]
    }
    /// The numbers of state `base + i` (numbered form).
    fn nums(&self, i: usize) -> Option<&[u32]> {
        self.nums.as_ref().map(|(nv, r)| &r[i * nv..(i + 1) * nv])
    }
}

/// Numbers for the values of variables, shared by the threads of a parallel search (id mode): a value
/// gets one the first time a thread sends it, and is kept as its encoding (`ser_var`). A state then
/// crosses threads as one number per variable, and a worker that has met a number knows its value by
/// it (`Nums`). Booleans and small integers are their own numbers (the immediate ids of `hashcons`).
pub struct Dict {
    shards: Box<[std::sync::Mutex<DictShard>]>,
}
/// The encodings lie one after the other in blocks, not in an allocation each: they are kept to the
/// end, and among the allocations of the thread that sent them they would keep in use the pages that
/// the values it lets go leave (`Nums::end_level`).
#[derive(Default)]
struct DictShard {
    blocks: Vec<Vec<u8>>,
    /// by index: the block and the place in it of the encoding (which starts with its length)
    at: Vec<(u32, u32)>,
    /// open addressing over the indices: 32 bits of the hash and the index + 1 (0: empty)
    slots: Vec<(u32, u32)>,
}
const DICT_SHARDS: u32 = 64;
/// the size of the first block of a shard; each block is twice the one before, up to `DICT_BLOCK_MAX`
const DICT_BLOCK: usize = 1 << 10;
const DICT_BLOCK_MAX: usize = 1 << 18;
impl DictShard {
    fn get(&self, i: usize) -> &[u8] {
        let (k, o) = self.at[i];
        let b = &self.blocks[k as usize][o as usize..];
        let mut pos = 0;
        let len = get_u(b, &mut pos) as usize;
        &b[..pos + len]
    }
    /// Where the encoding `b`, whose hash is `h`, is: its index, or else the slot for it.
    fn find(&self, b: &[u8], h: u32) -> Result<usize, usize> {
        let mask = self.slots.len() - 1;
        let mut j = h as usize & mask;
        loop {
            let (g, x) = self.slots[j];
            if x == 0 {
                return Err(j);
            }
            if g == h && self.get(x as usize - 1) == b {
                return Ok(x as usize - 1);
            }
            j = (j + 1) & mask;
        }
    }
    /// The index of the encoding `b`, whose hash is `h`, which is added if it is not here.
    fn index(&mut self, b: &[u8], h: u32) -> usize {
        if self.at.len() * 2 >= self.slots.len() {
            let cap = (self.slots.len() * 2).max(16);
            let old = std::mem::replace(&mut self.slots, vec![(0, 0); cap]);
            for e in old.into_iter().filter(|e| e.1 != 0) {
                let mut j = e.0 as usize & (cap - 1);
                while self.slots[j].1 != 0 {
                    j = (j + 1) & (cap - 1);
                }
                self.slots[j] = e;
            }
        }
        let j = match self.find(b, h) {
            Ok(i) => return i,
            Err(j) => j,
        };
        if self.blocks.last().is_none_or(|l| l.capacity() - l.len() < b.len()) {
            let cap = (DICT_BLOCK << self.blocks.len().min(16)).min(DICT_BLOCK_MAX).max(b.len());
            self.blocks.push(Vec::with_capacity(cap));
        }
        let k = self.blocks.len() - 1;
        let i = self.at.len();
        self.at.push((k as u32, self.blocks[k].len() as u32));
        self.blocks[k].extend_from_slice(b);
        self.slots[j] = (h, i as u32 + 1);
        i
    }
}
impl Dict {
    fn new() -> Dict {
        Dict { shards: (0..DICT_SHARDS).map(|_| Default::default()).collect() }
    }
    /// The number of the value encoded as `b` (`ser_var`), if it has one.
    fn known(&self, b: &[u8]) -> Option<u32> {
        let mut h = Fx(0);
        h.write(b);
        let h = h.finish();
        let k = (h >> 40) as u32 % DICT_SHARDS;
        let sh = self.shards[k as usize].lock().unwrap();
        if sh.slots.is_empty() {
            return None;
        }
        let i = sh.find(b, h as u32).ok()? as u32;
        Some(i * DICT_SHARDS + k)
    }
    /// The number of the value encoded as `b` (`ser_var`).
    fn number(&self, b: &[u8]) -> u32 {
        let mut h = Fx(0);
        h.write(b);
        let h = h.finish();
        let k = (h >> 40) as u32 % DICT_SHARDS;
        let i = self.shards[k as usize].lock().unwrap().index(b, h as u32) as u32;
        assert!(i < 1 << 24, "parallel search: more than 2^30 distinct values of variables");
        i * DICT_SHARDS + k
    }
    /// Appends the encoding of the value numbered `x` (`ser_var`).
    fn encode(&self, x: u32, out: &mut Vec<u8>) {
        if crate::hashcons::is_immediate(x) {
            ser_var(&crate::hashcons::value(x), out, &mut vec![]);
        } else {
            out.extend_from_slice(self.shards[(x % DICT_SHARDS) as usize].lock().unwrap().get((x / DICT_SHARDS) as usize));
        }
    }
    /// The value numbered `x`.
    fn value(&self, de: &mut De, x: u32) -> Value {
        if crate::hashcons::is_immediate(x) {
            return crate::hashcons::value(x);
        }
        let sh = self.shards[(x % DICT_SHARDS) as usize].lock().unwrap();
        let b = sh.get((x / DICT_SHARDS) as usize);
        let mut pos = 0;
        let _len = get_u(b, &mut pos);
        de.value(b, &mut pos)
    }
}
/// The candidates of `out` from `mark` on that were written as encodings (`ser_state`), as numbers.
fn number_encodings(dict: &Dict, out: &mut ChunkOut, mark: (usize, usize, usize), nv: usize) {
    if out.bytes.len() == mark.1 {
        return;
    }
    let mut off = mark.1;
    for e in &out.ent[mark.0..] {
        if e.kind != CAND || e.len == 0 {
            continue;
        }
        let b = &out.bytes[off..off + e.len as usize];
        let mut pos = 0;
        for _ in 0..nv {
            let start = pos;
            let len = get_u(b, &mut pos) as usize;
            pos += len;
            out.nums.push(dict.number(&b[start..pos]));
        }
        off += e.len as usize;
    }
    out.bytes.truncate(mark.1);
}
/// A thread's side of `Dict`: the ids of the values it has met by number and back.
#[derive(Default)]
struct Nums {
    /// per shard, by index: the id + 1 (0: not met)
    ids: Vec<Vec<u32>>,
    /// by id: the number + 1 (0: not met)
    nums: Vec<u32>,
    /// by id: the level (`level`) in which the value last came or went by its number
    met: Vec<u32>,
    /// the numbered levels of this thread so far
    level: u32,
    /// the ids met in the level before this one and in this one, each once
    before: Vec<crate::hashcons::Id>,
    now: Vec<crate::hashcons::Id>,
    /// how many values the table of `hashcons` had at the start of the level before this one and of
    /// this one
    had: (usize, usize),
    /// how many values were let go at the end of the level before this one, and how many the table
    /// had built again by then (`hashcons::revived`)
    let_go: u64,
    revived: u64,
    /// the levels at whose end nothing is let go: those still to come, and how many it was last
    pause: u32,
    wait: u32,
}
impl Nums {
    /// The value with id `id` came or went by its number in this level.
    #[inline]
    fn meet(&mut self, id: crate::hashcons::Id) {
        let m = &mut self.met[id as usize];
        if *m != self.level {
            *m = self.level;
            self.now.push(id);
        }
    }
    /// The end of a numbered level. The values that were met in the level before it and not in this
    /// one are let go: the table of `hashcons` keeps their ids and builds them again from `dict` (the
    /// one of every level of this thread) if they are asked for. Most are values of states of an
    /// earlier level that no later state has (a set that only grows), and every worker would keep its
    /// own copy of them to the end.
    ///
    /// A value that comes back costs a decoding. When a quarter of what one level let go was built
    /// again in the next (a variable that goes back and forth between few values), nothing is let go
    /// for a while, twice as long each time.
    fn end_level(&mut self, dict: &Arc<Dict>, tmp: &mut Vec<u8>, out: &mut Vec<u8>) {
        if self.level == 0 {
            let (dict, mut de) = (dict.clone(), De::default());
            crate::hashcons::set_source(Box::new(move |x| dict.value(&mut de, x)));
        }
        let revived = crate::hashcons::revived();
        if (revived - self.revived) * 4 > self.let_go {
            self.wait = (self.wait * 2).clamp(1, 1 << 16);
            self.pause = self.wait;
        } else if self.let_go > 0 {
            self.wait = 0;
        }
        self.revived = revived;
        self.let_go = 0;
        let len = crate::hashcons::len() + 1;
        if self.pause > 0 {
            self.pause -= 1;
        } else {
            for &id in &self.before {
                if self.met[id as usize] != self.level {
                    self.let_go += crate::hashcons::release(id, self.nums[id as usize] - 1) as u64;
                }
            }
            // The values interned in the level before this one that have no number here and that
            // nothing holds: mostly those of successors that were not new (interned to ask a memo
            // about them). Such a value is the value of a variable in a state some thread found, so
            // it has a number; one that has none (a part of a value, a key of the step cache) stays.
            for id in self.had.0 as u32..self.had.1 as u32 {
                if self.nums.get(id as usize).is_some_and(|&x| x != 0) || !crate::hashcons::alone(id) {
                    continue;
                }
                out.clear();
                if !ser_var(&crate::hashcons::value(id), out, tmp) {
                    continue;
                }
                if let Some(x) = dict.known(out) {
                    self.note(x, id);
                    self.let_go += crate::hashcons::release(id, x) as u64;
                }
            }
        }
        self.had = (self.had.1.max(1), len);
        self.before.clear();
        std::mem::swap(&mut self.before, &mut self.now);
        self.level += 1;
    }
    fn note(&mut self, x: u32, id: crate::hashcons::Id) {
        let (k, i) = ((x % DICT_SHARDS) as usize, (x / DICT_SHARDS) as usize);
        if self.ids.len() <= k {
            self.ids.resize(DICT_SHARDS as usize, vec![]);
        }
        if self.ids[k].len() <= i {
            self.ids[k].resize(i + 1, 0);
        }
        self.ids[k][i] = id + 1;
        let j = id as usize;
        if self.nums.len() <= j {
            self.nums.resize(j + 1, 0);
            // (no level has this number: met in none)
            self.met.resize(j + 1, u32::MAX);
        }
        self.nums[j] = x + 1;
        self.meet(id);
    }
    /// The id of the value numbered `x` on this thread (interning it); None when it cannot be interned.
    #[inline]
    fn id(&mut self, dict: &Dict, de: &mut De, x: u32) -> Option<crate::hashcons::Id> {
        if crate::hashcons::is_immediate(x) {
            return Some(x);
        }
        let (k, i) = ((x % DICT_SHARDS) as usize, (x / DICT_SHARDS) as usize);
        if let Some(&y) = self.ids.get(k).and_then(|v| v.get(i)) {
            if y != 0 {
                self.meet(y - 1);
                return Some(y - 1);
            }
        }
        let id = crate::hashcons::id(&dict.value(de, x))?;
        self.note(x, id);
        Some(id)
    }
    /// The number of the value with id `id` on this thread; None when it cannot be encoded.
    #[inline]
    fn num(&mut self, dict: &Dict, id: crate::hashcons::Id, tmp: &mut Vec<u8>, out: &mut Vec<u8>) -> Option<u32> {
        if crate::hashcons::is_immediate(id) {
            return Some(id);
        }
        if let Some(&y) = self.nums.get(id as usize) {
            if y != 0 {
                self.meet(id);
                return Some(y - 1);
            }
        }
        out.clear();
        if !ser_var(&crate::hashcons::value(id), out, tmp) {
            return None;
        }
        let x = dict.number(out);
        // (not remembered for a value with a string private to this worker: see `codec::new_code`)
        if !impure_pending() {
            self.note(x, id);
        }
        Some(x)
    }
}

// ---------- the workers ----------
const CAND: u8 = 0; // not in the fingerprint set, first occurrence in this worker: carries the state
const DUP: u8 = 1; // seen earlier in this level by the same worker
const SEEN: u8 = 2; // in the fingerprint set (a state of an earlier level): `fp` holds its id

/// One successor that the merge has to know about.
struct Ent {
    fp: u64,
    act: u32,
    kind: u8,
    /// length of its serialized state in `ChunkOut::bytes` (0 = not sent)
    len: u32,
}
#[derive(Clone)]
enum Event {
    /// a violation, an error or a deadlock: the sequential search reports it
    Check,
    /// anabasis: a worker met a multi-rule watched invariant violation; hand back to sequential
    /// search for deterministic distinct/generated counts without turning off workers for later levels.
    WatchHit,
    /// the state cannot be expanded by a worker; the reason
    Fallback(String),
}
/// What a worker reports for the states `start .. start + done` of a level.
struct ChunkOut {
    start: usize,
    done: usize,
    /// the worker
    by: u32,
    /// what stopped the worker at state `start + done`
    event: Option<Event>,
    /// per state: generated successors, number of entries in `ent`
    src: Vec<(u64, u32)>,
    ent: Vec<Ent>,
    bytes: Vec<u8>,
    /// id mode: the candidates by group of the fingerprint set (see `Claim`), (fingerprint, entry), in
    /// order
    by_group: Vec<Vec<(u64, u32)>>,
    /// id mode: the candidates as numbers (`Dict`), `nv` per entry, instead of `bytes`
    nums: Vec<u32>,
    /// temporal properties without the states (`LiveBits`): per state its row, and per entry the word
    /// of its step
    live: Vec<u8>,
    aux: Vec<u64>,
    /// under a VIEW: `LivePlan::eval_step` of the step of each entry
    slive: Vec<u8>,
    /// `-coverage`: the action of every successor generated, state after state, and per state where
    /// its successors end (`ChunkOut::acts_of`)
    acts: Vec<u32>,
    acts_end: Vec<u32>,
    /// a block of the enumeration of the initial states (`enumerate_init`): where the encoding of each
    /// state found ends in `bytes`
    cands: Vec<u32>,
    /// `-continue`: the numbers of the states with a step that violates something (`stops`)
    marked: Vec<usize>,
}
impl ChunkOut {
    /// How many states of each of `chunks` (by position, the first at state `pos` of the level) come
    /// before `p`, the first state a worker stopped at, and what stopped it there.
    fn upto<'a>(chunks: impl Iterator<Item = &'a ChunkOut>, mut pos: usize, p: usize) -> (Vec<usize>, Option<Event>) {
        let mut event = None;
        let mut upto = vec![];
        for c in chunks {
            if c.start + c.done == p && c.event.is_some() {
                event = c.event.clone();
            }
            let u = if c.start >= p { 0 } else { c.done.min(p - c.start) };
            if u > 0 {
                assert_eq!(c.start, pos, "parallel search: a part of the level is missing");
                pos += u;
            }
            upto.push(u);
        }
        assert_eq!(pos, p, "parallel search: a part of the level is missing");
        (upto, event)
    }
    /// `-coverage`: notes the actions of the successors of the state that has just been expanded.
    fn cover(&mut self, acts: impl Iterator<Item = u32>) {
        self.acts.extend(acts);
        self.acts_end.push(self.acts.len() as u32);
    }
    /// The actions of the successors of state `k` of the chunk (nothing without `-coverage`).
    fn acts_of(&self, k: usize) -> &[u32] {
        match self.acts_end.get(k) {
            Some(&end) => &self.acts[if k == 0 { 0 } else { self.acts_end[k - 1] as usize }..end as usize],
            None => &[],
        }
    }
}
/// Who found each fingerprint first in a level, as far as the workers can tell while they expand it
/// (id mode, `Par::level_ids`): fingerprint -> the smallest position (state of the level, successor)
/// it was found at so far. A worker that finds a fingerprint at a later position than one already
/// noted drops it: that is not the occurrence the sequential search meets first. (Only a shortcut: the
/// claim after the level decides; a fingerprint that finds no room here is a candidate.) A state
/// outside the constraints is noted as well, so that it is evaluated once in a level and not at every
/// occurrence.
struct Firsts {
    keys: Box<[std::sync::atomic::AtomicU64]>,
    /// the complement of the earliest position (0: none yet; zeroed memory is a table with nothing in it)
    at: Box<[std::sync::atomic::AtomicU64]>,
    mask: usize,
}
/// How far `Firsts::first` looks for a fingerprint's slot (a table that full makes candidates).
const FIRSTS_PROBES: usize = 32;
impl Firsts {
    fn new(cap: usize) -> Firsts {
        Firsts { keys: crate::checker::zeroed_u64(cap), at: crate::checker::zeroed_u64(cap), mask: cap - 1 }
    }
    /// Notes that `fp` was found at `at`; false when it was found at an earlier position already.
    #[inline]
    fn first(&self, fp: u64, at: u64) -> bool {
        let k = if fp == 0 { 0x9E37_79B9_7F4A_7C15 } else { fp };
        let mut i = (k as usize) & self.mask;
        for _ in 0..FIRSTS_PROBES {
            let mut cur = self.keys[i].load(Ordering::Acquire);
            if cur == 0 {
                cur = match self.keys[i].compare_exchange(0, k, Ordering::AcqRel, Ordering::Acquire) {
                    Ok(_) => k,
                    Err(x) => x,
                };
            }
            if cur == k {
                return !at > self.at[i].fetch_max(!at, Ordering::AcqRel);
            }
            i = (i + 1) & self.mask;
        }
        true
    }
}

struct Job {
    /// the states are the candidates for initial states, not a level
    init: bool,
    /// id mode: who found each fingerprint first (see `Firsts`)
    firsts: Option<Firsts>,
    /// id mode: the numbers of values (states cross threads as numbers)
    dict: Option<Arc<Dict>>,
    /// what the sequential search measured of the step cache (see `Plans::adopt`)
    verdicts: Arc<[crate::compile::Verdict]>,
    frontier: Arc<Batch>,
    /// the states of `frontier` to expand: all, or those on one side of a pause (`Par::paused`)
    span: Range<usize>,
    lvl: u32,
    chunk: usize,
    next: AtomicUsize,
    /// id mode: per worker, the chunks it takes first, in order: those of the states it found in the
    /// level before, whose values it has (any other worker decodes and interns them again). `taken`
    /// says which chunks a worker has; one with none of its own left takes the others' from the end of
    /// the level (`steal`: how many are left to look at from there). The order in which chunks are
    /// expanded decides nothing in id mode: `Firsts` and `Claim` go by position. Empty: in order.
    mine: Vec<Vec<u32>>,
    taken: Box<[std::sync::atomic::AtomicBool]>,
    steal: AtomicUsize,
    /// smallest position at which a worker stopped; states behind it are not expanded
    stop: AtomicUsize,
    fps: Arc<FpSet>,
    /// the enumeration of the initial states, shared out among this many workers (`enumerate_init`);
    /// 0 for a level
    parts: usize,
}
impl Job {
    fn new(init: bool, frontier: Arc<Batch>, lvl: u32, chunk: usize, firsts: Option<Firsts>, dict: Option<Arc<Dict>>, eng: &Engine) -> Job {
        // (id mode: a worker starts with the chunks of the states it found)
        let mine = if firsts.is_some() { Job::share(&frontier, chunk, eng.txs.len()) } else { vec![] };
        let chunks = mine.iter().map(|m| m.len()).sum();
        let taken = (0..chunks).map(|_| Default::default()).collect();
        Job { init, firsts, dict, verdicts: eng.verdicts.clone(), span: 0..frontier.len(), frontier, lvl, chunk, next: AtomicUsize::new(0), mine, taken, steal: AtomicUsize::new(chunks), stop: AtomicUsize::new(usize::MAX), fps: eng.fps.clone(), parts: 0 }
    }
    /// Who takes which chunks first (see `mine`): the worker that found the chunk's first state, or for
    /// states nobody found (a level the main thread searched), a stretch of the level.
    fn share(frontier: &Batch, chunk: usize, workers: usize) -> Vec<Vec<u32>> {
        let chunks = frontier.len().div_ceil(chunk);
        let mut mine = vec![vec![]; workers];
        let mut run = 0;
        for k in 0..chunks {
            while frontier.found_by.get(run + 1).is_some_and(|r| r.0 <= k * chunk) {
                run += 1;
            }
            let w = match frontier.found_by.get(run) {
                Some(r) => r.1 as usize,
                None => k * workers / chunks,
            };
            mine[w.min(workers - 1)].push(k as u32);
        }
        mine
    }
    /// anabasis: the start of the first chunk no worker has taken yet: every chunk before it is searched.
    fn untaken(&self) -> usize {
        let k = if self.mine.is_empty() { self.next.load(Ordering::Relaxed) } else { self.taken.iter().position(|t| !t.load(Ordering::Relaxed)).unwrap_or(self.taken.len()) };
        k.saturating_mul(self.chunk).saturating_add(self.span.start)
    }
    /// The next chunk for worker `me` (`own`: how far it is in its own chunks); None when there is none
    /// left.
    fn take(&self, me: usize, own: &mut usize) -> Option<usize> {
        if self.mine.is_empty() {
            let k = self.next.fetch_add(1, Ordering::Relaxed);
            return (k.saturating_mul(self.chunk) < self.span.len()).then_some(k);
        }
        while let Some(&k) = self.mine[me].get(*own) {
            *own += 1;
            if !self.taken[k as usize].swap(true, Ordering::Relaxed) {
                return Some(k as usize);
            }
        }
        while let Ok(k) = self.steal.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |k| k.checked_sub(1)) {
            if !self.taken[k - 1].swap(true, Ordering::Relaxed) {
                return Some(k - 1);
            }
        }
        None
    }
}
enum ToWorker {
    Level(Arc<Job>),
    Claim(Arc<Claim>),
    Grow(Arc<Grow>),
    Exit,
}
/// The second half of a level in id mode (`Par::level_ids`): the candidates of every chunk go into the
/// fingerprint set, each worker taking the fingerprints of its groups of segments, in the order of the
/// level. The first of the level to insert a fingerprint is the one the sequential search finds first:
/// it is a new state (see `wins`); the others are not.
struct Claim {
    chunks: Vec<ChunkOut>,
    /// per chunk: how many of its entries count (the level ends at the first state a worker stopped at)
    upto: Vec<usize>,
    fps: Arc<FpSet>,
    next: AtomicUsize,
    /// per group: its new states (chunk, entry), stored once the group is done
    wins: Vec<std::sync::Mutex<Vec<(u32, u32)>>>,
}
/// The groups of segments of the fingerprint set that the workers claim fingerprints in: a fingerprint
/// belongs to group `FpSet::segment(fp) % CLAIM_GROUPS`. (More than workers: one slow worker delays the
/// end of the claim less.)
const CLAIM_GROUPS: usize = 16;
impl Claim {
    fn run(&self) {
        loop {
            let g = self.next.fetch_add(1, Ordering::Relaxed);
            if g >= CLAIM_GROUPS {
                return;
            }
            // (results are kept by the group and handed on once: threads writing one shared bitmap, or
            // one shared count, took longer than the inserts)
            let mut wins = vec![];
            for (ci, c) in self.chunks.iter().enumerate() {
                for &(fp, ei) in c.by_group[g].iter() {
                    if ei as usize >= self.upto[ci] {
                        break;
                    }
                    // (`Par::level_ids` made room for every candidate)
                    if self.fps.insert_owned(fp) {
                        wins.push((ci as u32, ei));
                    }
                }
            }
            self.fps.add_len(wins.len());
            *self.wins[g].lock().unwrap() = wins;
        }
    }
}
/// The fingerprint set moved to a larger one by the workers, a segment at a time (a fingerprint stays
/// in its segment whatever the size: see `FpSet`).
struct Grow {
    old: FpSet,
    new: FpSet,
    next: AtomicUsize,
}
impl Grow {
    fn run(&self) {
        loop {
            let s = self.next.fetch_add(1, Ordering::Relaxed);
            if s >= crate::checker::SEGMENTS {
                return;
            }
            self.new.refill_segment(&self.old, s);
        }
    }
}
/// EVERYSTATE_PAR_DEBUG: what one worker spent on levels and how many states it expanded, over all the
/// engines of a search. The main thread reports it when the search ends: a worker that wrote it as it
/// left could be cut off by the end of the process.
#[derive(Default)]
struct Busy {
    ns: std::sync::atomic::AtomicU64,
    states: std::sync::atomic::AtomicU64,
}
enum FromWorker {
    Ready(Result<(), String>),
    Chunk(ChunkOut),
    Done,
    /// a claim or a grow is done (on this worker's side)
    Finished,
    /// anabasis: the worker panicked (upstream's binary ends with the process then)
    Died,
}
#[derive(Clone)]
struct Flags {
    check_deadlock: bool,
    /// the merge needs every edge of the state graph (`-dump`, liveness)
    record: bool,
    /// ... and the successor states themselves (liveness under VIEW or SYMMETRY)
    keep_states: bool,
    /// the workers evaluate the predicates of the temporal properties (`Checker::bits`); with `real`,
    /// they also tell the steps of a state apart by the states they lead to
    bits: bool,
    real: bool,
    /// ... and the action of every successor (`-coverage`)
    cover: bool,
    /// `-continue`
    continuation: bool,
    /// anabasis: non-stopping latched invariant observers.
    watch: Option<Arc<crate::checker::Watch>>,
}

/// The host of a worker's evaluator: nothing may be read from or written to the outside by a worker.
/// anabasis: it can be told to stop (`Engine::stop`).
struct GuardHost(Arc<AtomicBool>);
const IO: &str = "an operator that prints or does input/output";
impl Host for GuardHost {
    fn cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
    fn has_cancel(&self) -> bool {
        true
    }
    fn read_file(&self, path: &str) -> Result<Vec<u8>, String> {
        worker_impure(IO);
        Err(path.to_string())
    }
    fn write_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
        worker_impure(IO);
        Err(path.to_string())
    }
    fn append_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
        worker_impure(IO);
        Err(path.to_string())
    }
    fn exists(&self, _: &str) -> bool {
        worker_impure(IO);
        false
    }
    fn env(&self) -> Vec<(String, String)> {
        worker_impure(IO);
        vec![]
    }
    fn exec(&self, _: &[String], _: Option<&[(String, String)]>) -> Result<(i32, String, String), String> {
        worker_impure(IO);
        Err("not available".into())
    }
    fn print(&self, _: &str) {
        worker_impure(IO);
    }
    fn now_ms(&self) -> f64 {
        worker_impure("the clock");
        0.0
    }
    fn install(&self) -> String {
        worker_impure(IO);
        String::new()
    }
}

/// The recipe by which a worker thread builds its own copy of the model: the configuration text and
/// the module sources the main thread read.
pub fn model_factory(root_name: String, cfg_text: String, sources: Vec<(String, String)>) -> Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync> {
    let sources = Arc::new(sources);
    Arc::new(move |stop| {
        let cfg = crate::cfg::parse_config(&cfg_text)?;
        let src = sources.clone();
        let resolve: crate::modules::SourceResolver = Box::new(move |name: &str| src.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone()));
        build_model(&root_name, resolve, &cfg, Rc::new(GuardHost(stop)))
    })
}

/// A level this large goes to the workers however long the search has run.
const BIG_LEVEL: usize = 512;
const STACK: usize = 1 << 30;
const UNSENDABLE: &str = "a state holds a value that cannot be passed between workers (a set defined by a predicate, or an operator)";

/// macOS: a thread of the default quality of service may run on an efficiency core, which takes about
/// twice as long; the level waits for its slowest worker.
#[cfg(target_os = "macos")]
fn prefer_fast_cores() {
    extern "C" {
        fn pthread_set_qos_class_self_np(class: u32, relative_priority: i32) -> i32;
    }
    const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
    // SAFETY: sets an attribute of the calling thread only
    unsafe {
        pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
    }
}
#[cfg(not(target_os = "macos"))]
fn prefer_fast_cores() {}

fn worker_main(me: usize, factory: Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync>, stop: Arc<AtomicBool>, flags: Flags, rx: Receiver<ToWorker>, tx: Sender<FromWorker>, busy: Arc<Busy>) {
    set_stack_limit(STACK - (64 << 20));
    set_worker(true);
    prefer_fast_cores();
    // anabasis: bail out before loading/compiling if the run was already cancelled
    if stop.load(Ordering::Relaxed) {
        let _ = tx.send(FromWorker::Ready(Err(crate::host::CANCELLED.into())));
        return;
    }
    let model = match factory(stop.clone()) {
        Ok(m) => m,
        Err(_) => {
            let _ = tx.send(FromWorker::Ready(Err("a worker could not load the specification".into())));
            return;
        }
    };
    if stop.load(Ordering::Relaxed) {
        let _ = tx.send(FromWorker::Ready(Err(crate::host::CANCELLED.into())));
        return;
    }
    let ck = Checker::new(&model, crate::checker::CheckOptions { check_deadlock: flags.check_deadlock, record_graph: false, lncheck: crate::checker::LnCheck::Final, par: None, store: None, coverage: false, continuation: flags.continuation, watch: flags.watch.clone() });
    let mut scratch = Scratch::default();
    if flags.bits {
        if stop.load(Ordering::Relaxed) {
            let _ = tx.send(FromWorker::Ready(Err(crate::host::CANCELLED.into())));
            return;
        }
        // this thread's copy of what the main thread has (`liveness::model_check`): the same
        // formulas, normalised in the same way
        scratch.live = crate::liveness::PreparedLiveness::new(&model, &ck).ok().flatten().and_then(|p| p.plan(&model, &ck));
        if scratch.live.is_none() {
            let _ = tx.send(FromWorker::Ready(Err("a worker could not prepare the temporal properties".into())));
            return;
        }
    }
    if let Some(what) = take_impure() {
        let _ = tx.send(FromWorker::Ready(Err(format!("loading the specification uses {}", what))));
        return;
    }
    if tx.send(FromWorker::Ready(Ok(()))).is_err() {
        return;
    }
    let mut de = De::default();
    let mut succs: Vec<StateRef> = vec![];
    let mut acts: Vec<u32> = vec![];
    let mut sbuf: Vec<u8> = vec![];
    let nvars = model.vars.len();
    let idmode = ck.is_flat() && !flags.record && ck.caching();
    // (a worker on values keeps no state: what it interns, it interns for the step cache)
    ck.spare(!idmode);
    loop {
        let job = match rx.recv() {
            Ok(ToWorker::Level(job)) => job,
            Ok(ToWorker::Claim(c)) => {
                c.run();
                drop(c);
                if tx.send(FromWorker::Finished).is_err() {
                    return;
                }
                continue;
            }
            Ok(ToWorker::Grow(g)) => {
                g.run();
                drop(g);
                if tx.send(FromWorker::Finished).is_err() {
                    return;
                }
                continue;
            }
            _ => break,
        };
        ck.adopt(&job.verdicts);
        if job.parts > 0 {
            let sent = enumerate_init(&ck, &job, &tx);
            drop(job);
            if !sent || tx.send(FromWorker::Done).is_err() {
                return;
            }
            continue;
        }
        // fingerprints this worker has met in this level
        let mut local = FpSet::with_capacity(1 << 10);
        let t_job = std::time::Instant::now();
        {
            let fps = &*job.fps;
            let mut own = 0;
            while let Some(k) = job.take(me, &mut own) {
                let start = job.span.start + k * job.chunk;
                if start > job.stop.load(Ordering::Relaxed) {
                    // (behind a state a worker stopped at: nothing to do; the chunks are not all in order)
                    continue;
                }
                let end = (start + job.chunk).min(job.span.end);
                let mut out = ChunkOut { start, done: 0, by: me as u32, event: None, src: Vec::with_capacity(end - start), ent: vec![], bytes: vec![], by_group: if idmode { vec![vec![]; CLAIM_GROUPS] } else { vec![] }, nums: vec![], live: vec![], aux: vec![], slive: vec![], acts: vec![], acts_end: vec![], cands: vec![], marked: vec![] };
                for i in start..end {
                    if i > job.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    // anabasis: the run is over (`Host::cancelled`): the worker stops here, as at an error
                    if ck.ev.host.borrow().cancelled() {
                        job.stop.fetch_min(i, Ordering::Relaxed);
                        out.event = Some(Event::Check);
                        break;
                    }
                    // a numbered level: the ids by number (the values only if something needs them), or,
                    // with a value that cannot be interned, the encoding
                    let xs = job.frontier.nums(i);
                    let mut lazy = false;
                    if let Some(xs) = xs {
                        let dict = job.dict.as_ref().expect("a numbered level comes with its numbers");
                        scratch.cur.clear();
                        lazy = idmode && !job.init && xs.iter().all(|&x| scratch.nums.id(dict, &mut de, x).map(|id| scratch.cur.push(id)).is_some());
                        if !lazy {
                            scratch.cur.clear();
                            sbuf.clear();
                            for &x in xs {
                                dict.encode(x, &mut sbuf);
                            }
                        }
                    }
                    let sb: &[u8] = if xs.is_some() { &sbuf } else { job.frontier.get(i) };
                    let s = if lazy {
                        scratch.blank_state(nvars)
                    } else if idmode && !job.init {
                        scratch.enc.state(&mut de, sb, nvars, &mut scratch.cur)
                    } else {
                        de.state(sb, nvars)
                    };
                    let mark = (out.ent.len(), out.bytes.len(), out.nums.len());
                    let live_mark = (out.live.len(), out.aux.len(), out.slive.len());
                    let firsts = job.firsts.as_ref().map(|f| (f, i as u64));
                    let numbers = job.dict.as_deref().map(|d| (d, if lazy { xs } else { None }));
                    let mut event = if job.init { expand_init(&ck, &s, &mut local, &mut out) } else { expand(&ck, &s, sb, job.lvl, fps, &mut local, firsts, numbers, &mut out, &mut succs, &mut acts, &flags, &mut scratch) };
                    if let (Some(dict), None) = (&job.dict, &event) {
                        // (candidates found as values: their encodings to numbers)
                        number_encodings(dict, &mut out, mark, nvars);
                    }
                    // an order-dependent operator decides, whatever else happened to the evaluation
                    if let Some(what) = take_impure() {
                        event = Some(Event::Fallback(format!("the specification uses {}", what)));
                    }
                    if ck.cont.met.take() {
                        out.marked.push(job.frontier.base + i);
                    }
                    if let Some(e) = event {
                        out.ent.truncate(mark.0);
                        out.bytes.truncate(mark.1);
                        out.nums.truncate(mark.2);
                        out.live.truncate(live_mark.0);
                        out.aux.truncate(live_mark.1);
                        out.slive.truncate(live_mark.2);
                        for g in out.by_group.iter_mut() {
                            while g.last().is_some_and(|x| x.1 as usize >= mark.0) {
                                g.pop();
                            }
                        }
                        ck.ev.extra_generated.set(0);
                        job.stop.fetch_min(i, Ordering::Relaxed);
                        out.event = Some(e);
                        break;
                    }
                    out.done += 1;
                }
                busy.states.fetch_add(out.done as u64, Ordering::Relaxed);
                if tx.send(FromWorker::Chunk(out)).is_err() {
                    return;
                }
            }
        }
        if let Some(dict) = &job.dict {
            scratch.nums.end_level(dict, &mut scratch.tmp, &mut scratch.tmp2);
        }
        // (before `Done`: the main thread reads the counters after the last level)
        busy.ns.fetch_add(t_job.elapsed().as_nanos() as u64, Ordering::Relaxed);
        drop(job);
        if tx.send(FromWorker::Done).is_err() {
            return;
        }
    }
    if let Some(r) = ck.eval_report() {
        eprint!("{}: {}", std::thread::current().name().unwrap_or("worker"), r);
    }
    // anabasis: upstream forgets the checker and the model here, as its process is about to end; here
    // they are dropped, and the thread's arena frees the rest (`Engine::spawn`)
}

/// Expands one state as the sequential loop does (same evaluations in the same order, same TLCGet("level")),
/// without its bookkeeping. Some(..) when the state has to go to the sequential search instead.
#[allow(clippy::too_many_arguments)]
fn expand(ck: &Checker, s: &StateRef, sb: &[u8], lvl: u32, fps: &FpSet, local: &mut FpSet, firsts: Option<(&Firsts, u64)>, numbers: Option<(&Dict, Option<&[u32]>)>, out: &mut ChunkOut, succs: &mut Vec<StateRef>, acts: &mut Vec<u32>, flags: &Flags, scratch: &mut Scratch) -> Option<Event> {
    let m = ck.model;
    let ev = ck.ev;
    let level = &ev.stats.level;
    level.set(lvl as i64);
    succs.clear();
    acts.clear();
    if ck.is_flat() && !flags.record {
        // As the sequential loop in flat mode: the successors are rows of a buffer, their fingerprints
        // are the parent's with the changed variables replaced, and a state is built (for the
        // invariants and the constraints) only for a successor that may be new. (A state outside the
        // constraints is never in the set: `in_model`.)
        let nv = ck.model.vars.len();
        if !scratch.cur.is_empty() {
            return expand_ids(ck, s, sb, lvl, fps, local, firsts, numbers, out, flags, scratch);
        }
        scratch.rows.clear();
        if ck.successors_flat(s, &mut scratch.rows, acts).is_err() {
            return Some(Event::Check);
        }
        let extra = ev.extra_generated.replace(0);
        let first = out.ent.len();
        var_spans(sb, nv, &mut scratch.spans);
        if !acts.is_empty() && ck.parent_terms(s, &mut scratch.terms).is_err() {
            return Some(Event::Check);
        }
        for i in 0..acts.len() {
            let row = &scratch.rows[i * nv..(i + 1) * nv];
            level.set(lvl as i64 + 1);
            let fp = match ck.row_fingerprint(s, &scratch.terms, row) {
                Ok(fp) => fp,
                Err(_) => return Some(Event::Check),
            };
            let mut candidate = fps.get(fp).is_none();
            let mut t = None;
            if candidate && !m.constraints.is_empty() {
                // (a state outside the constraints has its invariants evaluated wherever it is met, as in
                // the sequential search, and is never a candidate)
                let u = StateData::new(row.to_vec());
                match in_model(ck, &u) {
                    Some(true) => t = Some(u),
                    Some(false) => {
                        if !m.invariants.is_empty() {
                            if let Some(ev) = state_stops(ck, &u, None) {
                                return Some(ev);
                            }
                        }
                        candidate = false;
                    }
                    None => return Some(Event::Check),
                }
            }
            candidate = candidate && local.put(fp, 0).is_none();
            if candidate && t.is_none() && !m.invariants.is_empty() {
                t = Some(StateData::new(row.to_vec()));
            }
            if candidate {
                let mark = out.bytes.len();
                if !ser_row(row, s, sb, &scratch.spans, &mut out.bytes, &mut scratch.tmp) {
                    return Some(Event::Fallback(UNSENDABLE.into()));
                }
                if !out.by_group.is_empty() {
                    out.by_group[FpSet::segment(fp) % CLAIM_GROUPS].push((fp, out.ent.len() as u32));
                }
                out.ent.push(Ent { fp, act: acts[i], kind: CAND, len: (out.bytes.len() - mark) as u32 });
                if let Some(t) = t.as_ref().filter(|_| !m.invariants.is_empty()) {
                    if let Some(ev) = state_stops(ck, t, None) {
                        return Some(ev);
                    }
                }
            }
            level.set(lvl as i64);
            if !m.implied_actions.is_empty() {
                // (an action property looks at every step, also one to a known state)
                let t = reused(&mut scratch.step, nv);
                t.refill_from(row);
                if m.implied_actions.iter().find_map(|p| step_stops(ck, p, s, &t)) == Some(true) {
                    return Some(Event::Check);
                }
            }
        }
        if acts.is_empty() && flags.check_deadlock {
            return Some(Event::Check);
        }
        out.src.push((acts.len() as u64 + extra, (out.ent.len() - first) as u32));
        if flags.cover {
            out.cover(acts.iter().copied());
        }
        return None;
    }
    if ck.successors(s, succs, acts).is_err() {
        return Some(Event::Check);
    }
    let extra = ev.extra_generated.replace(0);
    let first = out.ent.len();
    var_spans(sb, ck.model.vars.len(), &mut scratch.spans);
    scratch.live_fp.clear();
    scratch.live_at.clear();
    scratch.live_seen = Default::default();
    for i in 0..succs.len() {
        let t = &succs[i];
        let act = acts[i];
        let fp: R<Option<u64>> = (|| {
            level.set(lvl as i64 + 1);
            for c in 0..m.constraints.len() {
                if !ck.eval_constraint(c, t)? {
                    return Ok(None);
                }
            }
            level.set(lvl as i64);
            for c in &m.action_constraints {
                if !ck.eval_pred(c, s, Some(t))? {
                    level.set(lvl as i64 + 1);
                    return Ok(None);
                }
            }
            level.set(lvl as i64 + 1);
            Ok(Some(ck.fingerprint(t)?))
        })();
        let fp = match fp {
            Ok(fp) => fp,
            Err(_) => return Some(Event::Check),
        };
        let mut unseen = true;
        if let Some(fp) = fp {
            let (kind, word) = match fps.get(fp) {
                Some(id) => (SEEN, id as u64),
                None => match local.put(fp, 0) {
                    Some(_) => (DUP, fp),
                    None => (CAND, fp),
                },
            };
            unseen = kind == CAND;
            if kind == CAND || flags.record {
                let mark = out.bytes.len();
                if (kind == CAND || flags.keep_states) && !ser_successor(t, s, sb, &scratch.spans, &mut out.bytes, &mut scratch.tmp) {
                    return Some(Event::Fallback(UNSENDABLE.into()));
                }
                out.ent.push(Ent { fp: word, act, kind, len: (out.bytes.len() - mark) as u32 });
                if let Some(plan) = &scratch.live {
                    // (the class of the step: see `LiveBits`; the merge finds it by the ids otherwise)
                    let n = scratch.live_fp.len();
                    let mut class = 0;
                    if flags.real {
                        let before = if scratch.live_seen.seen(fp) { (0..n).find(|&j| scratch.live_fp[j] == fp && crate::liveness::same_state(&succs[scratch.live_at[j]], t)) } else { None };
                        class = before.unwrap_or(n);
                        scratch.live_fp.push(fp);
                        scratch.live_at.push(i);
                    }
                    out.aux.push(plan.step_word(s, t, act as usize) | class as u64);
                    if plan.view {
                        plan.eval_step(ck, t, &mut out.slive);
                    }
                }
            }
        }
        if unseen {
            if let Some(ev) = state_stops(ck, t, None) {
                return Some(ev);
            }
        }
        level.set(lvl as i64);
        if m.implied_actions.iter().find_map(|p| step_stops(ck, p, s, t)) == Some(true) {
            return Some(Event::Check);
        }
    }
    if succs.is_empty() && flags.check_deadlock {
        return Some(Event::Check);
    }
    if let Some(plan) = &scratch.live {
        // the state is expanded: the predicates of the temporal properties in it, as the sequential
        // loop evaluates them at this point
        plan.eval_state(ck, s, &mut out.live);
    }
    out.src.push((succs.len() as u64 + extra, (out.ent.len() - first) as u32));
    if flags.cover {
        out.cover(acts.iter().copied());
    }
    None
}

/// `expand` in flat mode with the step cache: as the sequential search in id mode. The parent is interned
/// (and rebuilt from the canonical values, which the step cache compares by identity), its successors are
/// rows of ids, and a candidate is encoded from the parent's encoding and the values of the ids that
/// differ.
#[allow(clippy::too_many_arguments)]
fn expand_ids(ck: &Checker, s: &StateRef, sb: &[u8], lvl: u32, fps: &FpSet, local: &mut FpSet, firsts: Option<(&Firsts, u64)>, numbers: Option<(&Dict, Option<&[u32]>)>, out: &mut ChunkOut, flags: &Flags, scratch: &mut Scratch) -> Option<Event> {
    use crate::hashcons::NOT_INTERNED;
    let m = ck.model;
    let ev = ck.ev;
    let level = &ev.stats.level;
    let nv = m.vars.len();
    let cur = &mut scratch.cur;
    // (the parent's terms first: a successor found from the step cache gets its fingerprint from them,
    // and its row is built only if it is a candidate)
    let lazy = numbers.is_some_and(|(_, xs)| xs.is_some());
    let terms = if lazy { ck.id_terms(cur, &mut scratch.terms) } else { ck.parent_terms(s, &mut scratch.terms) };
    if terms.is_err() {
        return Some(Event::Check);
    }
    let fpx = scratch.terms.fp_ctx(fps);
    let ids_now: Vec<crate::hashcons::Id> = if lazy { cur.clone() } else { vec![] };
    // (the parent has its values, or gets them when something needs them)
    let full = Cell::new(!lazy);
    let fill = || {
        if !full.replace(true) {
            s.refill_with(|v| v.extend(ids_now.iter().map(|&x| crate::hashcons::value(x))));
        }
    };
    // (an action property looks at every step, also one to a known state: no successor is dropped)
    let props = !m.implied_actions.is_empty();
    if ck.successors_ids(s, if lazy { Some(&fill) } else { None }, cur, &scratch.idrows, if props { None } else { Some(&fpx) }).is_err() {
        return Some(Event::Check);
    }
    let extra = ev.extra_generated.replace(0);
    let first = out.ent.len();
    let rows = scratch.idrows.borrow();
    let n = rows.len();
    if n > 0 {
        ck.id_fingerprints(s, cur, &scratch.terms, &rows, &mut scratch.fps);
        if numbers.is_none() {
            var_spans(sb, nv, &mut scratch.spans);
        }
    }
    // the parent's numbers (a bytes level: from its ids)
    if let (Some((dict, pn)), true) = (numbers, n > 0) {
        scratch.pnums.clear();
        match pn {
            Some(xs) => scratch.pnums.extend_from_slice(xs),
            None => {
                for &x in cur.iter() {
                    let y = if x < NOT_INTERNED {
                        scratch.nums.num(dict, x, &mut scratch.tmp, &mut scratch.tmp2)
                    } else {
                        scratch.tmp2.clear();
                        ser_var(&rows.value(x), &mut scratch.tmp2, &mut scratch.tmp).then(|| dict.number(&scratch.tmp2))
                    };
                    match y {
                        Some(y) => scratch.pnums.push(y),
                        None => return Some(Event::Fallback(UNSENDABLE.into())),
                    }
                }
            }
        }
    }
    level.set(lvl as i64 + 1);
    for i in 0..n {
        if props {
            let Some(row) = row_of(ck, &rows, i, nv, cur, &mut scratch.recipe_row) else { return Some(Event::Check) };
            let buf = scratch.step.get_or_insert_with(|| StateData::blank(nv));
            level.set(lvl as i64);
            let bad = ck.step_holds_ids(s, &fill, None, buf, (cur, row, &rows), |p, t| step_stops(ck, p, s, t));
            level.set(lvl as i64 + 1);
            if bad == Some(true) {
                return Some(Event::Check);
            }
        }
        let fp = match scratch.fps[i] {
            Some(fp) => fp,
            None => return Some(Event::Check),
        };
        if fps.get(fp).is_some() {
            continue;
        }
        // (before the constraints: an occurrence that is not the first of the level is in the set
        // when the sequential search meets it, or is a state outside the constraints, which the
        // first occurrence has evaluated; the earliest occurrence is never dropped)
        let first = match firsts {
            // (position: the state in the level, then the successor; past 2^24 successors, every one is a candidate)
            Some((f, at)) if i < 1 << 24 => f.first(fp, at << 24 | i as u64),
            Some(_) => true,
            None => local.put(fp, 0).is_none(),
        };
        // (`-continue` reports a violation outside the constraints at every occurrence)
        if !first && (!flags.continuation || m.constraints.is_empty()) {
            continue;
        }
        // (a state outside the constraints has its invariants evaluated where it is first met in a
        // level, and is never a candidate)
        let mut built = None;
        // (whether the values of the successor were interned to ask the memos by ids: `Keying`)
        let mut keyed = None;
        if !m.constraints.is_empty() {
            let Some(row) = row_of(ck, &rows, i, nv, cur, &mut scratch.recipe_row) else { return Some(Event::Check) };
            // (known by the values the constraints read, as in the sequential search; with debug
            // assertions evaluated all the same)
            let k = (!m.invariants.is_empty() || !ck.constraints_paused()) && scratch.keying.on() && rows.interned(i, nv, &mut scratch.key_row);
            keyed = Some(k);
            let row = if k { &scratch.key_row } else { row };
            let known = ck.constraints_known(cur, row);
            let mut t = None;
            let inside = match known {
                Some(k) if !cfg!(debug_assertions) => k,
                _ => {
                    let u = StateData::new(row.iter().map(|&x| rows.value(x)).collect());
                    let Ok(b) = ck.eval_constraints(&u, known.is_none().then_some(row)) else { return Some(Event::Check) };
                    assert!(known.is_none_or(|k| k == b), "a state known to satisfy the constraints or not does otherwise");
                    t = Some(u);
                    b
                }
            };
            if !inside {
                if !m.invariants.is_empty() && (!ck.invariants_known(Some(cur), row, &[]) || cfg!(debug_assertions)) {
                    let t = t.unwrap_or_else(|| StateData::new(row.iter().map(|&x| rows.value(x)).collect()));
                    if let Some(ev) = state_stops(ck, &t, Some(row)) {
                        return Some(ev);
                    }
                }
                continue;
            }
            if !first {
                continue;
            }
            built = t;
        }
        let Some(row) = row_of(ck, &rows, i, nv, cur, &mut scratch.recipe_row) else { return Some(Event::Check) };
        // (whether the values of the candidate are interned to ask the memos by ids: `Keying`)
        let have = keyed.unwrap_or_else(|| !m.invariants.is_empty() && scratch.keying.on() && rows.interned(i, nv, &mut scratch.key_row));
        let mark = out.bytes.len();
        match numbers {
            Some((dict, _)) => {
                // (by the ids where the values are interned: this thread then knows the state when
                // it comes back by its numbers, and decodes and interns nothing)
                let ids = if have { &scratch.key_row } else { row };
                for k in 0..nv {
                    let x = ids[k];
                    let y = if x == cur[k] {
                        Some(scratch.pnums[k])
                    } else if x < NOT_INTERNED {
                        scratch.nums.num(dict, x, &mut scratch.tmp, &mut scratch.tmp2)
                    } else {
                        scratch.tmp2.clear();
                        ser_var(&rows.value(x), &mut scratch.tmp2, &mut scratch.tmp).then(|| dict.number(&scratch.tmp2))
                    };
                    match y {
                        Some(y) => out.nums.push(y),
                        None => return Some(Event::Fallback(UNSENDABLE.into())),
                    }
                }
            }
            None => {
                for k in 0..nv {
                    let x = row[k];
                    if x == cur[k] {
                        out.bytes.extend_from_slice(&sb[scratch.spans[k].0..scratch.spans[k].1]);
                    } else if x < NOT_INTERNED {
                        if !scratch.enc.encode(x, &mut out.bytes, &mut scratch.tmp) {
                            return Some(Event::Fallback(UNSENDABLE.into()));
                        }
                    } else if !ser_var(&rows.value(x), &mut out.bytes, &mut scratch.tmp) {
                        return Some(Event::Fallback(UNSENDABLE.into()));
                    }
                }
            }
        }
        out.by_group[FpSet::segment(fp) % CLAIM_GROUPS].push((fp, out.ent.len() as u32));
        out.ent.push(Ent { fp, act: rows.meta.found[i].act, kind: CAND, len: (out.bytes.len() - mark) as u32 });
        // (an invariant known to hold in this state is not evaluated, and no values are built when all
        // are: `Checker::invariants_known`; with debug assertions they are evaluated all the same)
        // (asked by ids, for which the values of the candidate are interned while that pays)
        let keyed = !m.invariants.is_empty() && have;
        let ids = if keyed { &scratch.key_row } else { row };
        let known = m.invariants.is_empty() || ck.invariants_known(Some(cur), ids, &[]);
        if keyed {
            scratch.keying.note(ck.interning_paid(row));
        }
        if !known || cfg!(debug_assertions) && !m.invariants.is_empty() {
            let t = built.unwrap_or_else(|| StateData::new(row.iter().map(|&x| rows.value(x)).collect()));
            if let Some(ev) = state_stops(ck, &t, Some(ids)) {
                return Some(ev);
            }
        }
    }
    level.set(lvl as i64);
    if n == 0 && flags.check_deadlock {
        return Some(Event::Check);
    }
    out.src.push((n as u64 + extra, (out.ent.len() - first) as u32));
    if flags.cover {
        out.cover(rows.meta.found.iter().map(|f| f.act));
    }
    None
}

/// Whether a worker stops at an invariant or an action property that gave `res`, which is not TRUE. With
/// `-continue` it does not at a violation: it marks the state it is expanding (`Checker::report_marked`).
#[cold]
fn stops(ck: &Checker, res: R<bool>) -> bool {
    if res.is_err() || !ck.opts.continuation {
        return true;
    }
    if ck.model.alias.as_ref().is_some_and(|p| !crate::compile::same_again_in(p.e, &p.ctx)) {
        // (it may read the counts, which only the sequential search has for this step)
        return worker_impure("an ALIAS that may depend on the order of exploration");
    }
    ck.cont.met.set(true);
    false
}
/// `stops` for the invariants in the successor `t` (`ids`: as for `Checker::broken_invariant`).
fn state_stops(ck: &Checker, t: &StateRef, ids: Option<&[crate::hashcons::Id]>) -> Option<Event> {
    let (i, res) = ck.broken_invariant(t, ids)?;
    if matches!(res, Ok(false)) && ck.is_watched(i) {
        return Some(Event::WatchHit);
    }
    stops(ck, res).then_some(Event::Check)
}
/// `stops` for the action property `p` on the step from `s` to `t`; None when it holds.
fn step_stops(ck: &Checker, p: &Pred, s: &StateRef, t: &StateRef) -> Option<bool> {
    match ck.eval_pred(p, s, Some(t)) {
        Ok(true) => None,
        res => Some(stops(ck, res)),
    }
}

/// The row of successor `i`: its own, or built from its recipe in `buf`; None when the recipe's changes
/// do not apply after all (the sequential search finds out why).
fn row_of<'a>(ck: &Checker, rows: &'a crate::stepcache::Rows, i: usize, nv: usize, cur: &[crate::hashcons::Id], buf: &'a mut Vec<crate::hashcons::Id>) -> Option<&'a [crate::hashcons::Id]> {
    match rows.row(i, nv) {
        Some(row) => Some(row),
        None => {
            let rc = rows.meta.recipe_of(i).expect("a successor without a row is a recipe");
            ck.build_recipe(rc, cur, buf).then_some(&buf[..])
        }
    }
}

/// Whether a successor that may be new satisfies the constraints (which give the same every time in
/// the same state, see `Checker::is_flat`); None when one cannot be evaluated, which the sequential
/// search reports.
fn in_model(ck: &Checker, t: &StateRef) -> Option<bool> {
    for c in 0..ck.model.constraints.len() {
        match ck.eval_constraint(c, t) {
            Ok(true) => {}
            Ok(false) => return Some(false),
            Err(_) => return None,
        }
    }
    Some(true)
}

/// The same for a candidate initial state: constraints, fingerprint, invariants and implied initial
/// predicates, as in `Checker::compute_init`.
fn expand_init(ck: &Checker, s: &StateRef, local: &mut FpSet, out: &mut ChunkOut) -> Option<Event> {
    let m = ck.model;
    ck.ev.stats.level.set(1);
    let fp: R<Option<u64>> = (|| {
        for c in 0..m.constraints.len() {
            if !ck.eval_constraint(c, s)? {
                return Ok(None);
            }
        }
        Ok(Some(ck.fingerprint(s)?))
    })();
    let fp = match fp {
        Ok(fp) => fp,
        Err(_) => return Some(Event::Check),
    };
    let mut unseen = true;
    if let Some(fp) = fp {
        unseen = local.put(fp, 0).is_none();
        if unseen {
            // the merge takes the state itself from the level
            out.ent.push(Ent { fp, act: 0, kind: CAND, len: 0 });
        }
    }
    if unseen {
        if let Some((i, res)) = ck.broken_invariant(s, None) {
            return Some(if matches!(res, Ok(false)) && ck.is_watched(i) {
                Event::WatchHit
            } else {
                Event::Check
            });
        }
        for p in &m.implied_inits {
            if !matches!(ck.eval_pred(p, s, None), Ok(true)) {
                return Some(Event::Check);
            }
        }
    }
    out.src.push((1, (fp.is_some() && unseen) as u32));
    None
}

/// Leaves per block of the enumeration of the initial states that is shared out (`enumerate_init`),
/// unless EVERYSTATE_PAR_CHUNK says otherwise.
const INIT_BLOCK: usize = 1024;

/// A worker's part of the enumeration of the initial states (`Par::init_enum`). Every worker goes
/// through the enumeration up to its leaves (`checker::Leaves`), and on with those of every `parts`th
/// block of `job.chunk` leaves, starting with the block of its number. For each block it reports the
/// states found, their encodings, and what `expand_init` finds of each; anything that stops it stops the
/// others too. False when the main thread has gone.
fn enumerate_init(ck: &Checker, job: &Job, tx: &Sender<FromWorker>) -> bool {
    let w = job.next.fetch_add(1, Ordering::Relaxed) as u64;
    let (parts, block, nvars) = (job.parts as u64, job.chunk as u64, ck.model.vars.len());
    let blank = |b: usize| ChunkOut { start: b, done: 0, by: 0, event: None, src: vec![], ent: vec![], bytes: vec![], by_group: vec![], nums: vec![], live: vec![], aux: vec![], slive: vec![], acts: vec![], acts_end: vec![], cands: vec![], marked: vec![] };
    let out: RefCell<Option<ChunkOut>> = RefCell::new(None);
    let gone = Cell::new(false);
    let take = |i: u64| -> R<bool> {
        let b = i / block;
        if b % parts != w {
            return Ok(false);
        }
        if gone.get() || job.stop.load(Ordering::Relaxed) != usize::MAX {
            return Err(Box::new(Fail::Found));
        }
        let mut o = out.borrow_mut();
        if o.as_ref().is_none_or(|o| o.start != b as usize) {
            if let Some(full) = o.replace(blank(b as usize)) {
                if full.done > 0 && tx.send(FromWorker::Chunk(full)).is_err() {
                    gone.set(true);
                    return Err(Box::new(Fail::Found));
                }
            }
        }
        Ok(true)
    };
    let leaves = crate::checker::Leaves::new(&take);
    let mut local = FpSet::with_capacity(1 << 10);
    // (the level the sequential code enumerates at; `expand_init` checks a state at level 1)
    ck.ev.stats.level.set(0);
    let r = ck.each_init_leaves(&leaves, &mut |s| {
        let mut o = out.borrow_mut();
        let o = o.as_mut().expect("a state is found after a leaf that is taken");
        let mark = o.bytes.len();
        let mut event = expand_init(ck, &s, &mut local, o);
        ck.ev.stats.level.set(0);
        if event.is_none() && !ser_state(&s, nvars, &mut o.bytes) {
            event = Some(Event::Fallback(UNSENDABLE.into()));
        }
        if let Some(e) = event {
            o.bytes.truncate(mark);
            o.event = Some(e);
            job.stop.fetch_min(o.start, Ordering::Relaxed);
            return Err(Box::new(Fail::Found));
        }
        o.cands.push(o.bytes.len() as u32);
        o.done += 1;
        Ok(())
    });
    if gone.get() {
        return false;
    }
    let mut o = out.into_inner();
    let stopped = |o: &mut Option<ChunkOut>, e: Event| {
        let o = o.get_or_insert_with(|| blank(usize::MAX));
        if o.event.is_none() {
            o.event = Some(e);
            job.stop.fetch_min(o.start, Ordering::Relaxed);
        }
    };
    match r {
        Err(e) if matches!(*e, Fail::Found) => {}
        // (an evaluation failed: the sequential code meets the failure again)
        Err(_) => stopped(&mut o, Event::Check),
        Ok(()) => {}
    }
    // a string made during the enumeration: its place among the strings is the sequential code's to give
    if let Some(what) = take_impure() {
        stopped(&mut o, Event::Fallback(format!("the specification uses {}", what)));
    }
    match o {
        Some(o) if o.done > 0 || o.event.is_some() => tx.send(FromWorker::Chunk(o)).is_ok(),
        _ => true,
    }
}

/// A worker's memo of the encodings of the values it interned, both ways: decoding a variable it has met
/// is a hash of its bytes, and encoding an id it has met is a copy.
#[derive(Default)]
struct Enc {
    arena: Vec<u8>,
    /// per id: where its variable encoding (length prefix included) is in `arena`; (0, 0) = not known
    by_id: Vec<(u32, u32)>,
    by_bytes: HashMap<Box<[u8]>, crate::hashcons::Id, FxBuild>,
}
impl Enc {
    fn note(&mut self, x: crate::hashcons::Id, bytes: &[u8]) {
        if crate::hashcons::is_immediate(x) {
            return;
        }
        let i = x as usize;
        if self.by_id.len() <= i {
            self.by_id.resize(i + 1, (0, 0));
        }
        if self.by_id[i].1 == 0 && self.arena.len() + bytes.len() < u32::MAX as usize {
            self.by_id[i] = (self.arena.len() as u32, bytes.len() as u32);
            self.arena.extend_from_slice(bytes);
        }
    }
    /// The state encoded in `b`, from canonical values; `cur` gets the ids of its variables
    /// (`NOT_INTERNED` for a value that cannot be interned).
    fn state(&mut self, de: &mut De, b: &[u8], nvars: usize, cur: &mut Vec<crate::hashcons::Id>) -> StateRef {
        use crate::hashcons::NOT_INTERNED;
        cur.clear();
        let mut vals = Vec::with_capacity(nvars);
        let mut pos = 0;
        for _ in 0..nvars {
            let start = pos;
            let len = get_u(b, &mut pos) as usize;
            let mut vpos = pos;
            pos += len;
            let span = &b[start..pos];
            if len <= 9 {
                // a scalar (or a small value): decoding it is cheaper than the memo
                let v = de.value(b, &mut vpos);
                match crate::hashcons::id(&v) {
                    Some(x) => {
                        cur.push(x);
                        vals.push(crate::hashcons::value(x));
                    }
                    None => {
                        cur.push(NOT_INTERNED);
                        vals.push(v);
                    }
                }
                continue;
            }
            if let Some(&x) = self.by_bytes.get(span) {
                cur.push(x);
                vals.push(crate::hashcons::value(x));
                continue;
            }
            let v = de.value(b, &mut vpos);
            match crate::hashcons::id(&v) {
                Some(x) => {
                    self.by_bytes.insert(span.into(), x);
                    self.note(x, span);
                    cur.push(x);
                    vals.push(crate::hashcons::value(x));
                }
                None => {
                    cur.push(NOT_INTERNED);
                    vals.push(v);
                }
            }
        }
        StateData::new(vals)
    }
    /// Appends the variable encoding of the value with id `x`; false when it cannot be encoded.
    fn encode(&mut self, x: crate::hashcons::Id, out: &mut Vec<u8>, tmp: &mut Vec<u8>) -> bool {
        if crate::hashcons::is_immediate(x) {
            return ser_var(&crate::hashcons::value(x), out, tmp);
        }
        if let Some(&(o, l)) = self.by_id.get(x as usize) {
            if l > 0 {
                out.extend_from_slice(&self.arena[o as usize..(o + l) as usize]);
                return true;
            }
        }
        let mark = out.len();
        if !ser_var(&crate::hashcons::value(x), out, tmp) {
            return false;
        }
        // (not remembered for a value with a string private to this worker: see `codec::new_code`)
        if !impure_pending() {
            let bytes = out[mark..].to_vec();
            self.note(x, &bytes);
        }
        true
    }
}

#[derive(Default)]
struct Scratch {
    enc: Enc,
    spans: Vec<(usize, usize)>,
    tmp: Vec<u8>,
    /// flat mode: the variables of the successors of the state being expanded, and its fingerprint terms
    rows: Vec<Value>,
    terms: crate::checker::ParentTerms,
    /// id mode: the ids of the parent, its successors, their fingerprints
    cur: Vec<crate::hashcons::Id>,
    idrows: RefCell<crate::stepcache::Rows>,
    fps: Vec<Option<u64>>,
    /// the row of a candidate noted as a recipe
    recipe_row: Vec<crate::hashcons::Id>,
    /// the row of a candidate that was found on values, as ids (`Rows::interned`)
    key_row: Vec<crate::hashcons::Id>,
    keying: Keying,
    /// numbered levels: this thread's ids of numbers, the parent's numbers, an encoding, a blank state
    nums: Nums,
    pnums: Vec<u32>,
    tmp2: Vec<u8>,
    blank: Option<StateRef>,
    /// with action properties: the successor of the step being looked at
    step: Option<StateRef>,
    /// temporal properties without the states: what to evaluate, and of the steps of the state being
    /// expanded the fingerprints and the places among its successors
    live: Option<crate::liveness::LivePlan>,
    live_fp: Vec<u64>,
    live_at: Vec<usize>,
    live_seen: crate::liveness::Filter,
}
/// Whether a worker interns the values of a candidate (`Rows::interned`) to ask the memos of the
/// invariants about it. The search on one thread interns them anyway when it keeps the state; a worker
/// sends them on as bytes or numbers, so here interning has to save evaluations. After a window of
/// candidates in which it did so for fewer than one in sixteen (`Checker::interning_paid`; the memos
/// start empty), the worker leaves it for a while, twice as long after each such window.
#[derive(Default)]
struct Keying {
    asked: u32,
    paid: u32,
    pause: u64,
    wait: u64,
}
impl Keying {
    const WINDOW: u32 = 1 << 8;
    /// The next candidate is to be interned.
    fn on(&mut self) -> bool {
        if self.pause == 0 {
            return true;
        }
        self.pause -= 1;
        false
    }
    /// A candidate was interned; `paid`: that saved an evaluation.
    fn note(&mut self, paid: bool) {
        self.asked += 1;
        self.paid += paid as u32;
        if self.asked == Self::WINDOW {
            if self.paid < Self::WINDOW / 16 {
                self.wait = (self.wait * 2).max(16 * Self::WINDOW as u64);
                self.pause = self.wait;
            } else {
                self.wait = 0;
            }
            (self.asked, self.paid) = (0, 0);
        }
    }
}
/// The state of `slot`, to be given other values: another one when something kept it.
fn reused(slot: &mut Option<StateRef>, nv: usize) -> StateRef {
    match slot {
        // (ours plus the evaluator's make two)
        Some(b) if Rc::strong_count(b) <= 2 => b.clone(),
        _ => {
            let b = StateData::blank(nv);
            *slot = Some(b.clone());
            b
        }
    }
}
impl Scratch {
    /// A state without values (filled when something needs them), reused unless something kept it.
    fn blank_state(&mut self, nv: usize) -> StateRef {
        reused(&mut self.blank, nv)
    }
}

struct Engine {
    /// the main thread's `Checker::verdicts`, set before each level
    verdicts: Arc<[crate::compile::Verdict]>,
    txs: Vec<Sender<ToWorker>>,
    rx: Receiver<FromWorker>,
    /// anabasis: the workers, joined when the engine is dropped, and what tells them, in the middle of
    /// a level or while they load the specification, that nobody waits for them any more
    threads: Vec<std::thread::JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    fps: Arc<FpSet>,
}
impl Engine {
    /// Starts the workers; they load the specification meanwhile (`wait_ready`).
    fn spawn(cfg: &ParConfig, flags: Flags, busy: &[Arc<Busy>]) -> Result<Engine, String> {
        let (tx, rx) = channel::<FromWorker>();
        let mut txs = vec![];
        let mut threads = vec![];
        let stop = Arc::new(AtomicBool::new(false));
        for i in 0..cfg.workers {
            let (wtx, wrx) = channel::<ToWorker>();
            let (factory, tx, busy) = (cfg.factory.clone(), tx.clone(), busy[i].clone());
            // anabasis: the worker shares its main thread's strings (see `intern`), frees what it
            // allocated when it ends (see `arena`), and says so when it panics
            let strs = crate::intern::string_table();
            let (died, stopped, flags) = (tx.clone(), stop.clone(), flags.clone());
            let spawned = std::thread::Builder::new().name(format!("worker-{}", i + 1)).stack_size(STACK).spawn(move || {
                crate::intern::use_string_table(strs);
                let run = || crate::arena::run(|| worker_main(i, factory, stopped, flags, wrx, tx, busy));
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).is_err() {
                    let _ = died.send(FromWorker::Died);
                }
            });
            txs.push(wtx);
            match spawned {
                Ok(t) => threads.push(t),
                Err(_) => {
                    // (the ones that did start are told to leave)
                    drop(Engine { verdicts: Arc::new([]), txs, rx, threads, stop, fps: Arc::new(FpSet::with_capacity(2)) });
                    return Err("a worker thread could not be started".into());
                }
            }
        }
        drop(tx);
        Ok(Engine { verdicts: Arc::new([]), txs, rx, threads, stop, fps: Arc::new(FpSet::with_capacity(2)) })
    }
    /// anabasis: the next message of a worker. While it waits, the main thread asks its host whether the
    /// run is over, and tells the workers.
    fn recv(&self) -> FromWorker {
        let polls = crate::eval::cancel_enabled();
        let ev = crate::eval::ev();
        loop {
            if polls && !self.stop.load(Ordering::Relaxed) && ev.host.borrow().cancelled() {
                self.stop.store(true, Ordering::Relaxed);
            }
            let m = if polls {
                match self.rx.recv_timeout(std::time::Duration::from_millis(20)) {
                    Err(RecvTimeoutError::Timeout) => continue,
                    m => m.ok(),
                }
            } else {
                self.rx.recv().ok()
            };
            match m {
                Some(FromWorker::Died) | None => panic!("a worker thread stopped unexpectedly"),
                Some(m) => return m,
            }
        }
    }
    /// Waits until every worker has loaded the specification.
    fn wait_ready(self) -> Result<Engine, String> {
        let mut failure = None;
        for _ in 0..self.txs.len() {
            match self.recv() {
                FromWorker::Ready(Ok(())) => {}
                FromWorker::Ready(Err(why)) => {
                    // anabasis: tell sibling workers still loading/compiling to bail out too; keep the first reason
                    self.stop.store(true, Ordering::Relaxed);
                    failure.get_or_insert(why);
                }
                _ => {
                    self.stop.store(true, Ordering::Relaxed);
                    failure.get_or_insert_with(|| "a worker thread stopped unexpectedly".to_string());
                }
            }
        }
        match failure {
            Some(why) => Err(why), // dropping the engine tells the workers to leave
            None => Ok(self),
        }
    }
    /// Hands the workers a level (or the initial states); they report chunks, then `Done` each.
    fn start_job(&self, job: Job) -> Arc<Job> {
        let job = Arc::new(job);
        for tx in &self.txs {
            tx.send(ToWorker::Level(job.clone())).expect("a worker thread stopped unexpectedly");
        }
        job
    }
    /// Has the workers run a claim (see `Claim`).
    fn claim(&mut self, c: Arc<Claim>) {
        for tx in &self.txs {
            tx.send(ToWorker::Claim(c.clone())).expect("a worker thread stopped unexpectedly");
        }
        drop(c);
        self.wait_finished();
    }
    fn wait_finished(&mut self) {
        let mut done = 0;
        while done < self.txs.len() {
            if let FromWorker::Finished = self.recv() {
                done += 1;
            }
        }
    }
    /// Swaps the main thread's fingerprint set with the workers' (it is lent to them for a level, and
    /// taken back after it).
    fn swap_fps(&mut self, fps: &mut FpSet) {
        std::mem::swap(fps, Arc::get_mut(&mut self.fps).expect("parallel search: the fingerprint set is still shared"));
    }
    /// Makes room in the fingerprint set for `more` fingerprints; the workers move a segmented set.
    fn make_room(&mut self, more: usize) {
        let fps = Arc::get_mut(&mut self.fps).expect("parallel search: the fingerprint set is still shared");
        while !fps.segmented() {
            fps.grow();
        }
        let cap = fps.capacity_for(more);
        if cap == fps.capacity() {
            return;
        }
        let old = std::mem::replace(fps, FpSet::with_capacity(2));
        let new = old.empty_like(cap);
        let g = Arc::new(Grow { old, new, next: AtomicUsize::new(0) });
        for tx in &self.txs {
            tx.send(ToWorker::Grow(g.clone())).expect("a worker thread stopped unexpectedly");
        }
        self.wait_finished();
        let g = Arc::into_inner(g).expect("parallel search: a worker still holds the fingerprint set");
        *Arc::get_mut(&mut self.fps).expect("parallel search: the fingerprint set is still shared") = g.new;
    }
    /// Has the workers expand a level; the reports sorted by position, and where they stopped.
    fn run(&mut self, init: bool, frontier: Arc<Batch>, states: usize, lvl: u32, chunk: usize, firsts: Option<Firsts>, dict: Option<Arc<Dict>>) -> (Vec<ChunkOut>, usize) {
        let job = self.start_job(Job::new(init, frontier, lvl, chunk, firsts, dict, self));
        let over = Overrun::new(crate::eval::ev(), init, states, self.txs.len());
        (self.collect(&job, over), job.stop.load(Ordering::Relaxed))
    }
    /// The reports of a job, sorted by position, once every worker is done with it.
    fn collect(&mut self, job: &Job, mut over: Overrun) -> Vec<ChunkOut> {
        let mut chunks = vec![];
        let mut done = 0;
        while done < self.txs.len() {
            match self.recv() {
                FromWorker::Chunk(c) => {
                    over.count(job, &c);
                    chunks.push(c)
                }
                FromWorker::Done => done += 1,
                FromWorker::Ready(_) | FromWorker::Finished | FromWorker::Died => {}
            }
        }
        chunks.sort_by_key(|c| c.start);
        chunks
    }
    /// Has the workers enumerate the initial states (`enumerate_init`); their blocks in order.
    fn run_enum(&mut self, block: usize) -> Vec<ChunkOut> {
        let parts = self.txs.len();
        let job = self.start_job(Job { parts, ..Job::new(true, Arc::new(Batch::new(0)), 0, block, None, None, self) });
        self.collect(&job, Overrun::none())
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for tx in &self.txs {
            let _ = tx.send(ToWorker::Exit);
        }
        // anabasis: the next check of the process starts without the memory and the threads of this one
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// anabasis: a limit of states (`Host::state_limit`) also bounds what the workers find in one level,
/// which can hold many times the states before it. The candidates one worker reports are new states,
/// nearly all different from each other (`local` in `worker_main`, `Firsts`), so once it has more of
/// them than the limit leaves room for, the level is about to pass the limit. The workers then finish
/// the chunks they have and start no other, and the one-worker search goes on from there: it is what
/// passes the limit, finds a violation before it or finishes the level, at the same state as without
/// workers.
struct Overrun {
    room: Option<usize>,
    found: Vec<usize>,
}
impl Overrun {
    fn none() -> Overrun {
        Overrun { room: None, found: vec![] }
    }
    /// For a level that starts with `states` distinct states known.
    fn new(ev: &crate::eval::Evaluator, init: bool, states: usize, workers: usize) -> Overrun {
        let limit = if init { None } else { ev.host.borrow().state_limit() };
        Overrun { room: limit.map(|l| usize::try_from(l).unwrap_or(usize::MAX).saturating_sub(states)), found: vec![0; workers] }
    }
    /// True when the level stops here because of `c`.
    fn count(&mut self, job: &Job, c: &ChunkOut) -> bool {
        let Some(room) = self.room else { return false };
        let n = &mut self.found[c.by as usize];
        *n += c.ent.iter().filter(|e| e.kind == CAND).count();
        let over = *n > room;
        if over {
            job.stop.fetch_min(job.untaken(), Ordering::Relaxed);
            self.room = None;
        }
        over
    }
}

// ---------- the main thread ----------
/// Merges the first `upto` states of a chunk of the level starting at state `a`: new states get ids (in
/// order), their encodings go to `found`. `put` and `get` are the fingerprint set.
#[allow(clippy::too_many_arguments)]
fn merge_chunk(ck: &mut Checker, de: &RefCell<De>, c: &ChunkOut, upto: usize, a: usize, lvl: u32, record: bool, found: &mut Batch, put: &mut dyn FnMut(u64, u32) -> Option<u32>, get: &dyn Fn(u64) -> Option<u32>) {
    let mut at = At::default();
    for k in 0..upto {
        merge_state(ck, de, c, k, &mut at, a, lvl, record, found, put, get);
    }
}
/// Where the successors of the next state of a chunk start: in its entries, and in its encodings.
#[derive(Default)]
struct At {
    ent: usize,
    byte: usize,
}
/// `merge_chunk` for state `k` of the chunk alone, whose successors start `at` (which moves past them).
#[allow(clippy::too_many_arguments)]
#[inline]
fn merge_state(ck: &mut Checker, de: &RefCell<De>, c: &ChunkOut, k: usize, at: &mut At, a: usize, lvl: u32, record: bool, found: &mut Batch, put: &mut dyn FnMut(u64, u32) -> Option<u32>, get: &dyn Fn(u64) -> Option<u32>) {
    let nvars = ck.model.vars.len();
    let sid = a + c.start + k;
    let (generated, entries) = c.src[k];
    ck.generated += generated;
    if let Some(t) = ck.cover.as_deref_mut() {
        t.count(c.acts_of(k));
    }
    if record && ck.bits.is_none() {
        ck.begin_steps(sid);
    }
    let mut fresh = 0u32;
    for _ in 0..entries {
        let e = &c.ent[at.ent];
        at.ent += 1;
        let bytes = &c.bytes[at.byte..at.byte + e.len as usize];
        at.byte += e.len as usize;
        let id = match e.kind {
            CAND => {
                let nid = ck.states.len() as u32;
                match put(e.fp, ck.set_id()) {
                    None => {
                        ck.states.push(ck.empty.clone());
                        ck.note_state(lvl + 1, Some((sid, e.act as usize)), e.fp);
                        found.bytes.extend_from_slice(bytes);
                        found.offs.push(found.bytes.len());
                        fresh += 1;
                        nid
                    }
                    Some(ex) => ex,
                }
            }
            DUP => get(e.fp).expect("parallel search: a duplicate without its original"),
            _ => e.fp as u32,
        };
        if let Some(b) = &mut ck.bits {
            b.to.push(id);
            b.act.push(e.act);
            b.aux.push(c.aux[at.ent - 1]);
            if b.plan.view {
                let w = b.plan.width();
                b.srow.extend_from_slice(&c.slive[(at.ent - 1) * w..at.ent * w]);
            }
        } else if record {
            ck.steps.push(id, e.act);
            ck.steps.push_real(|| de.borrow_mut().state(bytes, nvars));
        }
    }
    if let Some(b) = &mut ck.bits {
        // (as the sequential loop, when a state is expanded)
        let w = b.plan.width();
        b.row.extend_from_slice(&c.live[k * w..(k + 1) * w]);
        b.state_done(sid);
    }
    ck.note_outdeg(fresh);
}
/// `merge_chunk` into the checker's own fingerprint set.
#[allow(clippy::too_many_arguments)]
fn merge_chunk_seq(ck: &mut Checker, de: &RefCell<De>, c: &ChunkOut, upto: usize, a: usize, lvl: u32, record: bool, found: &mut Batch) {
    let mut fps = std::mem::replace(&mut ck.fps, FpSet::with_capacity(2));
    {
        let cell = RefCell::new(&mut fps);
        merge_chunk(ck, de, c, upto, a, lvl, record, found, &mut |fp, id| cell.borrow_mut().put(fp, id), &|fp| cell.borrow().get(fp));
    }
    ck.fps = fps;
}

/// The parallel side of a `Checker`.
pub struct Par {
    cfg: ParConfig,
    engine: Option<Engine>,
    /// the states found by parallel levels, by ascending first id
    store: Vec<Arc<Batch>>,
    /// the states the last parallel level found: the next level, already serialized
    next: Option<Arc<Batch>>,
    /// A level the workers have expanded up to where a periodic liveness check is due, and the states
    /// found in it so far. `Checker::search` runs the check, as with one worker, and the level goes on.
    paused: Option<(Arc<Batch>, Arc<Batch>)>,
    de: RefCell<De>,
    rows: RowMemo,
    /// the numbers of values for numbered levels (see `Dict`); it outlives the workers, as the levels do
    dict: Arc<Dict>,
    t0: f64,
    off: bool,
    /// the workers have the level being searched only because the search has run for 50 ms (`ready`),
    /// and whether something stopped them at such a level (`stop`)
    timed: bool,
    timed_off: bool,
    /// how often a level went back to the sequential search because of an order-dependent operator: one
    /// that goes to the workers whatever the time, and one they had because of it (`timed`)
    strikes: [u32; 2],
    /// for EVERYSTATE_PAR_DEBUG: levels and states searched by the workers, and why they stopped
    stats: (u64, u64, Option<String>),
    /// milliseconds: before the first parallel level, in the workers, in the merge
    times: (f64, f64, f64),
    /// per worker, over all its engines (EVERYSTATE_PAR_DEBUG)
    busy: Vec<Arc<Busy>>,
}

/// What `Par::to_rows` remembers: the ids of composite values of variables, by their encodings. Most
/// values of a state are those of states that became rows before it, and finding an encoding again
/// costs less than decoding the value and finding its node. Emptied when it holds `ROW_MEMO` bytes
/// (an entry counted with what the table and the allocator add to its encoding).
#[derive(Default)]
struct RowMemo {
    ids: HashMap<Box<[u8]>, crate::hashcons::Id, FxBuild>,
    bytes: usize,
    /// per variable, how often its values were found again (`found`)
    vars: Vec<Recur>,
}
/// Of the last `ROW_ROUND` values of a variable looked up, how many were found; `rare` when under one
/// in eight of the round before were: a variable whose value is new in almost every state (a counter,
/// a history) would only fill the memo, so of its new values every eighth is noted.
#[derive(Default, Clone)]
struct Recur {
    looked: u32,
    hits: u32,
    news: u32,
    rare: bool,
}
const ROW_MEMO: usize = 16 << 20;
const ROW_ROUND: u32 = 1 << 12;
impl RowMemo {
    /// A value of variable `k` was looked up.
    fn found(&mut self, k: usize, hit: bool) {
        let v = &mut self.vars[k];
        v.looked += 1;
        v.hits += hit as u32;
        if v.looked == ROW_ROUND {
            v.rare = v.hits * 8 < v.looked;
            (v.looked, v.hits) = (0, 0);
        }
    }
    /// A new value of variable `k`, with id `x` and encoding `b`.
    fn note(&mut self, k: usize, b: &[u8], x: crate::hashcons::Id) {
        let v = &mut self.vars[k];
        v.news = v.news.wrapping_add(1);
        if v.rare && v.news % 8 != 0 {
            return;
        }
        if self.bytes >= ROW_MEMO {
            self.ids = Default::default();
            self.bytes = 0;
        }
        self.bytes += b.len() + 48;
        self.ids.insert(b.into(), x);
    }
}

/// Called once before the search loop.
fn flags_of(ck: &Checker) -> Flags {
    Flags { check_deadlock: ck.opts.check_deadlock, record: ck.opts.record_graph, keep_states: ck.steps.keeps_real(), bits: ck.bits.is_some(), real: ck.bits.as_ref().is_some_and(|b| b.real), cover: ck.cover.is_some(), continuation: ck.opts.continuation, watch: ck.opts.watch.clone() }
}
pub fn prepare(ck: &mut Checker) {
    if let Some(cfg) = ck.opts.par.clone() {
        if cfg.workers > 1 {
            let t0 = ck.t_start;
            // anabasis: workers are spawned lazily in `Par::ready` only when a level reaches the
            // parallel threshold, avoiding W redundant model builds and thread joins on small checks.
            let busy: Vec<Arc<Busy>> = (0..cfg.workers).map(|_| Arc::default()).collect();
            ck.par = Some(Box::new(Par { cfg, engine: None, store: vec![], next: None, paused: None, de: RefCell::new(De::default()), rows: RowMemo::default(), dict: Arc::new(Dict::new()), t0, off: false, timed: false, timed_off: false, strikes: [0, 0], stats: (0, 0, None), times: (0.0, 0.0, 0.0), busy }));
            ck.level_end = ck.head;
        }
    }
}

/// Called with the candidates for initial states, before any of them is looked at. Returns how many of
/// them (from the first) the workers have dealt with; the sequential code goes on with the rest.
pub fn init(ck: &mut Checker, found: &[StateRef], events: &mut dyn Events) -> usize {
    with_par(ck, 0, |par, ck| par.init(ck, found, events))
}

/// `f` of the parallel search, taken out of the checker meanwhile; `none` without one.
fn with_par<T>(ck: &mut Checker, none: T, f: impl FnOnce(&mut Par, &mut Checker) -> T) -> T {
    match ck.par.take() {
        Some(mut par) => {
            let r = f(&mut par, ck);
            ck.par = Some(par);
            r
        }
        None => none,
    }
}

/// Whether the workers may be asked to enumerate the initial states (`init_enum`): None if not, else
/// whether they are to be asked at once (EVERYSTATE_PAR_MIN, as for a level).
pub fn may_enumerate(ck: &Checker) -> Option<bool> {
    ck.par.as_ref().filter(|p| !p.off).map(|p| p.cfg.eager)
}

/// Has the workers enumerate the initial states and check them, as `init` does with the states the
/// main thread found. True when they have, for every state; false when nothing was done and the
/// sequential code has to enumerate them (something stopped a worker, or there are no workers).
pub fn init_enum(ck: &mut Checker, events: &mut dyn Events) -> bool {
    with_par(ck, false, |par, ck| par.init_enum(ck, events))
}

/// Called at the first state of every level, and where one was paused (`Par::paused`). True when the
/// workers searched the level, to its end, to a pause or to a state the sequential search has to look
/// at; `ck.head` has moved accordingly.
pub fn level(ck: &mut Checker, events: &mut dyn Events) -> bool {
    let r = with_par(ck, None, |par, ck| Some(par.level(ck, events)));
    if ck.par.as_ref().is_none_or(|p| p.off) {
        ck.level_end = usize::MAX;
    }
    r.unwrap_or(false)
}

/// Called before a periodic liveness check, which reads the queue too (`Liveness::as_searched`).
pub fn hand_over(ck: &mut Checker) {
    with_par(ck, (), |par, ck| par.hand_over(ck))
}

/// Called when the search is over: the workers leave, and the states are rebuilt when the caller will
/// read them all (`-dump`, liveness).
/// anabasis: skips `hand_over` when `cancelled` so a stopped run neither allocates rows nor reads an
/// aborted level.
pub fn finish(ck: &mut Checker, cancelled: bool) {
    with_par(ck, (), |par, ck| {
        if par.paused.take().is_some() {
            par.stats.2 = Some("liveness violation in a periodic check".into());
        }
        if std::env::var_os("EVERYSTATE_PAR_DEBUG").is_some() {
            // Linux: CPU time of this thread and of all threads, in ms (the workers are still alive)
            let cpu = |path: &std::path::Path| std::fs::read_to_string(path).ok().and_then(|t| t.split_whitespace().next().and_then(|x| x.parse::<f64>().ok())).unwrap_or(0.0) / 1e6;
            let main = cpu(std::path::Path::new("/proc/thread-self/schedstat"));
            let all: f64 = std::fs::read_dir("/proc/self/task").map(|d| d.flatten().map(|e| cpu(&e.path().join("schedstat"))).sum()).unwrap_or(0.0);
            eprintln!("par cpu: {:.0} ms main thread, {:.0} ms other threads", main, all - main);
            eprintln!("par: {} levels, {} of {} states expanded by workers, {} handed back{}", par.stats.0, par.stats.1, ck.head, par.strikes[0] + par.strikes[1], par.stats.2.as_ref().map_or(String::new(), |w| format!("; stopped: {}", w)));
            eprintln!("par times: {:.0} ms before, {:.0} ms workers, {:.0} ms merge, {:.0} ms total", par.times.0, par.times.1, par.times.2, ck.ev.host.borrow().now_ms() - par.t0);
            if par.stats.0 > 0 {
                for b in &par.busy {
                    let (ns, n) = (b.ns.load(Ordering::Relaxed), b.states.load(Ordering::Relaxed));
                    eprintln!("par: worker: {:.1} ms on levels, {} states, {:.0} ns per state", ns as f64 / 1e6, n, ns as f64 / n.max(1) as f64);
                }
            }
        }
        par.engine = None;
        if !cancelled && ck.opts.record_graph && ck.bits.is_none() {
            par.hand_over(ck);
        }
        par.store = vec![];
        par.rows = RowMemo::default();
    })
}

impl Par {
    /// State `i`, which the parallel search found; None when its level has been released (`release`).
    pub fn load(&self, i: usize, nvars: usize) -> Option<StateRef> {
        let b = self.store[..self.store.partition_point(|b| b.base <= i)].last()?;
        if i - b.base >= b.len() {
            return None;
        }
        Some(match b.nums(i - b.base) {
            Some(xs) => {
                let mut de = self.de.borrow_mut();
                StateData::new(xs.iter().map(|&x| self.dict.value(&mut de, x)).collect())
            }
            None => self.de.borrow_mut().state(b.get(i - b.base), nvars),
        })
    }
    /// The levels whose states have all been expanded are not kept (`Checker::lean`).
    fn release(&mut self, ck: &mut Checker) {
        if ck.lean {
            let head = ck.head;
            ck.states.release(head);
            self.store.retain(|b| b.base + b.len() > head);
        }
    }
    /// The states before `upto` become rows of ids, as the one-thread search keeps the states of a
    /// recorded graph (`Checker::rows`), in the order of their numbers. The encodings of whole levels
    /// among them are not kept.
    fn to_rows(&mut self, ck: &mut Checker, upto: usize) {
        let nv = ck.model.vars.len();
        self.rows.vars.resize(nv, Recur::default());
        for i in ck.store.count()..upto {
            let b = self.store[..self.store.partition_point(|b| b.base <= i)].last().filter(|b| i - b.base < b.len());
            let sb = match b {
                Some(b) if b.nums.is_none() => b.get(i - b.base),
                _ => {
                    // (without variables there is no row, and the placeholder is the state)
                    let s = self.load(i, nv).unwrap_or_else(|| ck.empty.clone());
                    s.with(|v| ck.store.push_values(v));
                    continue;
                }
            };
            // an encoded state, one variable after the other: a composite value met before is known
            // by its encoding (`RowMemo`)
            let mut de = self.de.borrow_mut();
            let mut pos = 0;
            for k in 0..nv {
                let start = pos;
                let len = get_u(sb, &mut pos) as usize;
                let (at, end) = (pos, pos + len);
                pos = end;
                let memo = sb[at] >= T_TUPLE;
                if memo {
                    let known = self.rows.ids.get(&sb[start..end]).copied();
                    self.rows.found(k, known.is_some());
                    if let Some(x) = known {
                        ck.store.push_id(x);
                        continue;
                    }
                }
                let mut p = at;
                let v = de.value(sb, &mut p);
                debug_assert_eq!(p, end);
                if let (Some(x), true) = (ck.store.push_value(&v), memo) {
                    self.rows.note(k, &sb[start..end], x);
                }
            }
        }
        let kept = ck.store.count();
        self.store.retain(|b| b.base + b.len() > kept);
    }
    /// The sequential code is about to read the states found so far. Where they are kept as rows, they
    /// all become rows, as the one-thread search has them; otherwise each is decoded when it is read
    /// (`Checker::state_at`): the queue as values that share nothing takes many times its bytes.
    fn hand_over(&mut self, ck: &mut Checker) {
        if ck.rows {
            self.to_rows(ck, ck.states.len());
        }
    }
    /// `merge_chunk_seq`, one state at a time, with the check of safety-shaped temporal properties that
    /// `Checker::search` makes after each, on the checker as the one-thread search has it at that
    /// point. True when it ends the search: its result is in `ck.live_hit`, and the rest of the level
    /// is dropped.
    #[allow(clippy::too_many_arguments)]
    fn merge_checked(&mut self, ck: &mut Checker, events: &mut dyn Events, c: &ChunkOut, upto: usize, a: usize, lvl: u32, record: bool, found: &mut Batch) -> bool {
        // the fingerprint set is out of the checker while a state is merged (as in `merge_chunk_seq`),
        // and back in it while a check runs
        let mut fps = std::mem::replace(&mut ck.fps, FpSet::with_capacity(2));
        let mut at = At::default();
        for k in 0..upto {
            let sid = a + c.start + k;
            {
                let cell = RefCell::new(&mut fps);
                merge_state(ck, &self.de, c, k, &mut at, a, lvl, record, found, &mut |fp, id| cell.borrow_mut().put(fp, id), &|fp| cell.borrow().get(fp));
            }
            // State `sid` is expanded: does it complete a counterexample to a safety-shaped temporal
            // property? The check reads no state past this level, and those are rows (`level`).
            std::mem::swap(&mut ck.fps, &mut fps);
            ck.head = sid + 1;
            ck.cur_level = lvl;
            if found.len() > 0 {
                ck.depth = ck.depth.max(lvl + 1);
            }
            ck.sync_stats();
            // (`-continue`: the violations so far come before what that check prints)
            let hit = ck.report_marked(events).or_else(|| crate::liveness::expanded(ck, sid));
            std::mem::swap(&mut ck.fps, &mut fps);
            if let Some(r) = hit {
                ck.fps = fps;
                self.stop_at_violation(ck, r, found);
                return true;
            }
        }
        ck.fps = fps;
        false
    }
    /// A temporal property checked during the search is violated, and the search ends with `r`. The
    /// states found so far are kept: the counterexample may lead through them.
    fn stop_at_violation(&mut self, ck: &mut Checker, r: crate::checker::CheckResult, found: &mut Batch) {
        ck.live_hit = Some(r);
        if found.len() > 0 {
            self.store.push(Arc::new(std::mem::replace(found, Batch::new(ck.states.len()))));
        }
        self.off = true;
        self.engine = None;
        self.next = None;
        self.stats.2 = Some("violation of a temporal property during the search".into());
    }
    /// From here on the search is sequential.
    fn give_up(&mut self, ck: &mut Checker, events: &mut dyn Events, why: &str) {
        self.off = true;
        self.engine = None;
        self.next = None;
        self.hand_over(ck);
        self.stats.2 = Some(why.to_string());
        events.note(&format!("The search continues with 1 worker instead of {}: {}.", self.cfg.workers, why));
    }

    /// The workers cannot go on, because of `why`: `give_up`, unless they have this level only because the
    /// search has run for 50 ms (`timed`). Then nothing is said, since what is printed must not depend on
    /// the clock: from here on only the levels that go to the workers whatever the time do (at least
    /// `BIG_LEVEL` states, or `EVERYSTATE_PAR_MIN`), and if the reason holds there it is given there.
    fn stop(&mut self, ck: &mut Checker, events: &mut dyn Events, why: &str) {
        if !self.timed {
            return self.give_up(ck, events, why);
        }
        self.timed_off = true;
        self.stats.2 = Some(format!("{} (said at a level of {} states or more, if one comes)", why, BIG_LEVEL));
        self.engine = None;
        self.next = None;
        self.hand_over(ck);
    }

    /// A worker met a state that only the sequential search may expand (an operator whose effect depends
    /// on the order of exploration, a value that cannot be passed on). The sequential search finishes
    /// this level from that state on, which keeps every such effect in its sequential order; the next
    /// level goes to the workers again. They are replaced, because the abandoned evaluation may have left
    /// something behind in their evaluators. The third time is the last (counted apart for the levels the
    /// workers have because of the clock, see `stop`).
    fn strike(&mut self, ck: &mut Checker, events: &mut dyn Events, why: &str) {
        let k = &mut self.strikes[self.timed as usize];
        *k += 1;
        if *k >= 3 {
            return self.stop(ck, events, why);
        }
        self.engine = None;
        self.next = None;
        self.hand_over(ck);
    }

    /// Whether `n` states are worth handing to the workers; starts them when they are. (Starting them
    /// takes a few milliseconds; a level of `BIG_LEVEL` states takes longer than that on one thread.)
    /// A smaller level goes to them once the search has run for 50 ms (`timed`).
    fn ready(&mut self, ck: &mut Checker, events: &mut dyn Events, n: usize) -> bool {
        // anabasis: do not start workers or hand them another level once cancelled.
        if ck.ev.host.borrow().cancelled() {
            return false;
        }
        if !self.off && crate::intern::workers() < 2 {
            self.give_up(ck, events, "the specification reads TLCGet(\"config\")");
        }
        self.timed = !(self.cfg.eager || n >= BIG_LEVEL);
        if self.off || n < self.cfg.min_frontier || (self.timed && (self.timed_off || ck.ev.host.borrow().now_ms() - self.t0 < 50.0)) {
            return false;
        }
        if ck.reads_trace() {
            // (its value is the order of the search, and it may be asked for in any state)
            self.stop(ck, events, "the specification reads Trace");
            return false;
        }
        if self.engine.is_none() {
            let ts = ck.ev.host.borrow().now_ms();
            let started = Engine::spawn(&self.cfg, flags_of(ck), &self.busy).and_then(Engine::wait_ready);
            if std::env::var_os("EVERYSTATE_PAR_DEBUG").is_some() {
                eprintln!("par: workers started in {:.1} ms, {:.1} ms after the search began", ck.ev.host.borrow().now_ms() - ts, ts - self.t0);
            }
            // anabasis: if a time/memory/state limit tripped while workers were starting, drop them
            // cleanly without logging a fallback note or calling `hand_over`.
            if ck.ev.host.borrow().cancelled() {
                return false;
            }
            match started {
                Ok(e) => self.engine = Some(e),
                Err(why) => {
                    self.stop(ck, events, &why);
                    return false;
                }
            }
        }
        self.engine.as_mut().unwrap().verdicts = ck.verdicts().into();
        true
    }
    fn chunk(&self, n: usize) -> usize {
        if self.cfg.chunk > 0 { self.cfg.chunk } else { (n / (self.cfg.workers * 8)).clamp(1, 256) }
    }

    fn init(&mut self, ck: &mut Checker, cands: &[StateRef], events: &mut dyn Events) -> usize {
        let n = cands.len();
        let nvars = ck.model.vars.len();
        if !self.ready(ck, events, n) {
            return 0;
        }
        let mut f = Batch::new(0);
        for s in cands {
            if !ser_state(s, nvars, &mut f.bytes) {
                self.stop(ck, events, UNSENDABLE);
                return 0;
            }
            f.offs.push(f.bytes.len());
        }
        let frontier = Arc::new(f);
        let t1 = ck.ev.host.borrow().now_ms();
        if self.stats.0 == 0 && self.times.0 == 0.0 {
            self.times.0 = t1 - self.t0;
        }
        let chunk = self.chunk(n);
        let eng = self.engine.as_mut().unwrap();
        eng.swap_fps(&mut ck.fps);
        let (chunks, stop) = eng.run(true, frontier.clone(), 0, 1, chunk, None, None);
        eng.swap_fps(&mut ck.fps);
        let t2 = ck.ev.host.borrow().now_ms();
        self.times.1 += t2 - t1;
        // anabasis: skip merging initial states if already cancelled (timeout/memory limit)
        if ck.ev.host.borrow().cancelled() {
            return n;
        }
        self.init_merge(ck, events, &frontier, chunks, stop, t2)
    }

    fn init_enum(&mut self, ck: &mut Checker, events: &mut dyn Events) -> bool {
        // (unless the workers start at once, the enumeration comes to them because it took 50 ms: as a
        // level that is not large)
        if !self.ready(ck, events, if self.cfg.eager { usize::MAX } else { self.cfg.min_frontier }) {
            return ck.ev.host.borrow().cancelled();
        }
        let t1 = ck.ev.host.borrow().now_ms();
        if self.stats.0 == 0 && self.times.0 == 0.0 {
            self.times.0 = t1 - self.t0;
        }
        let block = if self.cfg.chunk > 0 { self.cfg.chunk } else { INIT_BLOCK };
        let chunks = self.engine.as_mut().unwrap().run_enum(block);
        // anabasis: skip merging initial states if already cancelled (timeout/memory limit)
        if ck.ev.host.borrow().cancelled() {
            return true;
        }
        let debug = std::env::var_os("EVERYSTATE_PAR_DEBUG").is_some();
        if chunks.iter().any(|c| c.event.is_some()) {
            if debug {
                eprintln!("par: initial states: the workers stopped, the main thread enumerates them");
            }
            // (new workers next time: the evaluation they gave up may have left something behind)
            self.engine = None;
            return false;
        }
        // the states in the order of the blocks, which is the order one thread finds them in
        let mut frontier = Batch::new(0);
        let mut outs = Vec::with_capacity(chunks.len());
        for mut c in chunks {
            c.start = frontier.len();
            let mut from = 0;
            for &end in &c.cands {
                frontier.bytes.extend_from_slice(&c.bytes[from..end as usize]);
                frontier.offs.push(frontier.bytes.len());
                from = end as usize;
            }
            c.bytes = vec![];
            c.cands = vec![];
            outs.push(c);
        }
        let t2 = ck.ev.host.borrow().now_ms();
        self.times.1 += t2 - t1;
        let n = frontier.len();
        let p = self.init_merge(ck, events, &frontier, outs, usize::MAX, t2);
        debug_assert_eq!(p, n);
        if debug {
            eprintln!("par: initial states: {} candidates found by the workers in blocks of {} leaves", n, block);
        }
        true
    }

    /// Takes the workers' reports on the candidates for initial states, `frontier`, up to where they
    /// stopped, as the sequential code would (see `init`).
    fn init_merge(&mut self, ck: &mut Checker, events: &mut dyn Events, frontier: &Batch, chunks: Vec<ChunkOut>, stop: usize, t2: f64) -> usize {
        let n = frontier.len();
        let p = stop.min(n);
        let mut found = Batch::new(ck.states.len());
        let (upto, event) = ChunkOut::upto(chunks.iter(), 0, p);
        for (c, upto) in chunks.iter().zip(upto) {
            let mut ei = 0;
            for k in 0..upto {
                ck.generated += 1;
                ck.init_generated += 1;
                if c.src[k].1 == 0 {
                    continue;
                }
                let e = &c.ent[ei];
                ei += 1;
                let nid = ck.states.len() as u32;
                if ck.fps.put(e.fp, ck.set_id()).is_none() {
                    ck.states.push(ck.empty.clone());
                    ck.note_state(1, None, e.fp);
                    ck.inits.push(nid);
                    ck.depth = ck.depth.max(1);
                    ck.init_distinct += 1;
                    found.bytes.extend_from_slice(frontier.get(c.start + k));
                    found.offs.push(found.bytes.len());
                }
            }
        }
        self.stats.1 += p as u64;
        self.times.2 += ck.ev.host.borrow().now_ms() - t2;
        if found.len() > 0 {
            let found = Arc::new(found);
            self.release(ck);
            self.store.push(found.clone());
            if p == n {
                self.next = Some(found);
            }
        }
        if p < n {
            match event {
                Some(Event::Fallback(why)) => self.strike(ck, events, &why),
                Some(Event::WatchHit) => {
                    self.engine = None;
                    self.next = None;
                    self.hand_over(ck);
                }
                _ => {
                    // (`-continue`: the workers have the levels after the initial states again)
                    self.off = !ck.opts.continuation;
                    self.engine = None;
                    self.next = None;
                    self.hand_over(ck);
                    self.stats.2 = self.off.then(|| "violation or error".into());
                }
            }
        }
        p
    }

    /// A level whose workers find successors as ids (`expand_ids`), without the state graph. In two
    /// steps, both on the workers: they expand the level, each chunk's candidates for new states in
    /// state order; then they put the candidates into the fingerprint set, each worker the fingerprints
    /// of its own segments of the set (`Claim`), in the order of the level, so that the first occurrence
    /// of a fingerprint is the one the sequential search meets first. The main thread only numbers the
    /// new states in that order. (The ids kept in the set are not those of the states: nothing reads
    /// them without the state graph.)
    fn level_ids(&mut self, ck: &mut Checker, events: &mut dyn Events, frontier: Arc<Batch>, lvl: u32, chunk: usize, t1: f64) -> bool {
        // anabasis: bail out before allocating Firsts/chunks when already cancelled
        if ck.ev.host.borrow().cancelled() {
            return true;
        }
        let (a, n) = (frontier.base, frontier.len());
        let eng = self.engine.as_mut().unwrap();
        eng.swap_fps(&mut ck.fps);
        // (room for a few new fingerprints per state, those of states outside the constraints among
        // them; more than that only makes candidates)
        let firsts = Firsts::new((4 * n).next_power_of_two().max(1 << 12));
        let (chunks, stop) = eng.run(false, frontier, ck.states.len(), lvl, chunk, Some(firsts), Some(self.dict.clone()));
        let t2 = ck.ev.host.borrow().now_ms();
        self.times.1 += t2 - t1;
        // anabasis: if cancelled during worker expansion (e.g. memory limit or timeout),
        // drop chunks and skip make_room / Claim / found allocations before returning to stopped().
        if ck.ev.host.borrow().cancelled() {
            drop(chunks);
            eng.swap_fps(&mut ck.fps);
            return true;
        }
        ck.cont.marked.extend(chunks.iter().flat_map(|c| &c.marked));
        // the level ends at the first state a worker stopped at
        let p = stop.min(n);
        let (states, event) = ChunkOut::upto(chunks.iter(), 0, p);
        // (per chunk, its entries that count)
        let upto: Vec<usize> = chunks.iter().zip(&states).map(|(c, &u)| c.src[..u].iter().map(|x| x.1 as usize).sum()).collect();
        let cands = upto.iter().sum();
        eng.make_room(cands);
        if ck.ev.host.borrow().cancelled() {
            drop(chunks);
            eng.swap_fps(&mut ck.fps);
            return true;
        }
        let wins = (0..CLAIM_GROUPS).map(|_| Default::default()).collect();
        let claim = Arc::new(Claim { chunks, upto, fps: eng.fps.clone(), next: AtomicUsize::new(0), wins });
        let tb = ck.ev.host.borrow().now_ms();
        eng.claim(claim.clone());
        let tc = ck.ev.host.borrow().now_ms();
        let Claim { chunks, wins, fps: shared, .. } = Arc::into_inner(claim).expect("parallel search: a worker still holds the claim");
        if ck.ev.host.borrow().cancelled() {
            drop(chunks);
            drop(wins);
            drop(shared);
            eng.swap_fps(&mut ck.fps);
            return true;
        }
        // per chunk, one bit per entry: a new state
        let mut win: Vec<Vec<u64>> = chunks.iter().map(|c| vec![0; c.ent.len().div_ceil(64)]).collect();
        let mut news = 0;
        for w in wins {
            let w = w.into_inner().unwrap();
            news += w.len();
            for (ci, ei) in w {
                win[ci as usize][ei as usize / 64] |= 1 << (ei % 64);
            }
        }
        drop(shared);
        eng.swap_fps(&mut ck.fps);
        // the new states, numbered in the order of the level
        let nv = ck.model.vars.len();
        let mut found = Batch::numbered(ck.states.len(), nv);
        let nums = &mut found.nums.as_mut().unwrap().1;
        nums.reserve(news * nv);
        for (ci, c) in chunks.iter().enumerate() {
            debug_assert!(c.bytes.is_empty(), "a numbered level has no encodings");
            if found.found_by.last().is_none_or(|r| r.1 != c.by) {
                found.found_by.push((nums.len() / nv.max(1), c.by));
            }
            let mut ei = 0;
            for k in 0..states[ci] {
                let sid = a + c.start + k;
                let (generated, entries) = c.src[k];
                ck.generated += generated;
                if let Some(t) = ck.cover.as_deref_mut() {
                    t.count(c.acts_of(k));
                }
                let mut fresh = 0u32;
                for _ in 0..entries {
                    let e = &c.ent[ei];
                    if win[ci][ei / 64] >> (ei % 64) & 1 == 1 {
                        ck.states.push(ck.empty.clone());
                        ck.note_state(lvl + 1, Some((sid, e.act as usize)), e.fp);
                        nums.extend_from_slice(&c.nums[ei * nv..(ei + 1) * nv]);
                        fresh += 1;
                    }
                    ei += 1;
                }
                ck.note_outdeg(fresh);
            }
        }
        debug_assert!(NO_PARENT as usize > ck.states.len());
        if std::env::var_os("EVERYSTATE_PAR_DEBUG").is_some() {
            let td = ck.ev.host.borrow().now_ms();
            eprintln!("par: level {}: {} states, {} candidates, {} new; expand {:.1} ms, prepare {:.1} ms, claim {:.1} ms, number {:.1} ms", lvl, p, cands, found.len(), t2 - t1, tb - t2, tc - tb, td - tc);
        }
        ck.head = a + p;
        ck.cur_level = lvl;
        self.stats.0 += 1;
        self.stats.1 += p as u64;
        self.times.2 += ck.ev.host.borrow().now_ms() - t2;
        self.end_level(ck, events, found, p == n, event)
    }

    /// The level that `ck.head` is in, for the workers, and the states found in it so far; None when it
    /// is searched sequentially.
    fn open_level(&mut self, ck: &mut Checker, events: &mut dyn Events) -> Option<(Arc<Batch>, Batch)> {
        if let Some((frontier, found)) = self.paused.take() {
            ck.level_end = found.base;
            self.store.retain(|b| !Arc::ptr_eq(b, &found));
            return Some((frontier, Arc::into_inner(found).expect("parallel search: the states of a paused level are still shared")));
        }
        let (a, b) = (ck.head, ck.states.len());
        let n = b - a;
        let nvars = ck.model.vars.len();
        if !self.ready(ck, events, n) {
            self.next = None;
            if !ck.ev.host.borrow().cancelled() {
                self.hand_over(ck);
            }
            return None;
        }
        let frontier = match self.next.take() {
            Some(f) if f.base == a && f.len() == n => f,
            _ => {
                let mut f = Batch::new(a);
                for i in a..b {
                    // (the workers may have found the beginning of the level: `strike`)
                    let s = self.load(i, nvars).unwrap_or_else(|| ck.state_at(i));
                    if !ser_state(&s, nvars, &mut f.bytes) {
                        self.stop(ck, events, UNSENDABLE);
                        return None;
                    }
                    f.offs.push(f.bytes.len());
                }
                Arc::new(f)
            }
        };
        Some((frontier, Batch::new(b)))
    }
    /// The level `frontier` stops at `ck.head` for a periodic liveness check, which may read the states
    /// `found` in it (`paused`).
    fn pause(&mut self, ck: &mut Checker, frontier: Arc<Batch>, found: Batch) {
        let found = Arc::new(found);
        if found.len() > 0 {
            ck.depth = ck.depth.max(ck.cur_level + 1);
            self.store.push(found.clone());
        }
        self.paused = Some((frontier, found));
        ck.level_end = ck.head;
    }

    fn level(&mut self, ck: &mut Checker, events: &mut dyn Events) -> bool {
        let Some((frontier, mut found)) = self.open_level(ck, events) else { return false };
        let (a, n) = (frontier.base, frontier.len());
        // (as far as the next periodic liveness check, when that is due in this level)
        let span = ck.head - a..n.min(ck.live_next - a);
        let lvl = ck.level_of(a);
        let chunk = self.chunk(span.len());
        let t1 = ck.ev.host.borrow().now_ms();
        if self.stats.0 == 0 && self.times.0 == 0.0 {
            self.times.0 = t1 - self.t0;
        }
        if ck.is_flat() && !ck.opts.record_graph && ck.caching() {
            // (the workers find successors as ids: see `level_ids`, which records no graph and checks
            // nothing between two states; temporal properties record the graph anyway)
            return self.level_ids(ck, events, frontier, lvl, chunk, t1);
        }
        let eng = self.engine.as_mut().unwrap();
        // The workers read the fingerprint set while they run, and the chunks they finish are merged
        // meanwhile, in state order, into the same set (which has room for them; see `FpSet`). A chunk
        // is merged early only when it and every chunk before it are whole; the rest waits for the end
        // of the level, when it is known where the workers stopped. So does the rest of the level once
        // the set has no room left without growing, which it can do only when nobody reads it.
        eng.swap_fps(&mut ck.fps);
        let job = eng.start_job(Job { span: span.clone(), ..Job::new(false, frontier.clone(), lvl, chunk, None, None, eng) });
        let mut over = Overrun::new(ck.ev, false, ck.states.len(), eng.txs.len());
        let record = ck.opts.record_graph;
        // Safety-shaped temporal properties are checked between two states of the merge, which then
        // runs at the end of the level only, in state order (see `merge_checked`).
        let checked = ck.onfly.is_some();
        if ck.rows {
            // the states of the levels before this one are all expanded: they become rows while the
            // workers expand this level (and this level too where those checks read it)
            self.to_rows(ck, if checked { a + n } else { a });
        }
        let eng = self.engine.as_mut().unwrap();
        let mut pos = span.start;
        let mut pending: std::collections::BTreeMap<usize, ChunkOut> = Default::default();
        let mut early = !checked;
        let mut merge_ms = 0.0;
        let mut done = 0;
        while done < eng.txs.len() {
            match eng.recv() {
                FromWorker::Chunk(c) => {
                    if over.count(&job, &c) {
                        // (a chunk past the stop is not merged)
                        early = false;
                    }
                    ck.cont.marked.extend(&c.marked);
                    pending.insert(c.start, c);
                }
                FromWorker::Done => done += 1,
                FromWorker::Ready(_) | FromWorker::Finished | FromWorker::Died => {}
            }
            while early {
                let whole = match pending.get(&pos) {
                    Some(c) => c.event.is_none() && c.done == chunk.min(span.end - c.start),
                    None => break,
                };
                let c = pending.remove(&pos).unwrap();
                let cands = c.ent.iter().filter(|e| e.kind == CAND).count();
                if !whole || !job.fps.room(cands) {
                    pending.insert(c.start, c);
                    early = false;
                    break;
                }
                let tm = ck.ev.host.borrow().now_ms();
                merge_chunk(ck, &self.de, &c, c.done, a, lvl, record, &mut found, &mut |fp, id| job.fps.put_shared(fp, id).expect("parallel search: no room in the fingerprint set"), &|fp| job.fps.get(fp));
                merge_ms += ck.ev.host.borrow().now_ms() - tm;
                pos += c.done;
            }
        }
        let stop = job.stop.load(Ordering::Relaxed);
        drop(job);
        self.engine.as_mut().unwrap().swap_fps(&mut ck.fps);
        // anabasis: skip sequential merge if cancelled during the level; keep any states already
        // placed in `ck.states` by early merge so `self.store` stays consistent.
        if ck.ev.host.borrow().cancelled() {
            drop(pending);
            if found.len() > 0 {
                self.store.push(Arc::new(found));
            }
            return true;
        }

        let t2 = ck.ev.host.borrow().now_ms();
        self.times.1 += t2 - t1;
        self.times.2 += merge_ms;
        // merge, in state order, everything before the first state a worker stopped at
        let p = stop.min(span.end);
        let (upto, event) = ChunkOut::upto(pending.values(), pos, p);
        for (c, upto) in pending.values().zip(upto) {
            if upto == 0 {
                continue;
            }
            if !checked {
                merge_chunk_seq(ck, &self.de, c, upto, a, lvl, record, &mut found);
            } else if self.merge_checked(ck, events, c, upto, a, lvl, record, &mut found) {
                return true;
            }
        }
        debug_assert!(NO_PARENT as usize > ck.states.len());
        ck.head = a + p;
        ck.cur_level = lvl;
        self.stats.0 += (span.start == 0) as u64;
        self.stats.1 += (p - span.start) as u64;
        self.times.2 += ck.ev.host.borrow().now_ms() - t2;
        if p == span.end && p < n {
            self.pause(ck, frontier, found);
            return true;
        }
        self.end_level(ck, events, found, p == n, event)
    }
    /// After a level: `found` is the next one (`complete`: the workers expanded the whole level), else
    /// the sequential search takes over at `ck.head` because of `event`.
    fn end_level(&mut self, ck: &mut Checker, events: &mut dyn Events, found: Batch, complete: bool, event: Option<Event>) -> bool {
        let lvl = ck.cur_level;
        if found.len() > 0 {
            ck.depth = ck.depth.max(lvl + 1);
            let found = Arc::new(found);
            self.release(ck);
            self.store.push(found.clone());
            if complete {
                self.next = Some(found);
            }
        }
        if !complete {
            match event {
                Some(Event::Fallback(why)) => self.strike(ck, events, &why),
                // anabasis: the workers stopped for the limit of states (`Overrun`) or a multi-rule
                // watched violation (`WatchHit`). The sequential search handles it in exact order,
                // and new workers have the next level.
                None | Some(Event::WatchHit) => {
                    self.engine = None;
                    self.next = None;
                    self.hand_over(ck);
                }
                _ => {
                    // the sequential search re-expands state `head` and reports what the worker met
                    self.off = true;
                    self.engine = None;
                    self.next = None;
                    self.hand_over(ck);
                    self.stats.2 = Some("violation or error".into());
                }
            }
            return true;
        }
        events.progress(ck.depth, ck.generated, ck.states.len() as u64, (ck.states.len() - ck.head) as u64);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checker::{CheckOptions, LnCheck};
    use crate::host::HostRef;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct NoteEvents {
        notes: Vec<String>,
    }
    impl Events for NoteEvents {
        fn note(&mut self, text: &str) {
            self.notes.push(text.to_string());
        }
    }

    struct CancelHost {
        cancelled: Arc<AtomicBool>,
        t0: Instant,
    }
    impl Host for CancelHost {
        fn read_file(&self, path: &str) -> Result<Vec<u8>, String> {
            Err(path.to_string())
        }
        fn write_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
            Err(path.to_string())
        }
        fn append_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
            Err(path.to_string())
        }
        fn exists(&self, _: &str) -> bool {
            false
        }
        fn env(&self) -> Vec<(String, String)> {
            vec![]
        }
        fn exec(&self, _: &[String], _: Option<&[(String, String)]>) -> Result<(i32, String, String), String> {
            Err("not available".into())
        }
        fn print(&self, _: &str) {}
        fn now_ms(&self) -> f64 {
            self.t0.elapsed().as_secs_f64() * 1000.0
        }
        fn cancelled(&self) -> bool {
            self.cancelled.load(Ordering::Relaxed)
        }
        fn has_cancel(&self) -> bool {
            true
        }
    }

    struct RunOut {
        status: &'static str,
        distinct: u64,
        generated: u64,
        depth: u32,
        notes: Vec<String>,
        trace: Vec<Vec<String>>,
    }

    fn run_spec(
        spec: &str,
        cfg_text: &str,
        workers: usize,
        make_host: impl FnOnce() -> HostRef + Send + 'static,
        factory: Option<Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync>>,
    ) -> RunOut {
        // Run inside `arena::run` on its own thread (required by `arena::run`).
        let spec = spec.to_string();
        let cfg_text = cfg_text.to_string();
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(move || {
                crate::arena::run(|| {
                    crate::intern::set_workers(workers);
                    let host = make_host();
                    let cfg = crate::cfg::parse_config(&cfg_text).expect("parse cfg");
                    let spec_clone = spec.clone();
                    let resolve: crate::modules::SourceResolver =
                        Box::new(move |name: &str| (name == "Test").then(|| spec_clone.clone()));
                    let model = build_model("Test", resolve, &cfg, host).expect("build model");
                    let par = (workers > 1).then(|| ParConfig {
                        workers,
                        factory: factory.unwrap_or_else(|| {
                            model_factory("Test".into(), cfg_text.clone(), vec![("Test".into(), spec.clone())])
                        }),
                        min_frontier: 64,
                        eager: false,
                        chunk: 0,
                    });
                    let mut events = NoteEvents::default();
                    let (res, _ck) = crate::liveness::model_check(
                        &model,
                        CheckOptions {
                            check_deadlock: false,
                            record_graph: false,
                            lncheck: LnCheck::Final,
                            par,
                            store: None,
                            coverage: false,
                            continuation: false,
                            watch: None,
                        },
                        &mut events,
                    );
                    let trace = res
                        .trace
                        .as_ref()
                        .map(|steps| {
                            steps
                                .iter()
                                .map(|st| st.state.with(|vals| vals.iter().map(crate::pprint::pfmt).collect::<Vec<_>>()))
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default();
                    RunOut {
                        status: res.status,
                        distinct: res.distinct,
                        generated: res.generated,
                        depth: res.depth,
                        notes: events.notes,
                        trace,
                    }
                })
            })
            .expect("spawn test thread")
            .join()
            .expect("join test thread")
    }

    const SMALL_SPEC: &str = "\
---- MODULE Test ----
EXTENDS Naturals
VARIABLE x
Init == x = 0
Next == x < 30 /\\ x' = x + 1
Inv == x <= 30
====
";
    const SMALL_CFG: &str = "INIT Init\nNEXT Next\nINVARIANT Inv\n";

    // Level 1: 1 state (x=0,y=0,z=0)
    // Level 2: 32 states (x=1, y \\in 0..31, z=0) — stays below BIG_LEVEL (512)
    // Level 3: 1024 states (x=2, y \\in 0..31, z \\in 0..31) — crosses BIG_LEVEL mid-search
    // Level 4: 1024 states (x=3, y \\in 0..31, z \\in 0..31) — expanded by workers
    const CROSSING_SPEC: &str = "\
---- MODULE Test ----
EXTENDS Naturals
VARIABLES x, y, z
Init == x = 0 /\\ y = 0 /\\ z = 0
Next ==
    \\/ (x = 0 /\\ x' = 1 /\\ y' \\in 0..31 /\\ z' = 0)
    \\/ (x = 1 /\\ x' = 2 /\\ y' = y /\\ z' \\in 0..31)
    \\/ (x = 2 /\\ x' = 3 /\\ y' = y /\\ z' = z)
Ok == x <= 3
Bad == ~(x = 3 /\\ y = 17 /\\ z = 23)
====
";

    fn null_host() -> HostRef {
        Rc::new(crate::host::NullHost)
    }

    #[test]
    fn lazy_workers_skip_spawn_on_small_search() {
        let calls = Arc::new(AtomicUsize::new(0));
        let base = model_factory("Test".into(), SMALL_CFG.into(), vec![("Test".into(), SMALL_SPEC.into())]);
        let calls_f = calls.clone();
        let counted: Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync> = Arc::new(move |stop| {
            calls_f.fetch_add(1, Ordering::SeqCst);
            base(stop)
        });

        let r1 = run_spec(SMALL_SPEC, SMALL_CFG, 1, null_host, None);
        let r4 = run_spec(SMALL_SPEC, SMALL_CFG, 4, null_host, Some(counted));

        assert_eq!(r1.status, "ok");
        assert_eq!(r4.status, r1.status);
        assert_eq!(r4.distinct, r1.distinct);
        assert_eq!(r4.generated, r1.generated);
        assert_eq!(r4.depth, r1.depth);
        assert!(r4.notes.is_empty(), "unexpected fallback notes: {:?}", r4.notes);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "small search below BIG_LEVEL must not spawn worker threads"
        );
    }

    #[test]
    fn lazy_workers_spawn_mid_search_and_match_single_worker() {
        let ok_cfg = "INIT Init\nNEXT Next\nINVARIANT Ok\n";
        let ok1 = run_spec(CROSSING_SPEC, ok_cfg, 1, null_host, None);
        assert_eq!(ok1.status, "ok");
        assert_eq!(ok1.distinct, 1 + 32 + 1024 + 1024);

        for workers in [2, 4, 8] {
            let calls = Arc::new(AtomicUsize::new(0));
            let base = model_factory("Test".into(), ok_cfg.into(), vec![("Test".into(), CROSSING_SPEC.into())]);
            let calls_f = calls.clone();
            let counted: Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync> = Arc::new(move |stop| {
                calls_f.fetch_add(1, Ordering::SeqCst);
                base(stop)
            });
            let rw = run_spec(CROSSING_SPEC, ok_cfg, workers, null_host, Some(counted));
            assert_eq!(rw.status, ok1.status);
            assert_eq!(rw.distinct, ok1.distinct);
            assert_eq!(rw.generated, ok1.generated);
            assert_eq!(rw.depth, ok1.depth);
            assert!(rw.notes.is_empty(), "unexpected notes for {}w: {:?}", workers, rw.notes);
            assert_eq!(
                calls.load(Ordering::SeqCst),
                workers,
                "workers must spawn once a level crosses BIG_LEVEL"
            );
        }

        // Also check invariant violation after crossing BIG_LEVEL: status, counts, depth and trace must match.
        let bad_cfg = "INIT Init\nNEXT Next\nINVARIANT Bad\n";
        let bad1 = run_spec(CROSSING_SPEC, bad_cfg, 1, null_host, None);
        assert_eq!(bad1.status, "invariant");
        assert_eq!(bad1.trace.len(), 4);
        for workers in [2, 4, 8] {
            let badw = run_spec(CROSSING_SPEC, bad_cfg, workers, null_host, None);
            assert_eq!(badw.status, bad1.status);
            assert_eq!(badw.distinct, bad1.distinct);
            assert_eq!(badw.generated, bad1.generated);
            assert_eq!(badw.depth, bad1.depth);
            assert_eq!(badw.trace, bad1.trace, "counterexample trace mismatch for {} workers", workers);
            assert!(badw.notes.is_empty(), "unexpected notes for {}w violation: {:?}", workers, badw.notes);
        }
    }

    #[test]
    fn lazy_workers_cancel_during_startup_returns_cancelled_without_note() {
        let ok_cfg = "INIT Init\nNEXT Next\nINVARIANT Ok\n";
        let cancelled = Arc::new(AtomicBool::new(false));
        let saw_stop = Arc::new(AtomicBool::new(false));
        let entered = Arc::new(AtomicUsize::new(0));

        let cancelled_f = cancelled.clone();
        let saw_stop_f = saw_stop.clone();
        let entered_f = entered.clone();
        let stalling_factory: Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync> = Arc::new(move |stop| {
            entered_f.fetch_add(1, Ordering::SeqCst);
            // Trip the host's cancellation flag while workers are starting up.
            cancelled_f.store(true, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(2);
            while !stop.load(Ordering::Relaxed) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if stop.load(Ordering::Relaxed) {
                saw_stop_f.store(true, Ordering::SeqCst);
            }
            err("cancelled", crate::host::CANCELLED.into())
        });

        let cancelled_h = cancelled.clone();
        let res = run_spec(
            CROSSING_SPEC,
            ok_cfg,
            4,
            move || Rc::new(CancelHost { cancelled: cancelled_h, t0: Instant::now() }),
            Some(stalling_factory),
        );

        assert_eq!(res.status, "cancelled", "cancel during worker startup must end cancelled");
        assert!(entered.load(Ordering::SeqCst) >= 1, "at least one worker must have entered startup");
        assert!(saw_stop.load(Ordering::SeqCst), "Engine::recv must propagate cancellation to worker stop flag");
        assert!(
            res.notes.is_empty(),
            "cancel during worker startup must not emit a 1-worker fallback note: {:?}",
            res.notes
        );

        // Also when cancellation flips right as a worker finishes `factory` (returning `Ok(model)`).
        let cancelled2 = Arc::new(AtomicBool::new(false));
        let cancelled2_f = cancelled2.clone();
        let base = model_factory("Test".into(), ok_cfg.into(), vec![("Test".into(), CROSSING_SPEC.into())]);
        let ok_then_cancel: Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync> = Arc::new(move |stop| {
            let m = base(stop)?;
            cancelled2_f.store(true, Ordering::SeqCst);
            Ok(m)
        });
        let cancelled2_h = cancelled2.clone();
        let res2 = run_spec(
            CROSSING_SPEC,
            ok_cfg,
            4,
            move || Rc::new(CancelHost { cancelled: cancelled2_h, t0: Instant::now() }),
            Some(ok_then_cancel),
        );
        assert_eq!(res2.status, "cancelled", "cancel right as workers finish startup must end cancelled");
        assert!(res2.notes.is_empty(), "unexpected fallback notes on late startup cancel: {:?}", res2.notes);
    }

    #[test]
    fn lazy_workers_factory_error_mid_search_falls_back_cleanly() {
        let ok_cfg = "INIT Init\nNEXT Next\nINVARIANT Ok\n";
        let ok1 = run_spec(CROSSING_SPEC, ok_cfg, 1, null_host, None);

        let failing_factory: Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync> =
            Arc::new(|_stop| err("error", "simulated worker load error".into()));
        let res = run_spec(CROSSING_SPEC, ok_cfg, 4, null_host, Some(failing_factory));

        assert_eq!(res.status, ok1.status);
        assert_eq!(res.distinct, ok1.distinct);
        assert_eq!(res.generated, ok1.generated);
        assert_eq!(res.depth, ok1.depth);
        assert!(
            res.notes.iter().any(|n| n.contains("The search continues with 1 worker instead of 4: a worker could not load the specification.")),
            "expected 1-worker fallback note with original load error, got: {:?}",
            res.notes
        );
    }

    #[test]
    fn lazy_workers_liveness_crossing_big_level_matches_single_worker() {
        const LIVE_SPEC: &str = "\
---- MODULE Test ----
EXTENDS Naturals
VARIABLES x, y, z
Init == x = 0 /\\ y = 0 /\\ z = 0
Next ==
    \\/ (x = 0 /\\ x' = 1 /\\ y' \\in 0..31 /\\ z' = 0)
    \\/ (x = 1 /\\ x' = 2 /\\ y' = y /\\ z' \\in 0..31)
    \\/ (x = 2 /\\ x' = 3 /\\ y' = y /\\ z' = z)
    \\/ (x = 3 /\\ x' = 3 /\\ y' = y /\\ z' = z)
Spec == Init /\\ [][Next]_<<x, y, z>> /\\ WF_<<x, y, z>>(Next)
ReachesThree == <>(x = 3)
ReachesFour == <>(x = 4)
====
";
        let ok_cfg = "SPECIFICATION Spec\nPROPERTY ReachesThree\n";
        let ok1 = run_spec(LIVE_SPEC, ok_cfg, 1, null_host, None);
        assert_eq!(ok1.status, "ok");
        assert_eq!(ok1.distinct, 1 + 32 + 1024 + 1024);

        for workers in [2, 4] {
            let calls = Arc::new(AtomicUsize::new(0));
            let base = model_factory("Test".into(), ok_cfg.into(), vec![("Test".into(), LIVE_SPEC.into())]);
            let calls_f = calls.clone();
            let counted: Arc<dyn Fn(Arc<AtomicBool>) -> R<Model> + Send + Sync> = Arc::new(move |stop| {
                calls_f.fetch_add(1, Ordering::SeqCst);
                base(stop)
            });
            let rw = run_spec(LIVE_SPEC, ok_cfg, workers, null_host, Some(counted));
            assert_eq!(rw.status, ok1.status);
            assert_eq!(rw.distinct, ok1.distinct);
            assert_eq!(rw.generated, ok1.generated);
            assert_eq!(rw.depth, ok1.depth);
            assert!(rw.notes.is_empty(), "unexpected notes for {}w liveness ok: {:?}", workers, rw.notes);
            assert_eq!(calls.load(Ordering::SeqCst), workers, "liveness crossing BIG_LEVEL must spawn workers");
        }

        let bad_cfg = "SPECIFICATION Spec\nPROPERTY ReachesFour\n";
        let bad1 = run_spec(LIVE_SPEC, bad_cfg, 1, null_host, None);
        assert_eq!(bad1.status, "liveness");
        assert!(!bad1.trace.is_empty());
        for workers in [2, 4] {
            let badw = run_spec(LIVE_SPEC, bad_cfg, workers, null_host, None);
            assert_eq!(badw.status, bad1.status);
            assert_eq!(badw.distinct, bad1.distinct);
            assert_eq!(badw.generated, bad1.generated);
            assert_eq!(badw.depth, bad1.depth);
            assert_eq!(badw.trace, bad1.trace, "liveness counterexample trace mismatch for {} workers", workers);
            assert!(badw.notes.is_empty(), "unexpected notes for {}w liveness bad: {:?}", workers, badw.notes);
        }
    }
}
