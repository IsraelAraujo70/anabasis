//! Action properties, invariants and state constraints in a search on ids.
//!
//! An action property `[A]_v` is looked at on every step of the search, also a step to a state seen
//! before, and an invariant on every new state. Evaluating them each time costs more than finding the
//! step did, yet most read a few variables only and so see the same values again and again.
//! `StepMemo` remembers, by the ids of the values a property reads (`hashcons`), the combinations for
//! which it was found to hold; a step with such a combination is not evaluated. An invariant is
//! taken conjunct by conjunct (`conjuncts`), each with a memo of its own, and a conjunct that reads
//! nothing a step changed holds after it because it held before. A state constraint is taken the same
//! way, with one more memo for the combinations it was found false for (`of_state_false`). What a
//! predicate reads is told from its text (`Reads`).
use crate::ast::{Bound, DefNode, LetDef, LocalDef, Node, Param, Res, E, K, N};
use crate::eval::{base_of, Bind, Evaluator, C};
use crate::hashcons::{Id, NOT_INTERNED};
use crate::intern::Name;
use crate::model::Pred;
use crate::modules::Def;
use crate::value::Value;
use std::collections::{HashMap, HashSet};
use std::hash::Hasher;
use std::rc::Rc;

/// A set of combinations of ids, all of one length. The ids are kept side by side in arrays, and a
/// table with open addressing holds the number of each combination, so one costs four bytes per id and
/// eight to sixteen for the table, where a set of vectors took some 60 and an allocation for each.
/// Every worker has its own memos, and a model can have many.
#[derive(Default)]
struct Keys {
    /// the combinations, one after the other, `CHUNK` to an array (an array that grew would be copied
    /// again and again, and the allocator keeps what was left behind for a while)
    ids: Vec<Vec<Id>>,
    /// by hash: the number of a combination + 1, 0 for none; a power of two long, at most half taken
    index: Vec<u32>,
    len: usize,
}
impl Keys {
    const CHUNK: usize = 1 << 10;
    fn len(&self) -> usize {
        self.len
    }
    fn is_empty(&self) -> bool {
        self.len == 0
    }
    #[inline]
    fn hash(key: &[Id]) -> usize {
        let mut h = crate::codec::Fx::default();
        for &x in key {
            h.write_u32(x);
        }
        h.finish() as usize
    }
    /// Where `key` is in the index, or the free place it would go to.
    #[inline]
    fn find(&self, key: &[Id]) -> (usize, bool) {
        let (n, mask) = (key.len(), self.index.len() - 1);
        let mut i = Self::hash(key) & mask;
        loop {
            let c = self.index[i] as usize;
            if c == 0 {
                return (i, false);
            }
            // (a loop: the combinations are a few ids long, and comparing slices is a call)
            let at = (c - 1) % Self::CHUNK * n;
            if self.ids[(c - 1) / Self::CHUNK][at..at + n].iter().zip(key).all(|(a, b)| a == b) {
                return (i, true);
            }
            i = (i + 1) & mask;
        }
    }
    #[inline]
    fn contains(&self, key: &[Id]) -> bool {
        // (a predicate that reads no variable has the one combination)
        if self.len == 0 || key.is_empty() {
            return self.len > 0;
        }
        self.find(key).1
    }
    fn insert(&mut self, key: &[Id]) {
        let n = key.len();
        if n == 0 {
            self.len = 1;
            return;
        }
        if (self.len + 1) * 2 > self.index.len() {
            let mask = (self.index.len() * 2).max(16) - 1;
            self.index.clear();
            self.index.resize(mask + 1, 0);
            for (c, k) in self.ids.iter().flat_map(|a| a.chunks_exact(n)).enumerate() {
                let mut i = Self::hash(k) & mask;
                while self.index[i] != 0 {
                    i = (i + 1) & mask;
                }
                self.index[i] = c as u32 + 1;
            }
        }
        let (i, found) = self.find(key);
        if !found {
            if self.len % Self::CHUNK == 0 {
                self.ids.push(Vec::with_capacity(Self::CHUNK * n));
            }
            self.ids[self.len / Self::CHUNK].extend_from_slice(key);
            self.len += 1;
            self.index[i] = self.len as u32;
        }
    }
}

/// The room the memos of a model's action properties, or those of its invariants, have together: the
/// number of combinations in the first sets of all of them, and in the second sets. It is taken by
/// need, so that a predicate that meets a few values leaves its share to one that meets many: the
/// invariant BoundedNetwork of MCLamportMutex keeps 138,598, where a seventh of `ROOM` is 37,449.
#[derive(Default)]
pub(crate) struct Room([std::cell::Cell<usize>; 2]);

