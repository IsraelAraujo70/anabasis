//! Hash-consing of values: every distinct value the search keeps is stored once, in a per-thread table,
//! and all its occurrences share that one allocation.
//!
//! A value is *canonical* when it is a scalar, or a tuple, record, function or explicit set whose node
//! is in the table and whose children are all canonical. The table owns a reference to each canonical
//! node and marks it with a tag (`canon` in the node: this table's epoch in the high 32 bits, the node's
//! id in the low 32), so asking whether a node is canonical is one load.
//!
//! What it buys:
//! - Two canonical values of the same epoch are equal exactly when they are the same scalar or the same
//!   node (`ident`), because every value has one canonical form (functions are kept as tuple, record or
//!   function by their domain, sets are sorted and duplicate-free) and the table holds one node per
//!   form. Comparing them costs a pointer comparison instead of a walk of two trees.
//! - The id is a small dense number for a value, usable as a key (`id`).
//! - Interning a value whose children are canonical costs one hash of the children's words (the same
//!   word the fingerprint uses, so it is computed once and cached in the node) and one probe.
//!
//! What is not interned (`canon` returns None): operators, lazy functions and every set that is not an
//! explicit sorted vector (intervals, symbolic and lazy sets), and any value containing one. Those keep
//! today's path: a full comparison where an identity check would do. An interval is not interned even
//! though it is a plain value: `1..3` and `{1, 2, 3}` are equal but print differently, so sharing one
//! node between them would change what a trace shows, and keeping both would break `ident`.
//!
//! Lifetime: the table belongs to the thread and is emptied by `reset` (at the start of each check),
//! which also moves to a new epoch, so a node interned by an earlier check is not taken as canonical.
//!
//! A worker of the parallel search lets go of the nodes it has not met for a while (`release`): the
//! id, its word and its shape stay, and the node is built again from the value the worker can get
//! elsewhere (`set_source`) when someone asks for the value or interns an equal one.
use crate::codec::FxBuild;
use crate::intern::{model_type, StrId};
use crate::value::*;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};

static NEXT_EPOCH: AtomicU32 = AtomicU32::new(1);

/// The number of a canonical value in this thread's table (scalars have one too). Ids are dense, start at
/// 1, and stay below `NOT_INTERNED`.
pub type Id = u32;
/// Ids from here on are not ids of the table: users mark values that cannot be interned with them.
pub const NOT_INTERNED: Id = 1 << 31;
/// Ids from here to `NOT_INTERNED` are *immediate*: the value is in the id (a Boolean, or an integer
/// within `IMM_INT`), with no entry in the table. Integers are most of the scalars a search meets, and a
/// counter can take millions of values; this way they cost neither a probe nor memory.
pub const IMMEDIATE: Id = 1 << 30;
/// integers `-IMM_INT ..= IMM_INT - 1` are immediate
const IMM_INT: i64 = 1 << 28;

/// The immediate id of `v`, if it has one.
#[inline]
fn immediate(v: &Value) -> Option<Id> {
    match v {
        Value::Bool(b) => Some(IMMEDIATE + *b as Id),
        Value::Int(i) if (-IMM_INT..IMM_INT).contains(i) => Some(IMMEDIATE + 2 + (*i + IMM_INT) as Id),
        _ => None,
    }
}
/// The value of an immediate id.
#[inline]
fn immediate_value(x: Id) -> Value {
    debug_assert!((IMMEDIATE..NOT_INTERNED).contains(&x));
    match x - IMMEDIATE {
        0 => Value::Bool(false),
        1 => Value::Bool(true),
        k => Value::Int((k - 2) as i64 - IMM_INT),
    }
}

struct Table {
    /// tag bits of this table's nodes: the epoch, shifted into the high half
    epoch: u64,
    /// id -> node (id 0 is unused, so a zero `canon` means "not interned")
    vals: Vec<Value>,
    /// id -> the node's word (`value_word`)
    words: Vec<u64>,
    /// id -> what kind of value the node is (`Shape`, packed)
    shapes: Vec<u32>,
    /// open addressing over ids, 0 = empty
    slots: Vec<u32>,
    mask: usize,
    /// bytes of the composite nodes interned so far, about (`kept`)
    kept: usize,
    /// the ids whose node was let go (`release`: `vals` has `Undef` for them), with the name each
    /// has for `source`
    gone: HashMap<Id, u32, FxBuild>,
    /// the value by that name (`set_source`)
    source: Option<Box<dyn FnMut(u32) -> Value>>,
    /// how many nodes were built again (`revive`)
    revived: u64,
    /// the kinds of the values of the first record of scalars interned with given field names, two
    /// bits a field (`regular`)
    kinds: HashMap<Box<[StrId]>, u64, FxBuild>,
    /// id -> where the ids of its node's parts are in `packed` (0: nowhere). A node that only the table
    /// holds is let go at a level's start (`sweep`), and built again from its parts when it is asked
    /// for (`unpack`); the run stays, so that it can be let go again without packing it again.
    at: Vec<u32>,
    /// runs of `at`: a head (`kind | parts << 2`, `PACK_*`), for a record or a function the index of
    /// its names or domain in `heads`, then the ids of the parts
    packed: Vec<u32>,
    /// the field names and the domains of the runs, and the index of each by its parts (`pack`)
    heads: Vec<Head>,
    head_of: HashMap<Box<[u32]>, u32, FxBuild>,
    /// `sweep` has looked at the ids below this one, and kept the nodes of those in `live` (the nodes
    /// built again since are there too)
    swept: usize,
    live: Vec<Id>,
    /// whether `sweep` ran on this table (`unpack` then notes what it builds in `live`)
    sweeps: bool,
    /// the values of the states to expand, a bit an id (`sweep`)
    needed: Vec<u64>,
}
/// The names of a record or the domain of a function let go (`Table::packed`).
enum Head {
    Names(Rc<Vec<StrId>>),
    Dom(Rc<Vec<Value>>),
}
/// The kinds of node a run of `Table::packed` is.
const PACK_TUPLE: u32 = 0;
const PACK_RECORD: u32 = 1;
const PACK_FCN: u32 = 2;
const PACK_SET: u32 = 3;
/// The bit of a packed `Shape` that marks a regular node (`Table::regular`).
const REGULAR: u32 = 8;
/// The most elements a regular set has: scanning 128 costs less than a binary search comparing
/// records, scanning 400 about as much.
const REGULAR_SET: usize = 128;