/// Puts `key` into `keys`, set `set` (0 or 1) of a memo, if there is room.
fn put(keys: &mut Keys, room: &Room, set: usize, key: &[Id]) {
    let n = keys.len();
    if n < StepMemo::FLOOR || room.0[set].get() < StepMemo::ROOM {
        keys.insert(key);
        room.0[set].set(room.0[set].get() + keys.len() - n);
    }
}

pub(crate) struct StepMemo {
    /// the variables `v` reads
    sub: Vec<u32>,
    /// the variables `A` reads in the first state of a step, and in the second
    cur: Vec<u32>,
    nxt: Vec<u32>,
    /// the room this memo shares with the others of its kind (`Room`)
    room: Rc<Room>,
    /// the combinations for which `A` is true
    holds: Keys,
    /// those (followed by the ids of `sub`) for which `A` is false and `v` has a value: a step that
    /// leaves `v` alone then satisfies the property. (TLC evaluates `A` first, so an error in `A` is
    /// reported also on such a step: only combinations that were evaluated are known.)
    quiet: Keys,
    /// the combination of the step last asked about; `keyed`: it has one
    key: Vec<Id>,
    keyed: bool,
    /// steps asked about and steps known since the last look at the two, steps not to ask about until
    /// the next try, and how many that will be after another try that did not pay
    asked: u32,
    hits: u32,
    pause: u64,
    wait: u64,
    /// (EVERYSTATE_EVAL_STATS: the same two counts, before the last look)
    total: (u64, u64),
    /// (EVERYSTATE_EVAL_STATS: a conjunct of an invariant: the steps that changed nothing it reads)
    same: u64,
    /// A conjunct `x \in SUBSET S` or `x \subseteq S`, with `x` a variable and `S` a set that reads no
    /// variable: the variable, and whether some state was found to satisfy it. Such a conjunct holds
    /// when every element of `x` is in `S`, so it is remembered by element: `holds` has the ids of the
    /// elements met in a state that satisfied it, one per key. A set that grows by one element at a
    /// time (the messages sent so far) has a new id in every state, but its elements recur. `quiet`
    /// has the ids of whole sets that satisfied it, asked first (a set of a few values recurs too).
    /// A conjunct `x \in [S -> T]` is remembered so by the values of the function (`Range`), which
    /// recur as the elements of a set do.
    each: Option<(u32, bool, Parts)>,
    /// (`Range`) a function that satisfied the conjunct: another one is known only with its domain
    shape: Option<Value>,
}
/// What a conjunct remembered by element (`StepMemo::each`) takes its variable apart into.
#[derive(Clone, Copy, PartialEq)]
enum Parts {
    /// `x \in SUBSET S`, `x \subseteq S`: the elements of the set
    Elems,
    /// `x \in [S -> T]`: the values of the function. It holds when the domain is `S` and every value
    /// is in `T`, so when the domain is that of a function that satisfied it and every value is one
    /// that such a function had.
    Range,
}
/// The values of a function, None for anything else.
fn range(f: &Value) -> Option<&[Value]> {
    match f {
        Value::Tuple(t) => Some(&t.e),
        Value::Record(r) => Some(&r.vals),
        Value::Fcn(f) => Some(&f.vals),
        _ => None,
    }
}
/// Two functions with the same domain. (Functions are kept in one canonical form, so the domain
/// decides the form: see `Value`.)
fn same_domain(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Tuple(a), Value::Tuple(b)) => a.len() == b.len(),
        (Value::Record(a), Value::Record(b)) => Rc::ptr_eq(&a.names, &b.names) || a.names == b.names,
        (Value::Fcn(a), Value::Fcn(b)) => {
            Rc::ptr_eq(&a.dom, &b.dom)
                || a.dom.len() == b.dom.len() && a.dom.iter().zip(b.dom.iter()).all(|(x, y)| crate::hashcons::id(x).is_some_and(|i| crate::hashcons::id(y) == Some(i)))
        }
        _ => false,
    }
}
impl StepMemo {
    /// The combinations remembered for all the action properties of a model, in each of the two sets
    /// (and for all the conjuncts of its invariants): a step with a combination beyond them is
    /// evaluated. A memo may hold `FLOOR` whatever the others hold.
    const ROOM: usize = 1 << 18;
    const FLOOR: usize = 1 << 10;
    /// Every so many steps: when fewer than one in eight was known, the combinations are dropped and
    /// the property is evaluated on every step for a while (twice as long after each such try).
    const WINDOW: u32 = 1 << 13;