impl Table {
    fn new() -> Table {
        let epoch = (NEXT_EPOCH.fetch_add(1, Ordering::Relaxed) as u64) << 32;
        EPOCH.with(|e| e.set(epoch));
        Table { epoch, vals: vec![Value::Undef], words: vec![0], shapes: vec![0], slots: vec![0; 1 << 12], mask: (1 << 12) - 1, kept: 0, gone: Default::default(), source: None, revived: 0, kinds: Default::default(), at: vec![], packed: vec![0], heads: vec![], head_of: Default::default(), swept: 1, live: vec![], sweeps: false, needed: vec![] }
    }

    #[inline]
    fn is_mine(&self, tag: u64) -> bool {
        tag & !0xFFFF_FFFF == self.epoch
    }

    /// Whether `v` is canonical as it is: `canon` would return a copy of it.
    #[inline]
    fn is_canon(&self, v: &Value) -> bool {
        match v {
            Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) => true,
            _ => v.meta().is_some_and(|m| self.is_mine(m.canon.get())),
        }
    }

    /// The canonical value equal to `v`, interning it (and its children) if needed.
    fn canon(&mut self, v: &Value) -> Option<Value> {
        match v {
            Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) => Some(v.clone()),
            _ => match v.meta() {
                Some(m) if self.is_mine(m.canon.get()) => Some(v.clone()),
                Some(_) => self.intern(v),
                None => None,
            },
        }
    }

    /// `vs` with every element canonical: None when one cannot be; `Ok(None)`-like `Some(None)` when
    /// every element already is (nothing to rebuild).
    fn canon_all(&mut self, vs: &[Value]) -> Option<Option<Vec<Value>>> {
        let mut out: Option<Vec<Value>> = None;
        for (i, x) in vs.iter().enumerate() {
            // most elements are canonical already (numbers, the parts a state shares with its parent):
            // those are looked at, not copied
            if out.is_none() && self.is_canon(x) {
                continue;
            }
            let c = self.canon(x)?;
            if out.is_none() && !ident_child(&c, x) {
                // (the node is kept for the rest of the check: no room beyond its elements)
                let mut o = Vec::with_capacity(vs.len());
                o.extend_from_slice(&vs[..i]);
                out = Some(o);
            }
            if let Some(o) = &mut out {
                o.push(c);
            }
        }
        Some(out)
    }

    /// The id of the canonical value equal to `v` (interning it, scalars included).
    fn id(&mut self, v: &Value) -> Option<Id> {
        if let Some(x) = immediate(v) {
            return Some(x);
        }
        let c = match v {
            Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) => return Some(self.scalar_id(v)),
            _ => self.canon(v)?,
        };
        Some(tag(&c) as Id)
    }

    // (inlined in `id`, where it is hot; `part_id` calls it too, and that alone stopped the inlining)
    #[inline(always)]
    fn scalar_id(&mut self, v: &Value) -> Id {
        let w = value_word(v).expect("a scalar has a word");
        let mut i = (spread(w) as usize) & self.mask;
        loop {
            let id = self.slots[i] as usize;
            if id == 0 {
                break;
            }
            if self.words[id] == w && ident_child(&self.vals[id], v) {
                return id as Id;
            }
            i = (i + 1) & self.mask;
        }
        self.insert_at(i, v.clone(), w) as Id
    }

    fn insert_at(&mut self, slot: usize, node: Value, w: u64) -> usize {
        let id = self.vals.len();
        assert!(id < IMMEDIATE as usize, "more than 2^30 distinct values");
        self.slots[slot] = id as u32;
        let regular = self.regular(&node);
        self.shapes.push(Shape::of(&node).pack() | if regular { REGULAR } else { 0 });
        self.vals.push(node);
        self.words.push(w);
        if self.vals.len() * 2 > self.slots.len() {
            self.grow();
        }
        id
    }

    /// Whether a new node is *regular*: a record whose values are numbers, strings, Booleans or untyped
    /// model values, of the kinds the first such record with its field names had, or an explicit set
    /// of at most `REGULAR_SET` regular records. Two regular records are compared without an error
    /// (`record_cmp`: by their names, and under the same names value by value, each pair of one kind),
    /// so the search of a regular set for a regular record (`bsearch`) answers, and finds it exactly
    /// when the set has its node (`in_regular`).
    fn regular(&mut self, node: &Value) -> bool {
        match node {
            Value::Record(r) if r.vals.len() <= 32 => {
                let mut kinds = 0u64;
                for x in &r.vals {
                    kinds = kinds << 2
                        | match x {
                            Value::Int(_) => 0,
                            Value::Str(_) => 1,
                            Value::Bool(_) => 2,
                            Value::Model(m) if model_type(*m).is_none() => 3,
                            _ => return false,
                        };
                }
                match self.kinds.get(&r.names[..]) {
                    Some(k) => *k == kinds,
                    None => {
                        self.kinds.insert(r.names[..].into(), kinds);
                        true
                    }
                }
            }
            Value::Set(s) => match &s.k {
                // (a longer one is not: `in_regular` scans every element, where the binary search
                // compares a few, and this pass over them would cost every set that is built)
                SetK::Enum(es) if es.len() <= REGULAR_SET => es.iter().all(|x| matches!(x, Value::Record(r) if self.shapes[r.m.canon.get() as u32 as usize] & REGULAR != 0)),
                _ => false,
            },
            _ => false,
        }
    }

    /// A node equal to `v` whose children are canonical (`v` itself when they already are).
    #[inline(always)]
    fn node(&mut self, v: &Value) -> Option<Value> {
        Some(match v {
            Value::Tuple(t) => match self.canon_all(&t.e)? {
                None => v.clone(),
                Some(e) => Value::Tuple(TupleV::rc(e)),
            },
            Value::Record(r) => match self.canon_all(&r.vals)? {
                None => v.clone(),
                Some(vals) => Value::Record(Rc::new(RecordV::new(r.names.clone(), vals))),
            },
            Value::Fcn(f) => {
                let dom = self.canon_all(&f.dom)?;
                let vals = self.canon_all(&f.vals)?;
                match (dom, vals) {
                    (None, None) => v.clone(),
                    (dom, vals) => {
                        let dom = match dom {
                            None => f.dom.clone(),
                            Some(d) => Rc::new(d),
                        };
                        Value::Fcn(Rc::new(FcnV::new(dom, vals.unwrap_or_else(|| f.vals.clone()))))
                    }
                }
            }
            Value::Set(s) => match &s.k {
                SetK::Enum(e) => match self.canon_all(e)? {
                    None => v.clone(),
                    Some(e) => SetV::of(e),
                },
                // (an enumeration that was not sorted when it was made: its node is that of the sorted
                // set; one that cannot be sorted has no node, and no fingerprint)
                SetK::Raw(_) => {
                    let e = s.elems().ok()?;
                    SetV::of(self.canon_all(e)?.unwrap_or_else(|| e.to_vec()))
                }
                _ => return None,
            },
            _ => return None,
        })
    }

    #[cold]
    fn intern(&mut self, v: &Value) -> Option<Value> {
        // 1. its node
        let node = self.node(v)?;
        // 2. the node already in the table, or this one
        let w = value_word(&node).ok()?;
        let mut i = (spread(w) as usize) & self.mask;
        loop {
            let id = self.slots[i] as usize;
            if id == 0 {
                break;
            }
            if self.words[id] == w {
                if same_node(&self.vals[id], &node) {
                    return Some(self.vals[id].clone());
                }
                if matches!(self.vals[id], Value::Undef) {
                    if let Some(&at) = self.at.get(id).filter(|&&at| at != 0) {
                        // (packed: its parts tell, and this node becomes its node)
                        if self.same_parts(at as usize, &node) {
                            mark(&node, self.epoch | id as u64);
                            self.vals[id] = node.clone();
                            if self.sweeps {
                                self.live.push(id as Id);
                            }
                            return Some(node);
                        }
                        i = (i + 1) & self.mask;
                        continue;
                    }
                    // (let go: only its node can tell whether it is this value; building it may move
                    // the slots, so look again)
                    self.revive(id as Id);
                    i = (spread(w) as usize) & self.mask;
                    continue;
                }
            }
            i = (i + 1) & self.mask;
        }
        let len = mark(&node, self.epoch | self.vals.len() as u64);
        self.kept += NODE_BYTES + len * std::mem::size_of::<Value>();
        self.insert_at(i, node.clone(), w);
        Some(node)
    }

    /// Lets go of the node of `id` when the table is the only one to hold it; `name` is what `source`
    /// knows the value by. Whoever has the id still gets the value (`revive`).
    #[cfg(not(target_arch = "wasm32"))]
    fn release(&mut self, id: Id, name: u32) -> bool {
        let alone = self.source.is_some() && self.alone(id);
        if alone {
            self.gone.insert(id, name);
            self.vals[id as usize] = Value::Undef;
        }
        alone
    }

    /// Whether `id` has a composite node that only the table holds.
    fn alone(&self, id: Id) -> bool {
        match self.vals.get(id as usize) {
            Some(Value::Tuple(t)) => Rc::strong_count(t) == 1,
            Some(Value::Record(r)) => Rc::strong_count(r) == 1,
            Some(Value::Fcn(f)) => Rc::strong_count(f) == 1,
            Some(Value::Set(s)) => Rc::strong_count(s) == 1,
            _ => false,
        }
    }

    /// The node of an id that was let go, built again from the value `source` gives: the same value
    /// under the same id, so what was computed from the id still holds.
    #[cold]
    fn revive(&mut self, id: Id) -> Value {
        if let Some(&at) = self.at.get(id as usize).filter(|&&at| at != 0) {
            return self.unpack(id, at as usize);
        }
        let name = self.gone.remove(&id).expect("a value without a node has a name");
        self.revived += 1;
        let raw = (self.source.as_mut().expect("a value without a node has a source"))(name);
        let node = self.node(&raw).expect("an interned value can be interned again");
        debug_assert_eq!(value_word(&node).ok(), Some(self.words[id as usize]));
        mark(&node, self.epoch | id as u64);
        self.vals[id as usize] = node.clone();
        node
    }

    /// The value with id `id` (not an immediate one).
    #[inline]
    fn value(&mut self, id: Id) -> Value {
        if let Value::Undef = self.vals[id as usize] {
            return self.revive(id);
        }
        self.vals[id as usize].clone()
    }

    /// Lets go of the nodes that only the table holds, but for the values of the states about to be
    /// expanded (the ids in `rows`), keeping each as the ids of its parts (`packed`). It looks at the
    /// nodes interned since it last ran, then at those it kept then and those built again since
    /// (`live`), where every other node with a smaller id is.
    fn sweep(&mut self, rows: &[Id]) {
        self.sweeps = true;
        let end = self.vals.len();
        self.at.resize(end, 0);
        self.needed.clear();
        self.needed.resize(end.div_ceil(64), 0);
        // (an immediate id is past the end of `needed`; this pass goes over every row of the level)
        let needed = &mut self.needed[..];
        for &x in rows {
            if let Some(w) = needed.get_mut(x as usize / 64) {
                *w |= 1 << (x % 64);
            }
        }
        // (from the last: a node is interned after its parts, which it holds until it is let go)
        let look: Vec<Id> = (self.swept as Id..end as Id).rev().chain(std::mem::take(&mut self.live)).collect();
        self.swept = end;
        for id in look {
            if self.needed[id as usize / 64] & 1 << (id % 64) != 0 || !self.alone(id) {
                if self.vals[id as usize].meta().is_some() {
                    self.live.push(id);
                }
                continue;
            }
            let node = std::mem::replace(&mut self.vals[id as usize], Value::Undef);
            if self.at[id as usize] == 0 && !self.pack(id, &node) {
                self.vals[id as usize] = node;
            }
        }
    }

    /// Writes the ids of the parts of `node`, the node of `id`, as a run of `packed`; false when one
    /// has none.
    fn pack(&mut self, id: Id, node: &Value) -> bool {
        let (kind, head, parts): (u32, Option<Head>, &[Value]) = match node {
            Value::Tuple(t) => (PACK_TUPLE, None, &t.e),
            Value::Record(r) => (PACK_RECORD, Some(Head::Names(r.names.clone())), &r.vals),
            Value::Fcn(f) => (PACK_FCN, Some(Head::Dom(f.dom.clone())), &f.vals),
            Value::Set(s) => match &s.k {
                SetK::Enum(e) => (PACK_SET, None, e),
                _ => return false,
            },
            _ => return false,
        };
        let start = self.packed.len();
        if parts.len() >= 1 << 30 || start + parts.len() + 2 > u32::MAX as usize {
            return false;
        }
        self.packed.push(kind | (parts.len() as u32) << 2);
        if let Some(h) = head {
            // (one entry for equal names or domains: a domain is the ids of its elements; the kind
            // first, so that names and a domain with the same numbers do not share one)
            let key: Option<Vec<u32>> = match &h {
                Head::Names(n) => Some(std::iter::once(kind).chain(n.iter().map(|x| x.0)).collect()),
                Head::Dom(d) => std::iter::once(Some(kind)).chain(d.iter().map(|x| self.part_id(x))).collect(),
            };
            let Some(key) = key else {
                self.packed.truncate(start);
                return false;
            };
            let i = match self.head_of.get(&key[..]) {
                Some(&i) => i,
                None => {
                    self.heads.push(h);
                    self.head_of.insert(key.into(), self.heads.len() as u32 - 1);
                    self.heads.len() as u32 - 1
                }
            };
            self.packed.push(i);
        }
        for x in parts {
            match self.part_id(x) {
                Some(x) => self.packed.push(x),
                None => {
                    self.packed.truncate(start);
                    return false;
                }
            }
        }
        self.at[id as usize] = start as u32;
        true
    }

    /// The id of a part of a node: the parts are canonical, so a scalar has an id (made if it has none
    /// yet) and a composite its tag.
    fn part_id(&mut self, x: &Value) -> Option<Id> {
        match x {
            _ if immediate(x).is_some() => immediate(x),
            Value::Int(_) | Value::Str(_) | Value::Model(_) => Some(self.scalar_id(x)),
            _ if self.is_mine(tag(x)) => Some(tag(x) as Id),
            _ => None,
        }
    }

    /// Whether a node with canonical children is the one packed at `at` of `packed`.
    fn same_parts(&self, at: usize, node: &Value) -> bool {
        let (kind, n) = (self.packed[at] & 3, (self.packed[at] >> 2) as usize);
        let head = || &self.heads[self.packed[at + 1] as usize];
        let (from, parts): (usize, &[Value]) = match (kind, node) {
            (PACK_TUPLE, Value::Tuple(t)) => (at + 1, &t.e),
            (PACK_SET, Value::Set(s)) => match &s.k {
                SetK::Enum(e) => (at + 1, e),
                _ => return false,
            },
            (PACK_RECORD, Value::Record(r)) => match head() {
                Head::Names(names) if Rc::ptr_eq(names, &r.names) || names[..] == r.names[..] => (at + 2, &r.vals),
                _ => return false,
            },
            (PACK_FCN, Value::Fcn(f)) => match head() {
                Head::Dom(dom) if Rc::ptr_eq(dom, &f.dom) || all_ident(dom, &f.dom) => (at + 2, &f.vals),
                _ => return false,
            },
            _ => return false,
        };
        n == parts.len()
            && parts.iter().zip(&self.packed[from..from + n]).all(|(x, &y)| match x {
                _ if y >= IMMEDIATE => immediate(x) == Some(y),
                Value::Int(_) | Value::Str(_) | Value::Model(_) => ident_child(x, &self.vals[y as usize]),
                _ => tag(x) == self.epoch | y as u64,
            })
    }

    /// The node of `id` built again from its run at `at` of `packed`.
    #[cold]
    fn unpack(&mut self, id: Id, at: usize) -> Value {
        let (kind, n) = (self.packed[at] & 3, (self.packed[at] >> 2) as usize);
        let from = at + 1 + matches!(kind, PACK_RECORD | PACK_FCN) as usize;
        let mut parts = Vec::with_capacity(n);
        for i in from..from + n {
            let x = self.packed[i];
            parts.push(if x >= IMMEDIATE { immediate_value(x) } else { self.value(x) });
        }
        let node = match kind {
            PACK_TUPLE => Value::Tuple(TupleV::rc(parts)),
            PACK_SET => SetV::of(parts),
            _ => match &self.heads[self.packed[at + 1] as usize] {
                Head::Names(names) => Value::Record(Rc::new(RecordV::new(names.clone(), parts))),
                Head::Dom(dom) => Value::Fcn(Rc::new(FcnV::new(dom.clone(), parts))),
            },
        };
        debug_assert_eq!(value_word(&node).ok(), Some(self.words[id as usize]));
        let m = node.meta().expect("a composite node");
        m.h.set(self.words[id as usize]);
        m.canon.set(self.epoch | id as u64);
        self.revived += 1;
        if self.sweeps {
            self.live.push(id);
        }
        self.vals[id as usize] = node.clone();
        node
    }

    fn grow(&mut self) {
        let cap = self.slots.len() * 2;
        self.slots = vec![0; cap];
        self.mask = cap - 1;
        for id in 1..self.vals.len() {
            let mut i = (spread(self.words[id]) as usize) & self.mask;
            while self.slots[i] != 0 {
                i = (i + 1) & self.mask;
            }
            self.slots[i] = id as u32;
        }
    }
}

/// Marks a composite node as the table's (`tag`: epoch and id); its number of elements.
#[inline(always)]
fn mark(node: &Value, tag: u64) -> usize {
    node.meta().expect("a composite node").canon.set(tag);
    // (a function's domain is mostly shared with other functions: not counted)
    match node {
        Value::Tuple(t) => t.e.len(),
        Value::Record(r) => r.vals.len(),
        Value::Fcn(f) => f.vals.len(),
        Value::Set(s) => match &s.k {
            SetK::Enum(e) => e.len(),
            _ => 0,
        },
        _ => unreachable!(),
    }
}

/// What a node takes besides its elements, about: its header and the table's entry for it.
const NODE_BYTES: usize = 64;

/// Spreads a word over the table's index bits (words of small tuples differ mostly in their high bits).
#[inline]
fn spread(w: u64) -> u64 {
    (w ^ (w >> 29)).wrapping_mul(0xBF58_476D_1CE4_E5B9) >> 7
}

/// The same scalar or the same node. For canonical values of one epoch this is equality.
#[inline]
fn ident_child(a: &Value, b: &Value) -> bool {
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
fn all_ident(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| ident_child(x, y))
}

/// Whether two nodes with canonical children are equal: the same kind and identical children.
fn same_node(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Tuple(x), Value::Tuple(y)) => all_ident(&x.e, &y.e),
        (Value::Record(x), Value::Record(y)) => (Rc::ptr_eq(&x.names, &y.names) || x.names[..] == y.names[..]) && all_ident(&x.vals, &y.vals),
        (Value::Fcn(x), Value::Fcn(y)) => (Rc::ptr_eq(&x.dom, &y.dom) || all_ident(&x.dom, &y.dom)) && all_ident(&x.vals, &y.vals),
        (Value::Set(x), Value::Set(y)) => match (&x.k, &y.k) {
            (SetK::Enum(p), SetK::Enum(q)) => all_ident(p, q),
            _ => false,
        },
        _ => false,
    }
}