    /// None when what the property reads cannot be told, or evaluating it twice might not give the same.
    /// `room`: shared with the other action properties of the model.
    pub(crate) fn of(ev: &Evaluator, p: &Pred, nvars: usize, room: &Rc<Room>) -> Option<StepMemo> {
        let E::Op(K::BoxAct, a) = &p.e.e else { return None };
        let reads = |n: N| {
            let mut r = Reads { ev, seen: HashSet::new(), under: HashMap::new(), keep: vec![], bound: vec![], entry: false, params: (&[], vec![]), out: [vec![false; nvars], vec![false; nvars]], left: 100_000 };
            let list = |m: &[bool]| m.iter().enumerate().filter(|x| *x.1).map(|x| x.0 as u32).collect::<Vec<u32>>();
            r.expr(n, false, &p.ctx).then(|| (list(&r.out[0]), list(&r.out[1])))
        };
        let ((cur, nxt), (sub, primed)) = (reads(&a[0])?, reads(&a[1])?);
        if !primed.is_empty() {
            return None;
        }
        Some(Self::new(sub, cur, nxt, room))
    }
    fn new(sub: Vec<u32>, cur: Vec<u32>, nxt: Vec<u32>, room: &Rc<Room>) -> StepMemo {
        StepMemo { sub, cur, nxt, room: room.clone(), holds: Keys::default(), quiet: Keys::default(), key: vec![], keyed: false, asked: 0, hits: 0, pause: 0, wait: Self::WINDOW as u64, total: (0, 0), same: 0, each: None, shape: None }
    }
    /// For a predicate on one state (a conjunct of an invariant), asked about the state a step leads
    /// to. None as for `of`. `room`: shared with the other such predicates of the model.
    pub(crate) fn of_state(ev: &Evaluator, e: N, ctx: &C, nvars: usize, room: &Rc<Room>) -> Option<StepMemo> {
        let mut r = Reads { ev, seen: HashSet::new(), under: HashMap::new(), keep: vec![], bound: vec![], entry: false, params: (&[], vec![]), out: [vec![false; nvars], vec![false; nvars]], left: 100_000 };
        if !r.expr(e, false, ctx) || r.out[1].contains(&true) {
            return None;
        }
        let reads: Vec<u32> = r.out[0].iter().enumerate().filter(|x| *x.1).map(|x| x.0 as u32).collect();
        let each = match &e.e {
            E::Op(K::In, a) => match &a[1].e {
                E::Op(K::Powerset, s) => Some((&a[0], &s[0], Parts::Elems)),
                E::Op(K::FnSet, _) => Some((&a[0], &a[1], Parts::Range)),
                _ => None,
            },
            E::Op(K::Subseteq, a) => Some((&a[0], &a[1], Parts::Elems)),
            _ => None,
        }
        .and_then(|(x, set, parts)| {
            // `x` a variable as it is (no substitution of an instance), `S` the same in every state
            let E::App { name, args, r: res, .. } = &x.e else { return None };
            let Res::Decl(d) = res.get() else { return None };
            if !d.is_var || !args.is_empty() || ev.env_lookup(&base_of(ctx), *name).is_some() {
                return None;
            }
            let k = u32::try_from(d.idx.get()).ok()?;
            let mut r = Reads { ev, seen: HashSet::new(), under: HashMap::new(), keep: vec![], bound: vec![], entry: false, params: (&[], vec![]), out: [vec![false; nvars], vec![false; nvars]], left: 100_000 };
            (r.expr(set, false, ctx) && !r.out.iter().flatten().any(|&b| b) && reads == [k]).then_some((k, false, parts))
        });
        let mut m = Self::new(vec![], vec![], reads, room);
        m.each = each;
        Some(m)
    }
    /// A memo of the combinations of values for which a predicate on one state is false, the predicate
    /// taken whole: `known(&[], row)` tells whether it is known to be false in the state with ids `row`,
    /// `note(true, ..)` notes that it was. None as for `of`.
    pub(crate) fn of_state_false(ev: &Evaluator, e: N, ctx: &C, nvars: usize, room: &Rc<Room>) -> Option<StepMemo> {
        let mut m = Self::of_state(ev, e, ctx, nvars, room)?;
        // (remembering by element is for a predicate that holds)
        m.each = None;
        Some(m)
    }
    /// (of a predicate on one state) The step from the state with ids `cur` to the one with ids `row`
    /// changed nothing it reads.
    pub(crate) fn unchanged(&self, cur: &[Id], row: &[Id]) -> bool {
        self.nxt.iter().all(|&k| cur[k as usize] == row[k as usize] && row[k as usize] < NOT_INTERNED)
    }
    /// `known` for a predicate on one state (`of_state`), in the state with ids `row` that a step from
    /// the state with ids `cur` leads to (None: an initial state). The state the step comes from
    /// satisfies the predicate, so a step that changes nothing the predicate reads keeps it.
    pub(crate) fn known_after(&mut self, cur: Option<&[Id]>, row: &[Id]) -> bool {
        if cur.is_some_and(|cur| self.unchanged(cur, row)) {
            self.keyed = false;
            self.same += 1;
            return true;
        }
        if self.each.is_some() {
            return self.known_each(row);
        }
        self.known(&[], row)
    }
    /// `known_after` for a conjunct remembered by element (`each`): every element of the set has an id
    /// in `holds`. (Not before a state satisfied the conjunct: an empty set would be known without `S`
    /// ever evaluated.)
    #[inline(never)]
    fn known_each(&mut self, row: &[Id]) -> bool {
        self.keyed = false;
        let Some((k, held, parts)) = self.each else { return false };
        if self.pause > 0 {
            self.pause -= 1;
            return false;
        }
        let x = row[k as usize];
        if x >= NOT_INTERNED {
            return false;
        }
        let yes = held
            && (self.quiet.contains(&[x])
                || match (crate::hashcons::value(x), parts) {
                    (Value::Set(s), Parts::Elems) => match &s.k {
                        crate::value::SetK::Enum(es) => es.iter().all(|e| crate::hashcons::id(e).is_some_and(|i| self.holds.contains(&[i]))),
                        _ => false,
                    },
                    (f, Parts::Range) => {
                        self.shape.as_ref().is_some_and(|g| same_domain(&f, g))
                            && range(&f).is_some_and(|vs| vs.iter().all(|e| crate::hashcons::id(e).is_some_and(|i| self.holds.contains(&[i]))))
                    }
                    _ => false,
                } && {
                    put(&mut self.quiet, &self.room, 1, &[x]);
                    true
                });
        // (nothing to note about a set known to satisfy it, should the invariant be evaluated all the same)
        self.keyed = !yes;
        self.count(yes);
        yes
    }
    /// (of a conjunct of an invariant) It reads a variable that `row` holds as a value, without an id.
    pub(crate) fn reads_value(&self, row: &[Id]) -> bool {
        self.nxt.iter().any(|&k| row[k as usize] >= NOT_INTERNED)
    }
    /// `v` is the same in both states of the step, by the ids of what it reads.
    fn still(&self, cur: &[Id], row: &[Id]) -> bool {
        self.sub.iter().all(|&k| cur[k as usize] == row[k as usize] && cur[k as usize] < NOT_INTERNED)
    }
    /// Whether the step from the state with ids `cur` to the one with ids `row` is known to satisfy the
    /// property.
    pub(crate) fn known(&mut self, cur: &[Id], row: &[Id]) -> bool {
        self.keyed = false;
        if self.pause > 0 {
            self.pause -= 1;
            return false;
        }
        self.key.clear();
        self.key.extend(self.cur.iter().map(|&k| cur[k as usize]).chain(self.nxt.iter().map(|&k| row[k as usize])));
        if self.key.iter().any(|&x| x >= NOT_INTERNED) {
            return false;
        }
        self.keyed = true;
        let mut yes = self.holds.contains(&self.key);
        if !yes && !self.quiet.is_empty() && self.still(cur, row) {
            let n = self.key.len();
            self.key.extend(self.sub.iter().map(|&k| cur[k as usize]));
            yes = self.quiet.contains(&self.key);
            self.key.truncate(n);
        }
        self.count(yes);
        yes
    }
    /// One more state or step asked about; every `WINDOW` of them, whether the memo pays.
    #[inline]
    fn count(&mut self, yes: bool) {
        self.asked += 1;
        self.hits += yes as u32;
        if self.asked == Self::WINDOW {
            if self.hits < Self::WINDOW / 8 {
                self.drop_keys();
                self.pause = self.wait;
                self.wait = self.wait.saturating_mul(2);
            } else {
                self.wait = Self::WINDOW as u64;
            }
            self.total = (self.total.0 + self.asked as u64, self.total.1 + self.hits as u64);
            (self.asked, self.hits) = (0, 0);
        }
    }
    /// The combinations are dropped, and their room given back.
    #[cold]
    #[inline(never)]
    fn drop_keys(&mut self) {
        for (set, n) in [self.holds.len(), self.quiet.len()].into_iter().enumerate() {
            self.room.0[set].set(self.room.0[set].get() - n);
        }
        (self.holds, self.quiet) = Default::default();
    }
    /// `note` for a conjunct remembered by element (`each`) that held: the set and each of its elements.
    #[inline(never)]
    fn note_each(&mut self, row: &[Id]) {
        let Some((k, _, parts)) = self.each else { return };
        let x = crate::hashcons::value(row[k as usize]);
        let parts_of = match (&x, parts) {
            (Value::Set(s), Parts::Elems) => match &s.k {
                crate::value::SetK::Enum(es) => Some(&es[..]),
                _ => None,
            },
            (f, Parts::Range) => range(f).filter(|_| self.shape.as_ref().is_none_or(|g| same_domain(f, g))),
            _ => None,
        };
        if let Some(es) = parts_of {
            put(&mut self.quiet, &self.room, 1, &[row[k as usize]]);
            for e in es.iter() {
                if let Some(i) = crate::hashcons::id(e) {
                    put(&mut self.holds, &self.room, 0, &[i]);
                }
            }
            if parts == Parts::Range && self.shape.is_none() {
                self.shape = Some(x.clone());
            }
            self.each = Some((k, true, parts));
        }
    }
    /// The step `known` was last asked about satisfies the property: with `A` true (`a`), or with `A`
    /// false and `v` the same in both states.
    /// The state is known otherwise than by asking: nothing is to be noted of it.
    pub(crate) fn not_asked(&mut self) {
        self.keyed = false;
    }
    pub(crate) fn note(&mut self, a: bool, cur: &[Id], row: &[Id]) {
        if !self.keyed || self.pause > 0 {
            return;
        }
        if self.each.is_some() {
            if a {
                self.note_each(row);
            }
            return;
        }
        if a {
            put(&mut self.holds, &self.room, 0, &self.key);
        } else if self.still(cur, row) {
            let n = self.key.len();
            self.key.extend(self.sub.iter().map(|&k| cur[k as usize]));
            put(&mut self.quiet, &self.room, 1, &self.key);
            self.key.truncate(n);
        }
    }
    pub(crate) fn report(&self) -> String {
        let (asked, hits) = (self.total.0 + self.asked as u64, self.total.1 + self.hits as u64);
        format!("reads {} + {} variables, {} in the subscript; {} steps asked about, {} known; {} + {} combinations", self.cur.len(), self.nxt.len(), self.sub.len(), asked, hits, self.holds.len(), self.quiet.len())
    }
    /// (of a conjunct of an invariant)
    pub(crate) fn report_state(&self) -> String {
        let (asked, hits) = (self.total.0 + self.asked as u64, self.total.1 + self.hits as u64);
        format!("reads {} variables; {} states unchanged in them, {} asked about, {} known; {} combinations", self.nxt.len(), self.same, asked, hits, self.holds.len())
    }
}

/// The conjuncts of the predicate `e`, in the order they are evaluated in: a conjunction is taken
/// apart, also behind the name of a definition without parameters. `e` holds exactly when all of them
/// do, and evaluating them in turn up to the first that does not hold is evaluating `e`.
pub(crate) fn conjuncts(ev: &Evaluator, e: N, ctx: &C, depth: u32, out: &mut Vec<(N, C)>) {
    match &e.e {
        E::Op(K::And, a) if depth < 64 => {
            for c in a {
                conjuncts(ev, c, ctx, depth + 1, out);
            }
        }
        E::App { args, r, .. } if depth < 64 && args.is_empty() && matches!(r.get(), Res::Def(_)) => match ev.expand_app(e, ctx) {
            Ok(Some((body, c))) => conjuncts(ev, body, &c, depth + 1, out),
            _ => out.push((e, ctx.clone())),
        },
        _ => out.push((e, ctx.clone())),
    }
}

/// Which variables evaluating an expression on a step may read: `out[0]` in the first state, `out[1]`
/// in the second. It follows what the evaluator would: definitions, the substitutions of an instance,
/// and what the names of a context stand for.
struct Reads<'a> {
    ev: &'a Evaluator,
    /// what was looked at, by address: (definition or binding, under a prime, context)
    seen: HashSet<(usize, bool, usize)>,
    /// A definition with parameters (by address, and context), looked at outside a prime: which of its
    /// parameters it reads under one, as `Monotonic(x) == x' >= x` does. The argument is then read in
    /// the second state too, where the definition is used. None while the definition is looked at.
    under: HashMap<(usize, usize), Option<Vec<bool>>>,
    /// the contexts made here (an address in `seen` is not used again while they live)
    keep: Vec<C>,
    /// the bound variables in scope: a prime leaves their values alone
    bound: Vec<Name>,
    /// the text being looked at (the body of a definition, say) is all under a prime
    entry: bool,
    /// the parameters of the definition being looked at, and those read under a prime so far
    params: (&'static [Param], Vec<bool>),
    out: [Vec<bool>; 2],
    /// expressions it may still look at
    left: u32,
}
fn at(c: &C) -> usize {
    c.as_ref().map_or(0, |c| Rc::as_ptr(c) as usize)
}
impl Reads<'_> {
    /// False when it cannot be told, or the expression has an operator that does not give the same
    /// every time (`compile::same_again`).
    fn expr(&mut self, n: N, primed: bool, ctx: &C) -> bool {
        if self.left == 0 {
            return false;
        }
        self.left -= 1;
        match &n.e {
            E::Op(K::Prime, a) => self.expr(&a[0], true, ctx),
            E::Op(K::Unchanged, a) => !primed && self.expr(&a[0], false, ctx) && self.expr(&a[0], true, ctx),
            E::Op(K::BoxAct | K::AngleAct, a) => !primed && self.expr(&a[0], false, ctx) && self.expr(&a[1], false, ctx) && self.expr(&a[1], true, ctx),
            E::Op(K::Enabled | K::Cdot | K::Always | K::Eventually | K::LeadsTo | K::Wf | K::Sf | K::Guarantee, _) => false,
            E::TQuant { .. } | E::StepRef | E::AssumeProve(..) => false,
            E::Quant { bounds, body, .. } | E::FnDef { bounds, body, .. } => self.bind(&bounds.iter().collect::<Vec<_>>(), body, primed, ctx),
            E::SetMap { e, bounds } => self.bind(&bounds.iter().collect::<Vec<_>>(), e, primed, ctx),
            E::Choose { bound, body } | E::SetFilter { bound, pred: body } => self.bind(&[bound], body, primed, ctx),
            E::Let { defs, body } => {
                defs.iter().all(|d| match d {
                    LetDef::Def(d) => self.expr(&d.body, primed, ctx),
                    LetDef::Inst(_) => false,
                }) && self.expr(body, primed, ctx)
            }
            E::App { name, args, r, .. } => {
                (match r.get() {
                    Res::Decl(d) => match self.ev.env_lookup(&base_of(ctx), *name) {
                        // (inside an instance: what was substituted for the name)
                        Some(v) => self.value(&v, primed),
                        None if d.is_var => match usize::try_from(d.idx.get()) {
                            Ok(i) if i < self.out[0].len() => {
                                self.out[primed as usize][i] = true;
                                true
                            }
                            _ => false,
                        },
                        None => d.subst.get().map_or(true, |sd| {
                            let under = self.def(sd, primed, &None, false);
                            self.again(under, args, ctx)
                        }),
                    },
                    Res::Def(d) => {
                        let under = self.def(d, primed, &base_of(ctx), false);
                        self.again(under, args, ctx)
                    }
                    Res::Local => self.local(n, *name, primed, ctx),
                    Res::None => false,
                }) && args.iter().all(|a| self.expr(a, primed, ctx))
            }
            _ => {
                let mut ok = true;
                crate::modules::for_children(n, &mut |c| ok = ok && self.expr(c, primed, ctx));
                ok
            }
        }
    }
    /// The arguments of a definition that reads some of its parameters under a prime (`under`, from
    /// `def`): those are read in the second state.
    fn again(&mut self, under: Option<Vec<bool>>, args: &'static [Node], ctx: &C) -> bool {
        match under {
            None => false,
            Some(u) if !u.contains(&true) => true,
            // (an operator given without its arguments is applied where they cannot be seen)
            Some(u) => u.len() == args.len() && u.iter().zip(args).all(|(u, a)| !*u || self.expr(a, true, ctx)),
        }
    }
    fn bind(&mut self, bs: &[&'static Bound], body: N, primed: bool, ctx: &C) -> bool {
        let n = self.bound.len();
        let mut ok = bs.iter().all(|b| b.set.as_ref().map_or(true, |s| self.expr(s, primed, ctx)));
        for b in bs {
            self.bound.extend(b.names.iter().flatten().chain(b.tuple.iter().flatten()));
        }
        ok = ok && self.expr(body, primed, ctx);
        self.bound.truncate(n);
        ok
    }
    /// A name that is no definition or declaration of a module.
    fn local(&mut self, n: N, name: Name, primed: bool, ctx: &C) -> bool {
        if self.bound.contains(&name) {
            return true;
        }
        // (as `Evaluator::lookup`)
        let mut head: Option<&Rc<crate::eval::Ctx>> = None;
        let mut c = ctx.as_ref();
        while let Some(x) = c {
            if x.let_head {
                head = Some(x);
            }
            if x.name == name {
                return match &x.val {
                    Bind::Val(v) => self.value(v, primed),
                    Bind::LetLazy { body, .. } => self.once(Rc::as_ptr(x) as usize, primed, 0) || self.scope(body, primed, &head.cloned(), &[]).is_some(),
                    Bind::LetOp(d) => self.once(Rc::as_ptr(x) as usize, primed, 0) || self.scope(&d.body, primed, &head.cloned(), &[]).is_some(),
                    Bind::LetInst(_) => false,
                };
            }
            c = x.next.as_ref();
        }
        // A name of the text looked at: a parameter, or a LET definition. It stands for an expression
        // that was looked at where it is written, in the state that text is in. A prime since then moves
        // it to the second state: the expression of a LET definition without parameters is at hand to
        // look at again, another is not.
        match n.ld.get() {
            _ if primed == self.entry => true,
            Some(LocalDef::Let(d)) => self.once(d as *const DefNode as usize, true, at(ctx)) || self.expr(&d.body, true, ctx),
            // a parameter of the definition being looked at: noted, for where the definition is used
            _ => match self.params.0.iter().position(|p| p.name == name) {
                Some(i) if self.params.0[i].arity == 0 => {
                    self.params.1[i] = true;
                    true
                }
                _ => false,
            },
        }
    }
    /// What a name of a context stands for.
    fn value(&mut self, v: &Value, primed: bool) -> bool {
        match v {
            Value::Thunk(lz) => self.once(Rc::as_ptr(lz) as usize, primed, 0) || self.scope(lz.e, primed, &lz.ctx, &[]).is_some(),
            Value::Closure(c) => self.once(Rc::as_ptr(c) as usize, primed, 0) || self.scope(c.body, primed, &c.ctx, &[]).is_some(),
            // (its arguments are not at hand here)
            Value::DefRef(d) => self.def(d.def, primed, &d.base, false).is_some_and(|u| !u.contains(&true)),
            Value::LazyFcn(_) => false,
            _ => true,
        }
    }
    /// True when this was looked at before (or is being looked at).
    fn once(&mut self, what: usize, primed: bool, ctx: usize) -> bool {
        !self.seen.insert((what, primed, ctx))
    }
    /// An expression of another scope: the bound variables around the name that led here are not its.
    /// `params`: the parameters of the definition it is the body of. Gives which of them it reads
    /// under a prime, or None when what it reads cannot be told.
    fn scope(&mut self, n: N, primed: bool, ctx: &C, params: &'static [Param]) -> Option<Vec<bool>> {
        let bound = std::mem::take(&mut self.bound);
        let entry = std::mem::replace(&mut self.entry, primed);
        let outer = std::mem::replace(&mut self.params, (params, vec![false; params.len()]));
        let ok = self.expr(n, primed, ctx);
        (self.bound, self.entry) = (bound, entry);
        let under = std::mem::replace(&mut self.params, outer).1;
        ok.then_some(under)
    }
    /// A definition, reached with or without a prime: which of its parameters it reads under a prime
    /// (see `under`), or None when what it reads cannot be told. `via`: it is the original of an
    /// instance (as `Evaluator::expand_def`).
    fn def(&mut self, d: &'static Def, primed: bool, base: &C, via: bool) -> Option<Vec<bool>> {
        let d = match d.over.get() {
            Some(o) if !(via && o.builtin.get().is_none()) => o,
            _ => d,
        };
        if d.builtin.get().is_some() {
            return crate::compile::builtin_same_again(d).then(Vec::new);
        }
        if let Some(inst) = &d.inst {
            if inst.nparams > 0 {
                return None;
            }
            let env = self.ev.build_env(d, &[], base);
            self.keep.push(env.clone());
            return self.def(inst.orig, primed, &env, true);
        }
        let body = d.body.get()?;
        let me = d as *const Def as usize;
        if primed || d.params.is_empty() {
            // (all of it is in the state its arguments were looked at in)
            return (self.once(me, primed, at(base)) || self.scope(body, primed, base, &[]).is_some()).then(Vec::new);
        }
        match self.under.get(&(me, at(base))) {
            Some(Some(u)) => return Some(u.clone()),
            // (a recursive definition, met again inside itself: any of its arguments may be)
            Some(None) => return Some(vec![true; d.params.len()]),
            None => {}
        }
        self.under.insert((me, at(base)), None);
        let under = self.scope(body, false, base, &d.params)?;
        self.under.insert((me, at(base)), Some(under.clone()));
        Some(under)
    }
}