thread_local! {
    static TABLE: RefCell<Table> = RefCell::new(Table::new());
    /// a copy of the table's epoch, readable without borrowing the table
    static EPOCH: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The canonical value equal to `v` (interning it), or None when `v` cannot be interned.
#[inline]
pub fn canon(v: &Value) -> Option<Value> {
    match v {
        Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) => Some(v.clone()),
        _ => TABLE.with(|t| t.borrow_mut().canon(v)),
    }
}

/// The id of the canonical value equal to `v` (interning it), or None when `v` cannot be interned.
#[inline]
pub fn id(v: &Value) -> Option<Id> {
    let t = tag(v);
    if is_current(t) {
        return Some(t as Id);
    }
    TABLE.with(|t| t.borrow_mut().id(v))
}

/// The id of `v` when it is a canonical composite of this thread's table (no interning, no borrow).
#[inline]
pub fn id_if_canonical(v: &Value) -> Option<Id> {
    if let Some(x) = immediate(v) {
        return Some(x);
    }
    let t = tag(v);
    if is_current(t) {
        Some(t as Id)
    } else {
        None
    }
}

/// The value with id `id` (a shared reference to the canonical node).
#[inline]
pub fn value(id: Id) -> Value {
    if id >= IMMEDIATE {
        return immediate_value(id);
    }
    TABLE.with(|t| t.borrow_mut().value(id))
}

/// Lets go of the node of the value with id `id` if nothing but the table holds it: the id stays, and
/// the node is built again from `source(name)` when it is asked for (`set_source`). For a thread
/// that may not meet the value again and can get it elsewhere (a worker of the parallel search).
#[cfg(not(target_arch = "wasm32"))]
pub fn release(id: Id, name: u32) -> bool {
    id < IMMEDIATE && TABLE.with(|t| t.borrow_mut().release(id, name))
}

/// How many nodes this thread's table has built again after it let them go (`release`).
#[cfg(not(target_arch = "wasm32"))]
pub fn revived() -> u64 {
    TABLE.with(|t| t.borrow().revived)
}

/// Whether the value with id `id` has a node that nothing but the table holds (see `release`).
#[cfg(not(target_arch = "wasm32"))]
pub fn alone(id: Id) -> bool {
    id < IMMEDIATE && TABLE.with(|t| t.borrow().alone(id))
}

/// Where this thread's table gets the values it let go of (`release`): `source(name)` is a value
/// equal to the one released under `name`, and must not use the table.
#[cfg(not(target_arch = "wasm32"))]
pub fn set_source(source: Box<dyn FnMut(u32) -> Value>) {
    TABLE.with(|t| t.borrow_mut().source = Some(source));
}

/// The fingerprint word (`value_word`) of the value with id `id`.
#[inline]
pub fn word(id: Id) -> u64 {
    if id >= IMMEDIATE {
        return value_word(&immediate_value(id)).expect("a scalar has a word");
    }
    TABLE.with(|t| t.borrow().words[id as usize])
}

/// Whether the record with id `e` is an element of the set with id `set`, where both are regular
/// (`Table::regular`): the answer of `SetV::contains`, which cannot fail there, by looking for the
/// record's node among the set's elements. None for any other pair, and for a set that was let go
/// (the step cache asks of the sets of the states being expanded, which are held).
pub fn in_regular(set: Id, e: Id) -> Option<bool> {
    if set >= IMMEDIATE || e >= IMMEDIATE {
        return None;
    }
    TABLE.with(|t| {
        let t = t.borrow();
        if t.shapes[set as usize] & t.shapes[e as usize] & REGULAR == 0 {
            return None;
        }
        match (&t.vals[set as usize], &t.vals[e as usize]) {
            (Value::Set(s), Value::Record(r)) => match &s.k {
                SetK::Enum(es) => {
                    let found = es.iter().any(|x| matches!(x, Value::Record(y) if Rc::ptr_eq(y, r)));
                    debug_assert_eq!(s.contains(&t.vals[e as usize]).ok(), Some(found));
                    Some(found)
                }
                _ => None,
            },
            // (a record let go is in no set that has its node: that set would have held it. A regular
            // set let go is left to the comparison, which refuses it, as it does the set held)
            (Value::Set(s), Value::Undef) if Shape::unpack(t.shapes[e as usize]).kind == ShapeKind::Fcn => match &s.k {
                SetK::Enum(es) => {
                    debug_assert!(!es.iter().any(|x| tag(x) as Id == e));
                    Some(false)
                }
                _ => None,
            },
            _ => None,
        }
    })
}