/// anabasis: the variables (indexes in `Model::vars`) a predicate on one state may read, told from
/// its text as the memos above do. None when that cannot be told.
pub fn state_reads(ev: &Evaluator, p: &Pred, nvars: usize) -> Option<Vec<usize>> {
    let mut r = Reads { ev, seen: HashSet::new(), under: HashMap::new(), keep: vec![], bound: vec![], entry: false, params: (&[], vec![]), out: [vec![false; nvars], vec![false; nvars]], left: 100_000 };
    if !r.expr(p.e, false, &p.ctx) {
        return None;
    }
    // (a prime in a predicate on one state reads the same variable)
    Some((0..nvars).filter(|&i| r.out[0][i] || r.out[1][i]).collect())
}

/// anabasis: what a step of an action depends on and what it may change, as `Model::vars` indexes.
#[derive(Debug, Clone, PartialEq)]
pub struct Footprint {
    /// The variables that decide whether the action is enabled and what it does. One that it only
    /// leaves unchanged is not here.
    pub reads: Vec<bool>,
    /// The variables it may change: all but the ones its text says are unchanged.
    pub writes: Vec<bool>,
}

/// anabasis: the footprint of `a`, told from its text. Never too small. None when it cannot be told.
pub fn footprint(ev: &Evaluator, a: &crate::model::Action, nvars: usize) -> Option<Footprint> {
    let mut r = Reads { ev, seen: HashSet::new(), under: HashMap::new(), keep: vec![], bound: vec![], entry: false, params: (&[], vec![]), out: [vec![false; nvars], vec![false; nvars]], left: 100_000 };
    let mut still = vec![false; nvars];
    if !r.step(a.e, &a.ctx, &mut still, 0) {
        return None;
    }
    let [mut reads, next] = r.out;
    for i in 0..nvars {
        // (its value in the second state is the one in the first)
        reads[i] |= next[i] && still[i];
    }
    Some(Footprint { reads, writes: still.iter().map(|s| !s).collect() })
}