/// Lets go of the nodes that nothing but the table holds, but for the values in `rows` (`Table::sweep`).
/// For the thread that keeps the states as rows of ids, at the start of a level, with the rows of the
/// states of that level.
#[cold]
#[inline(never)]
pub fn sweep(rows: &[Id]) {
    TABLE.with(|t| t.borrow_mut().sweep(rows))
}

/// What kind of value a node is, as the word deltas of `stepcache::delta_word` need to know it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Shape {
    /// a function (a tuple, record or function), a set (explicit), or anything else
    pub kind: ShapeKind,
    /// the number of elements, or of pairs of a function (below 2^28; else the kind is `Other`)
    pub len: u32,
    /// a function whose values are all positive integers (a bag)
    pub bag: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ShapeKind {
    Other,
    Fcn,
    Set,
}
impl Shape {
    fn of(v: &Value) -> Shape {
        let other = Shape { kind: ShapeKind::Other, len: 0, bag: false };
        let (kind, len, vals): (ShapeKind, usize, &[Value]) = match v {
            Value::Tuple(t) => (ShapeKind::Fcn, t.len(), &t.e),
            Value::Record(r) => (ShapeKind::Fcn, r.vals.len(), &r.vals),
            Value::Fcn(f) => (ShapeKind::Fcn, f.vals.len(), &f.vals),
            Value::Set(s) => match &s.k {
                SetK::Enum(e) => (ShapeKind::Set, e.len(), &[]),
                _ => return other,
            },
            _ => return other,
        };
        if len >= 1 << 28 {
            return other;
        }
        let bag = kind == ShapeKind::Fcn && vals.iter().all(|x| matches!(x, Value::Int(n) if *n > 0));
        Shape { kind, len: len as u32, bag }
    }
    fn pack(self) -> u32 {
        (self.len << 4) | ((self.bag as u32) << 2) | self.kind as u32
    }
    fn unpack(x: u32) -> Shape {
        let kind = match x & 3 {
            1 => ShapeKind::Fcn,
            2 => ShapeKind::Set,
            _ => ShapeKind::Other,
        };
        Shape { kind, len: x >> 4, bag: x & 4 != 0 }
    }
}

/// This thread's table, reached without a thread-local lookup per access: for loops that ask for many
/// words and shapes (a thread-local access is a call on macOS). Valid on the thread that made it.
#[derive(Clone, Copy)]
pub struct Local(*const RefCell<Table>);
impl Local {
    #[inline]
    pub fn get() -> Local {
        TABLE.with(|t| Local(t as *const RefCell<Table>))
    }
    #[inline]
    fn t(&self) -> &RefCell<Table> {
        // SAFETY: the thread-local outlives every use of this pointer, which stays on its thread (`Local`
        // is neither Send nor Sync, holding a raw pointer)
        unsafe { &*self.0 }
    }
    #[inline]
    pub fn word(&self, id: Id) -> u64 {
        if id >= IMMEDIATE {
            return value_word(&immediate_value(id)).expect("a scalar has a word");
        }
        self.t().borrow().words[id as usize]
    }
    #[inline]
    pub fn shape(&self, id: Id) -> Shape {
        if id >= IMMEDIATE {
            return Shape { kind: ShapeKind::Other, len: 0, bag: false };
        }
        Shape::unpack(self.t().borrow().shapes[id as usize])
    }
}
/// The integer that the id stands for, when it is an immediate integer.
#[inline]
pub fn int_of(x: Id) -> Option<i64> {
    if (IMMEDIATE + 2..NOT_INTERNED).contains(&x) {
        Some((x - IMMEDIATE - 2) as i64 - IMM_INT)
    } else {
        None
    }
}
/// The immediate id of an integer, if it has one.
#[inline]
pub fn int_id(i: i64) -> Option<Id> {
    immediate(&Value::Int(i))
}

/// Whether `id` is immediate (its value is in it; see `IMMEDIATE`).
#[inline]
pub fn is_immediate(id: Id) -> bool {
    (IMMEDIATE..NOT_INTERNED).contains(&id)
}

/// Access to the values by id, for loops over many ids (`with_ids`).
pub struct Ids<'a> {
    t: &'a mut Table,
}
impl Ids<'_> {
    #[inline]
    pub fn value(&mut self, id: Id) -> Value {
        if id >= IMMEDIATE { immediate_value(id) } else { self.t.value(id) }
    }
}

/// Read access to the words by id, for loops over many ids (`with_words`).
pub struct Words<'a> {
    words: &'a [u64],
}
impl Words<'_> {
    #[inline]
    pub fn word(&self, id: Id) -> u64 {
        if id >= IMMEDIATE { value_word(&immediate_value(id)).expect("a scalar has a word") } else { self.words[id as usize] }
    }
}

/// Runs `f` with read access to the words by id. `f` must not intern anything.
#[inline]
pub fn with_words<T>(f: impl FnOnce(&Words) -> T) -> T {
    TABLE.with(|t| f(&Words { words: &t.borrow().words }))
}

/// Runs `f` with access to the values by id. `f` must not intern anything.
#[inline]
pub fn with_ids<T>(f: impl FnOnce(&mut Ids) -> T) -> T {
    TABLE.with(|t| f(&mut Ids { t: &mut t.borrow_mut() }))
}

/// Whether a tag marks a node of this thread's current table.
#[inline]
fn is_current(tag: u64) -> bool {
    tag != 0 && tag & !0xFFFF_FFFF == EPOCH.with(|e| e.get())
}

/// `canon(&v)`, or `v` itself when it cannot be interned.
#[inline]
pub fn canon_or_keep(v: Value) -> Value {
    match v {
        Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) => v,
        _ => canon(&v).unwrap_or(v),
    }
}

/// The tag of a composite node (0: not interned by any table). It names one canonical value of one
/// epoch, so it can key a memo of results computed from that value.
#[inline]
pub fn tag(v: &Value) -> u64 {
    v.meta().map_or(0, |m| m.canon.get())
}

/// Empties this thread's table and moves to a new epoch.
pub fn reset() {
    TABLE.with(|t| *t.borrow_mut() = Table::new());
}

/// Number of values interned on this thread since the last `reset` (scalars included).
#[cfg(not(target_arch = "wasm32"))]
pub fn len() -> usize {
    TABLE.with(|t| t.borrow().vals.len() - 1)
}