impl Reads<'_> {
    /// (`variables`) where a tuple begins and ends
    const TUPLE: [usize; 2] = [usize::MAX - 1, usize::MAX];
    /// `expr` for an action: what its conjuncts leave unchanged goes to `still` and is not read.
    fn step(&mut self, n: N, ctx: &C, still: &mut [bool], depth: u32) -> bool {
        let mut same = vec![];
        match &n.e {
            E::Op(K::And, parts) => parts.iter().all(|p| self.step(p, ctx, still, depth)),
            E::Quant { forall: false, bounds, body } => {
                let len = self.bound.len();
                let ok = bounds.iter().all(|b| b.set.as_ref().map_or(true, |s| self.expr(s, false, ctx)));
                for b in bounds {
                    self.bound.extend(b.names.iter().flatten().chain(b.tuple.iter().flatten()));
                }
                let ok = ok && self.step(body, ctx, still, depth);
                self.bound.truncate(len);
                ok
            }
            E::Op(K::Unchanged, a) if self.variables(&a[0], ctx, &mut same, 0) => {
                same.into_iter().filter(|i| !Self::TUPLE.contains(i)).for_each(|i| still[i] = true);
                true
            }
            E::Op(K::Eq, a) => {
                let mut left = vec![];
                if let E::Op(K::Prime, v) = &a[0].e {
                    // (tuple for tuple: `x' = <<x>>` changes `x`)
                    if self.variables(&v[0], ctx, &mut left, 0) && self.variables(&a[1], ctx, &mut same, 0) && left == same {
                        same.into_iter().filter(|i| !Self::TUPLE.contains(i)).for_each(|i| still[i] = true);
                        return true;
                    }
                }
                self.expr(n, false, ctx)
            }
            // (the arguments of a definition may be names bound here, which its context does not have)
            E::App { r, .. } if self.bound.is_empty() && depth < 16 && matches!(r.get(), Res::Def(_)) => match self.ev.expand_app(n, ctx) {
                Ok(Some((body, inner))) => {
                    self.keep.push(inner.clone());
                    self.step(body, &inner, still, depth + 1)
                }
                _ => self.expr(n, false, ctx),
            },
            _ => self.expr(n, false, ctx),
        }
    }
    /// The variables `n` is made of, when it is one, or a tuple of them, also behind a name. A tuple
    /// is between two marks (`TUPLE`).
    fn variables(&self, n: N, ctx: &C, out: &mut Vec<usize>, depth: u32) -> bool {
        match &n.e {
            E::Op(K::Tuple, parts) => {
                out.push(Self::TUPLE[0]);
                let ok = parts.iter().all(|p| self.variables(p, ctx, out, depth));
                out.push(Self::TUPLE[1]);
                ok
            }
            E::App { name, args, r, .. } if args.is_empty() && depth < 16 => match r.get() {
                // (inside an instance a name may stand for something else)
                Res::Decl(d) if d.is_var && self.ev.env_lookup(&base_of(ctx), *name).is_none() => match usize::try_from(d.idx.get()) {
                    Ok(i) if i < self.out[0].len() => {
                        out.push(i);
                        true
                    }
                    _ => false,
                },
                Res::Def(_) => match self.ev.expand_app(n, ctx) {
                    Ok(Some((body, inner))) => self.variables(body, &inner, out, depth + 1),
                    _ => false,
                },
                _ => false,
            },
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_hold_what_was_put_in() {
        for n in 0..4usize {
            let mut k = Keys::default();
            let key = |i: u32| (0..n as u32).map(|j| i.wrapping_mul(2654435761).rotate_left(j) % (1 << 20) + j).collect::<Vec<Id>>();
            assert!(!k.contains(&key(1)) && k.is_empty());
            let mut put = HashSet::new();
            for i in 0..5000 {
                k.insert(&key(i));
                k.insert(&key(i));
                put.insert(key(i));
                assert_eq!(k.len(), put.len());
            }
            assert!((0..5000).all(|i| k.contains(&key(i))));
            assert!((5000..9000).all(|i| k.contains(&key(i)) == put.contains(&key(i))));
        }
    }
}