/// Bytes of the composite values interned on this thread since the last `reset`, about. The table
/// keeps them until the next one, whether or not anything else does (but for `release`, which this
/// does not count).
pub fn kept() -> usize {
    TABLE.with(|t| t.borrow().kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intern::str_id;

    /// Some(whether a and b are equal) when identity decides it: two equal scalars, one shared node, or two
    /// canonical values of the same table and epoch. None when only a full comparison can tell.
    fn ident(a: &Value, b: &Value) -> Option<bool> {
        if ident_child(a, b) {
            return Some(true);
        }
        let (ta, tb) = (tag(a), tag(b));
        if ta != 0 && tb != 0 && ta >> 32 == tb >> 32 {
            return Some(false);
        }
        match (a, b) {
            (Value::Int(_), Value::Int(_)) | (Value::Bool(_), Value::Bool(_)) | (Value::Str(_), Value::Str(_)) => Some(false),
            _ => None,
        }
    }

    fn tup(e: Vec<Value>) -> Value {
        Value::Tuple(TupleV::rc(e))
    }

    #[test]
    fn equal_values_share_one_node() {
        reset();
        let a = canon(&tup(vec![Value::Int(1), tup(vec![Value::Str(str_id("x"))])])).unwrap();
        let b = canon(&tup(vec![Value::Int(1), tup(vec![Value::Str(str_id("x"))])])).unwrap();
        assert_eq!(ident(&a, &b), Some(true));
        let c = canon(&tup(vec![Value::Int(2), tup(vec![Value::Str(str_id("x"))])])).unwrap();
        assert_eq!(ident(&a, &c), Some(false));
        // the shared child is the same node in both
        if let (Value::Tuple(x), Value::Tuple(y)) = (&a, &c) {
            assert_eq!(ident(&x.e[1], &y.e[1]), Some(true));
        }
    }

    #[test]
    fn interning_keeps_the_fingerprint_word() {
        reset();
        let raw = SetV::of(vec![Value::Int(1), Value::Int(3)]);
        let w = value_word(&SetV::of(vec![Value::Int(1), Value::Int(3)])).unwrap();
        let c = canon(&raw).unwrap();
        assert_eq!(value_word(&c).unwrap(), w);
    }

    #[test]
    fn intervals_and_lazy_values_are_not_interned() {
        reset();
        let iv = Value::Set(Rc::new(SetV::new(SetK::Interval(1, 3))));
        assert!(canon(&iv).is_none());
        assert!(canon(&tup(vec![iv.clone()])).is_none());
        let en = canon(&SetV::of(vec![Value::Int(1), Value::Int(2), Value::Int(3)])).unwrap();
        // equal, but identity cannot tell: the interval is not canonical
        assert_eq!(ident(&iv, &en), None);
    }

    #[test]
    fn a_reset_forgets_earlier_nodes() {
        reset();
        let a = canon(&tup(vec![Value::Int(7)])).unwrap();
        reset();
        let b = canon(&tup(vec![Value::Int(7)])).unwrap();
        // `a` is from the old epoch: not identical to `b`, and not known to differ either
        assert_eq!(ident(&a, &b), None);
        assert_eq!(len(), 1); // <<7>> (a scalar gets a slot only when its id is asked for)
    }

    #[test]
    fn kept_counts_new_nodes_only() {
        reset();
        assert_eq!(kept(), 0);
        let v = tup((0..100).map(Value::Int).collect());
        canon(&v).unwrap();
        let k = kept();
        assert!(k >= 100 * std::mem::size_of::<Value>());
        // the same value again, as another node and as the canonical one: nothing new is kept
        canon(&tup((0..100).map(Value::Int).collect())).unwrap();
        canon(&canon(&v).unwrap()).unwrap();
        assert_eq!(kept(), k);
        // a node around a canonical child is kept, the child is not kept twice
        canon(&tup(vec![canon(&v).unwrap()])).unwrap();
        assert!(kept() > k && kept() < k + 200);
    }

    #[test]
    fn a_rebuilt_node_has_no_spare_room() {
        reset();
        // (children equal to nodes already in the table, but other nodes: the parent is built anew
        // around the ones in the table, from the first such child on)
        for first in [0, 5, 19] {
            let child = |i| tup(vec![Value::Int(first), Value::Int(i)]);
            let elems = || (0..20).map(|i| if i < first { Value::Int(i) } else { child(i) }).collect::<Vec<Value>>();
            let known: Vec<Value> = (first..20).map(|i| canon(&child(i)).unwrap()).collect();
            let raw = tup(elems());
            let c = canon(&raw).unwrap();
            assert_eq!(ident_child(&c, &raw), false);
            match &c {
                Value::Tuple(t) => {
                    assert_eq!(ident(&t.e[19], &known[(19 - first) as usize]), Some(true));
                    assert_eq!((t.e.len(), t.e.capacity()), (20, 20));
                }
                _ => unreachable!(),
            }
            // a set is built the same way
            match canon(&SetV::of((first..20).map(child).collect())).unwrap() {
                Value::Set(s) => match &s.k {
                    SetK::Enum(e) => {
                        assert_eq!(ident(&e[0], &known[0]), Some(true));
                        assert_eq!(e.len(), e.capacity());
                    }
                    _ => unreachable!(),
                },
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn a_released_node_comes_back_under_its_id() {
        fn made(n: u32) -> Value {
            tup(vec![Value::Int(n as i64), tup(vec![Value::Int(n as i64 + 1)])])
        }
        reset();
        // (no source yet: nothing is let go)
        let a = id(&made(7)).unwrap();
        assert!(alone(a) && !release(a, 7));
        set_source(Box::new(made));
        let w = word(a);
        // held by someone else: it stays
        let held = value(a);
        assert!(!alone(a) && !release(a, 7));
        drop(held);
        assert!(release(a, 7) && !alone(a));
        // the id still has its word, and other values are interned without it
        assert_eq!(word(a), w);
        assert_ne!(id(&made(8)), Some(a));
        assert_eq!(revived(), 0);
        // an equal value is the same id, on the node built again
        assert_eq!(id(&made(7)), Some(a));
        assert_eq!(revived(), 1);
        assert!(release(a, 7));
        // so is the value by id, and the part it shares is the one in the table
        let v = value(a);
        assert_eq!((id_if_canonical(&v), revived()), (Some(a), 2));
        assert_eq!(ident(&v, &canon(&made(7)).unwrap()), Some(true));
        if let Value::Tuple(t) = &v {
            assert_eq!(ident(&t.e[1], &canon(&tup(vec![Value::Int(8)])).unwrap()), Some(true));
        }
        drop(v);
        // `with_ids` hands out nodes as they are: none is missing
        assert!(release(a, 7));
        with_ids(|ids| assert!(matches!(ids.value(a), Value::Tuple(_))));
        assert_eq!(revived(), 3);
        // a part that was let go too comes back with the whole, once
        set_source(Box::new(|n| if n < 100 { made(n) } else { tup(vec![Value::Int(n as i64 - 100)]) }));
        let part = id(&tup(vec![Value::Int(8)])).unwrap();
        assert!(!release(part, 108) && release(a, 7) && release(part, 108));
        with_ids(|ids| {
            let (whole, part) = (ids.value(a), ids.value(part));
            assert!(matches!(&whole, Value::Tuple(t) if ident(&t.e[1], &part) == Some(true)));
        });
        assert_eq!(revived(), 5);
        assert_eq!((id(&made(7)), id(&tup(vec![Value::Int(8)]))), (Some(a), Some(part)));
    }

    #[test]
    fn a_swept_node_comes_back_under_its_id() {
        reset();
        let rec = |n: i64| make_record(&[str_id("a"), str_id("b")], vec![Value::Int(n), Value::Str(str_id("x"))]);
        let set = |ns: &[i64]| SetV::of(ns.iter().map(|&n| rec(n)).collect());
        let fcn = |n: i64| make_fcn(&[Value::Int(2), Value::Int(5)], vec![set(&[n]), Value::Int(n)]);
        let (r1, r3, s) = (id(&rec(1)).unwrap(), id(&rec(3)).unwrap(), id(&set(&[1, 2])).unwrap());
        let t = id(&tup(vec![set(&[1, 2]), Value::Int(5), fcn(7)])).unwrap();
        let w = word(t);
        assert_eq!(in_regular(s, r1), Some(true));
        // (nothing holds them but the table: all go, but for what the rows to expand have)
        let kept = id(&tup(vec![rec(9)])).unwrap();
        sweep(&[kept]);
        let gone = |x: Id| TABLE.with(|tb| matches!(tb.borrow().vals[x as usize], Value::Undef));
        assert!(gone(r1) && gone(r3) && gone(s) && gone(t) && !gone(kept));
        // a set let go is left to the comparison, and a record let go is in no set held
        assert_eq!((in_regular(s, r1), in_regular(s, r3)), (None, None));
        let live = value(id(&set(&[1, 4])).unwrap());
        assert_eq!(in_regular(id_if_canonical(&live).unwrap(), r3), Some(false));
        // a set let go, looked for in a set of records, is left to the comparison (which refuses it)
        assert_eq!(in_regular(id_if_canonical(&live).unwrap(), s), None);
        // an equal value takes the id, on the node made for it
        let before = revived();
        assert_eq!(id(&set(&[1, 2])), Some(s));
        assert_eq!(revived(), before);
        // the value by id is built again from the ids of its parts, with its word (and so are the
        // function, its set and that set's record, which went with it; the other set is the one above)
        let v = value(t);
        assert_eq!((id_if_canonical(&v), word(t), revived()), (Some(t), w, before + 4));
        assert_eq!(value_word(&v).unwrap(), value_word(&tup(vec![set(&[1, 2]), Value::Int(5), fcn(7)])).unwrap());
        match &v {
            Value::Tuple(x) => {
                assert_eq!(ident(&x.e[0], &value(s)), Some(true));
                assert_eq!(fmt(&x.e[2]), fmt(&fcn(7)));
            }
            _ => unreachable!(),
        }
        // held, it stays; let go again, it needs no new run
        sweep(&[]);
        assert!(!gone(t));
        let runs = TABLE.with(|tb| tb.borrow().packed.len());
        drop(v);
        sweep(&[]);
        assert!(gone(t) && TABLE.with(|tb| tb.borrow().packed.len()) == runs);
        with_ids(|ids| assert!(matches!(ids.value(t), Value::Tuple(_))));
    }

    #[test]
    fn names_and_a_domain_with_the_same_numbers_stay_apart() {
        reset();
        let a = str_id("a");
        // a domain whose element has the id one more than the string id of the field name
        while len() < a.0 as usize {
            id(&tup(vec![Value::Int(-(len() as i64) - 10)])).unwrap();
        }
        let d = tup(vec![Value::Int(-1)]);
        assert_eq!(id(&d), Some(a.0 + 1));
        let r = id(&make_record(&[a], vec![Value::Int(0)])).unwrap();
        let f = id(&make_fcn(&[d], vec![Value::Int(0)])).unwrap();
        sweep(&[]);
        let gone = |x: Id| TABLE.with(|tb| matches!(tb.borrow().vals[x as usize], Value::Undef));
        assert!(gone(r) && gone(f));
        assert_eq!(fmt(&value(r)), "[a |-> 0]");
        assert_eq!(fmt(&value(f)), "(<<-1>> :> 0)");
    }

    #[test]
    fn ids_name_values() {
        reset();
        let a = id(&tup(vec![Value::Int(1), Value::Str(str_id("y"))])).unwrap();
        let b = id(&tup(vec![Value::Int(1), Value::Str(str_id("y"))])).unwrap();
        assert_eq!(a, b);
        let one = id(&Value::Int(1)).unwrap();
        assert_ne!(one, a);
        assert_eq!(id(&Value::Int(1)), Some(one));
        // a scalar and a model value with the same number are different values
        assert_ne!(id(&Value::Str(str_id("y"))), id(&Value::Model(str_id("y"))));
        assert_eq!(word(a), value_word(&value(a)).unwrap());
        assert!(id(&Value::Set(Rc::new(SetV::new(SetK::Interval(1, 2))))).is_none());
    }
}
