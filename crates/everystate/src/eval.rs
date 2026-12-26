//! Expression evaluator and action (next-state / initial-state) enumerator. Port of eval.ts.
use crate::ast::*;
use crate::intern::*;
use crate::modules::{BFn, Builtin, Decl, Def};
use crate::value::*;
use std::cell::{Cell, RefCell, UnsafeCell};
use std::collections::HashMap;
use std::rc::Rc;

// ---------- states ----------
thread_local! {
    static NEXT_STATE_ID: Cell<u64> = const { Cell::new(2) };
    static EV: Cell<Option<&'static Evaluator>> = const { Cell::new(None) };
    static STACK_BASE: Cell<usize> = const { Cell::new(0) };
    static STACK_LIMIT: Cell<usize> = const { Cell::new(usize::MAX) };
    static GEN_MODULUS: RefCell<HashMap<usize, (u64, u64)>> = RefCell::new(HashMap::new());
}
const ANY: u64 = 1;
/// Tag of a cell mark that names a frozen pair of states instead of a state id (`Evaluator::with_pair`).
const PAIR: u64 = 1 << 63;

/// A (possibly partial) assignment of values to variables. `Undef` marks an unassigned variable.
/// Interior mutability is confined to `get`/`set`, which never hand out references.
pub struct StateData {
    /// a number no other state of this thread has had (what the evaluator keys its per-state caches on);
    /// `refill_with` gives the state a new one
    id: Cell<u64>,
    vals: UnsafeCell<Vec<Value>>,
}
fn next_state_id() -> u64 {
    NEXT_STATE_ID.with(|c| {
        let v = c.get();
        c.set(v + 1);
        v
    })
}
pub type StateRef = Rc<StateData>;
impl StateData {
    pub fn new(vals: Vec<Value>) -> StateRef {
        Rc::new(StateData { id: Cell::new(next_state_id()), vals: UnsafeCell::new(vals) })
    }
    #[inline]
    pub fn id(&self) -> u64 {
        self.id.get()
    }
    /// `refill_with` the values of `row`.
    pub fn refill_from(&self, row: &[Value]) {
        self.refill_with(|v| v.extend_from_slice(row));
    }
    /// Makes this another state: the values `fill` puts in (all of them) in the vector the state already
    /// has, which `fill` gets empty, under a new number. Only for a state nothing else holds on to but
    /// the evaluator (whose state it may be).
    pub fn refill_with(&self, fill: impl FnOnce(&mut Vec<Value>)) {
        // SAFETY: single-threaded; the vector is taken out, so nothing is borrowed while its old values
        // are dropped and the new ones put in.
        let mut v = std::mem::take(unsafe { &mut *self.vals.get() });
        v.clear();
        fill(&mut v);
        unsafe { *self.vals.get() = v };
        self.id.set(next_state_id());
    }
    pub fn blank(n: usize) -> StateRef {
        StateData::new(vec![Value::Undef; n])
    }
    #[inline]
    pub fn get(&self, i: usize) -> Value {
        // SAFETY: single-threaded; the reference does not outlive this call and `clone` cannot re-enter.
        let v = unsafe { &*self.vals.get() };
        match v.get(i) {
            Some(x) => x.clone(),
            None => Value::Undef,
        }
    }
    #[inline]
    pub fn is_undef(&self, i: usize) -> bool {
        let v = unsafe { &*self.vals.get() };
        !matches!(v.get(i), Some(x) if !matches!(x, Value::Undef))
    }
    #[inline]
    pub fn set(&self, i: usize, val: Value) {
        let old;
        {
            // SAFETY: as above; the old value is dropped after the borrow ends.
            let v = unsafe { &mut *self.vals.get() };
            if i >= v.len() {
                v.resize(i + 1, Value::Undef);
            }
            old = std::mem::replace(&mut v[i], val);
        }
        // a changed state is another state: what was computed from it before is not reused (`force_cell`)
        self.id.set(next_state_id());
        drop(old);
    }
    /// Every listed variable is unassigned here and assigned in `src`.
    #[inline]
    pub fn can_fill(&self, src: &StateData, idxs: &[u32]) -> bool {
        // SAFETY: as in `get`: shared reads that do not outlive this call.
        let (d, s) = unsafe { (&*self.vals.get(), &*src.vals.get()) };
        idxs.iter().all(|&i| {
            let i = i as usize;
            i < d.len() && i < s.len() && matches!(d[i], Value::Undef) && !matches!(s[i], Value::Undef)
        })
    }
    /// Copies the listed variables from `src` (after `can_fill`: the slots written are unassigned, so no
    /// value is dropped while the vector is borrowed, and `src` is another state).
    #[inline]
    pub fn fill(&self, src: &StateData, idxs: &[u32]) {
        debug_assert!(!std::ptr::eq(self, src));
        // SAFETY: single-threaded; `self` and `src` are different states, `clone` cannot re-enter.
        let (d, s) = unsafe { (&mut *self.vals.get(), &*src.vals.get()) };
        for &i in idxs {
            d[i as usize] = s[i as usize].clone();
        }
        self.id.set(next_state_id());
    }
    /// All of the first `n` variables are assigned.
    #[inline]
    pub fn all_defined(&self, n: usize) -> bool {
        let v = unsafe { &*self.vals.get() };
        v.len() >= n && v[..n].iter().all(|x| !matches!(x, Value::Undef))
    }
    /// Resets variable `i` to unassigned.
    #[inline]
    pub fn clear(&self, i: usize) {
        let old;
        {
            // SAFETY: as in `set`.
            let v = unsafe { &mut *self.vals.get() };
            old = std::mem::replace(&mut v[i], Value::Undef);
        }
        self.id.set(next_state_id());
        drop(old);
    }
    pub fn snapshot(&self, n: usize) -> Vec<Value> {
        let v = unsafe { &*self.vals.get() };
        v[..n].to_vec()
    }
    #[inline]
    pub fn with<T>(&self, f: impl FnOnce(&[Value]) -> T) -> T {
        f(unsafe { &*self.vals.get() })
    }
}

// ---------- contexts ----------
pub type C = Option<Rc<Ctx>>;
pub enum Bind {
    Val(Value),
    /// zero-argument LET definition: evaluated in the context of its LET group
    LetLazy { body: N, v: RefCell<Value>, st: Cell<u64>, d: &'static DefNode },
    LetOp(&'static DefNode),
    LetInst(&'static Def),
}
pub struct Ctx {
    pub name: Name,
    pub val: Bind,
    pub next: C,
    /// head of the enclosing instance environment (substitutions), or None at the root
    pub base: C,
    pub env: bool,      // this node belongs to an instance environment
    pub let_head: bool, // last binding of a LET group
}

#[inline]
pub fn base_of(ctx: &C) -> C {
    match ctx {
        None => None,
        Some(c) => {
            if c.env {
                Some(c.clone())
            } else {
                c.base.clone()
            }
        }
    }
}
#[inline]
pub fn cons(name: Name, val: Value, next: &C) -> C {
    Some(Rc::new(Ctx { name, val: Bind::Val(val), base: base_of(next), next: next.clone(), env: false, let_head: false }))
}

/// A delayed expression (operator argument, instance substitution).
pub struct Lazy {
    pub e: N,
    pub ctx: C,
    v: RefCell<Value>,
    st: Cell<u64>, // state the cached value is valid for; ANY = constant
}
impl Lazy {
    pub fn new(e: N, ctx: C) -> Value {
        Value::Thunk(Rc::new(Lazy { e, ctx, v: RefCell::new(Value::Undef), st: Cell::new(0) }))
    }
}

pub struct Closure {
    pub params: &'static [Param],
    pub body: N,
    pub ctx: C,
    pub name: Name,
}
pub struct DefRef {
    pub def: &'static Def,
    pub base: C,
}

/// A lazily evaluated function (recursive function definitions, functions over non-enumerable domains).
pub struct LazyFcn {
    pub node: N,
    pub ctx: C, // without the binding of the function's own name (added per application)
    memo: Rc<RefCell<HashMap<u64, Vec<(Value, Value)>>>>,
    forced: RefCell<Option<Value>>,
    /// [f EXCEPT ![k] = v] on a function that is not enumerated: later entries win
    over: Vec<(Value, Value)>,
    /// the function `over` was put on: inside the body the function's own name is still that one
    /// (`[f EXCEPT ![0] = 5][3]` is `f[3]`), which is also why the two can share `memo`
    origin: Option<Rc<LazyFcn>>,
    /// the evaluated domain sets, one per bound (TLC evaluates them when it creates the function value)
    doms: RefCell<Option<Rc<Vec<Rc<SetV>>>>>,
    /// Made under TLC's keep-lazy evaluation (`Evaluator::kl`): TLC's FcnLambdaValue without a source.
    /// It is passed on as it is, not built where it is named, and what fails when it is built is the
    /// error's own unless a value that has a source builds it (`force_as`).
    pub kl: bool,
}

struct FnParts {
    bounds: &'static [Bound],
    body: N,
    recname: Option<Name>,
}
fn fn_parts(n: N) -> FnParts {
    match &n.e {
        E::FnDef { bounds, body, recname, .. } => FnParts { bounds, body, recname: *recname },
        _ => unreachable!(),
    }
}

impl LazyFcn {
    fn self_ctx(self: &Rc<Self>) -> C {
        match fn_parts(self.node).recname {
            Some(rn) => cons(rn, Value::LazyFcn(self.origin.as_ref().unwrap_or(self).clone()), &self.ctx),
            None => self.ctx.clone(),
        }
    }
    pub fn body(&self) -> N {
        fn_parts(self.node).body
    }
    pub fn bind(self: &Rc<Self>, ev: &Evaluator, arg: &Value) -> R<C> {
        let p = fn_parts(self.node);
        let bounds = p.bounds;
        let sc = self.self_ctx();
        let mut c = sc.clone();
        let not_in = || -> R<C> { eval_err(format!("Attempted to apply function to argument {}, which is not in the domain of the function.", fmt(arg))) };
        let cached = self.doms.borrow().clone();
        let doms = match cached {
            Some(d) => d,
            None => {
                let mut d = Vec::with_capacity(bounds.len());
                for b in bounds {
                    d.push(ev.eval_set(b.set.as_ref().unwrap(), &sc)?);
                }
                let d = Rc::new(d);
                // a lazy set keeps the context it was built in, which for a recursive function holds the
                // function itself: do not close that cycle
                if p.recname.is_none() || !d.iter().any(|x| captures_ctx(&Value::Set(x.clone()))) {
                    *self.doms.borrow_mut() = Some(d.clone());
                }
                d
            }
        };
        let one = bounds.len() == 1 && (bounds[0].tuple.is_some() || bounds[0].names.as_ref().unwrap().len() == 1);
        if one {
            let b = &bounds[0];
            let s = &doms[0];
            if !s.contains(arg)? {
                return eval_err(format!("In applying the function\n{},\nthe first argument is:\n{}\nwhich is not in its domain.\n", self.show(ev), crate::pprint::ppr(&fmt(arg))));
            }
            c = match &b.tuple {
                Some(t) => ev.bind_tuple(t, arg, &c)?,
                None => cons(b.names.as_ref().unwrap()[0], arg.clone(), &c),
            };
        } else {
            let t = match arg {
                Value::Tuple(t) => t,
                _ => return not_in(),
            };
            let mut i = 0;
            for (bi, b) in bounds.iter().enumerate() {
                let s = &doms[bi];
                let cnt = if b.tuple.is_some() { 1 } else { b.names.as_ref().unwrap().len() };
                for j in 0..cnt {
                    let a = match t.get(i) {
                        Some(a) => a,
                        None => return not_in(),
                    };
                    i += 1;
                    if !s.contains(a)? {
                        return not_in();
                    }
                    c = match &b.tuple {
                        Some(tp) => ev.bind_tuple(tp, a, &c)?,
                        None => cons(b.names.as_ref().unwrap()[j], a.clone(), &c),
                    };
                }
            }
            if i != t.len() {
                return not_in();
            }
        }
        Ok(c)
    }
    pub fn new(node: N, ctx: C) -> Rc<LazyFcn> {
        Rc::new(LazyFcn { node, ctx, memo: Rc::new(RefCell::new(HashMap::new())), forced: RefCell::new(None), over: Vec::new(), origin: None, doms: RefCell::new(None), kl: false })
    }
    fn is_rec(&self) -> bool {
        matches!(&self.node.e, E::FnDef { is_rec, .. } if is_rec.get())
    }
    /// The function is its constructor alone, outside any binding: no context, no EXCEPT on top. (Then
    /// the node says all there is to say about it, and compiled code may apply it: `compile::FnPt`.)
    pub fn bare(&self) -> bool {
        self.ctx.is_none() && self.over.is_empty()
    }
    /// The domain sets, one per bound, evaluated by `eval` the first time (as `bind` does).
    pub fn doms_with(&self, eval: impl FnOnce() -> R<Vec<Rc<SetV>>>) -> R<Rc<Vec<Rc<SetV>>>> {
        if let Some(d) = self.doms.borrow().as_ref() {
            return Ok(d.clone());
        }
        let d = Rc::new(eval()?);
        *self.doms.borrow_mut() = Some(d.clone());
        Ok(d)
    }
    pub fn show(self: &Rc<Self>, ev: &Evaluator) -> String {
        match self.force(ev) {
            Ok(Value::LazyFcn(_)) => "<lazy function>".to_string(),
            Ok(f) => crate::pprint::ppr(&fmt(&f)),
            Err(e) if matches!(*e, Fail::Tla(_)) => "<lazy function>".to_string(),
            Err(_) => "<lazy function>".to_string(),
        }
    }
    pub fn with_override(self: &Rc<Self>, key: Value, val: Value) -> Rc<LazyFcn> {
        let mut over = self.over.clone();
        over.push((key, val));
        Rc::new(LazyFcn { node: self.node, ctx: self.ctx.clone(), memo: self.memo.clone(), forced: RefCell::new(None), over, origin: Some(self.origin.as_ref().unwrap_or(self).clone()), doms: RefCell::new(self.doms.borrow().clone()), kl: self.kl })
    }
    /// `lazy`: the caller keeps a function-valued result unevaluated (it is applied right away)
    pub fn apply(self: &Rc<Self>, ev: &Evaluator, arg: &Value, lazy: bool) -> R<Value> {
        for (k, v) in self.over.iter().rev() {
            if val_eq(k, arg)? {
                return Ok(v.clone());
            }
        }
        // The memo is what makes recursive function definitions (fib[n]) linear; a function that is not
        // recursive is evaluated at each application, as in TLC.
        let key = if self.is_rec() {
            let mut h = Hasher::new();
            if h.value(arg).is_ok() { Some(h.finish()) } else { None }
        } else {
            None
        };
        if let Some(k) = key {
            if let Some(bucket) = self.memo.borrow().get(&k) {
                for (a, v) in bucket {
                    if matches!(val_eq(a, arg), Ok(true)) {
                        return Ok(v.clone());
                    }
                }
            }
        }
        check_stack()?;
        let c = self.bind(ev, arg)?;
        let (s0, p0) = (ev.st_touch.get(), ev.pr_touch.get());
        // like TLC, the body of a recursive function is evaluated in keep-lazy mode
        let v = if lazy || self.is_rec() { ev.eval_lazy(self.body(), &c)? } else { ev.eval(self.body(), &c)? };
        if let Some(k) = key {
            // (nor a value with an unbuilt function of `kl`)
            if ev.st_touch.get() == s0 && ev.pr_touch.get() == p0 && (ev.kl.get() == 0 || !has_kl(&v)) {
                self.memo.borrow_mut().entry(k).or_default().push((arg.clone(), v.clone()));
            }
        }
        Ok(v)
    }
    pub fn domain(self: &Rc<Self>, ev: &Evaluator) -> R<Rc<SetV>> {
        let p = fn_parts(self.node);
        let sc = self.self_ctx();
        let mut sets: Vec<Rc<SetV>> = vec![];
        for b in p.bounds {
            let s = ev.eval_set(b.set.as_ref().unwrap(), &sc)?;
            // (only an application leaves the function as it is: for anything else TLC builds it,
            // which sorts a domain that is not sorted yet, or fails to)
            if s.as_made().is_some() {
                s.elems()?;
            }
            let cnt = if b.tuple.is_some() { 1 } else { b.names.as_ref().unwrap().len() };
            for _ in 0..cnt {
                sets.push(s.clone());
            }
        }
        Ok(if sets.len() == 1 { sets.pop().unwrap() } else { Rc::new(SetV::new(SetK::Cross(sets))) })
    }
    /// The refusal of TLC's conversion of this function to an enumerated one (FcnLambdaValue.toFcnRcd,
    /// which an equality or a membership in a set of functions asks for), which counts the domain and
    /// then enumerates it: Ok when the domain can be both.
    pub fn refusal(self: &Rc<Self>, ev: &Evaluator) -> R<()> {
        let d = self.domain(ev)?;
        d.counted()?;
        d.elems()?;
        Ok(())
    }
    /// The enumerated function, or the lazy function itself when its domain cannot be enumerated.
    pub fn force(self: &Rc<Self>, ev: &Evaluator) -> R<Value> {
        self.force_as(ev, true)
    }
    /// The value of the function where it is named: built, unless TLC passes it on lazily (`kl`).
    #[inline]
    pub fn named(self: &Rc<Self>, ev: &Evaluator) -> R<Value> {
        if self.kl {
            return Ok(Value::LazyFcn(self.clone()));
        }
        self.force(ev)
    }
    /// `force`; `sourced`: built by a value with a source (TLC's tuple, set or record, which turns an error
    /// into "unable to fingerprint"), which a function that is not `kl` always is (its constructor).
    pub fn force_as(self: &Rc<Self>, ev: &Evaluator, sourced: bool) -> R<Value> {
        if let Some(f) = self.forced.borrow().as_ref() {
            return Ok(f.clone());
        }
        let (s0, p0) = (ev.st_touch.get(), ev.pr_touch.get());
        let d = self.domain(ev)?;
        if !d.enumerable() || d.long_pass() {
            return Ok(Value::LazyFcn(self.clone())); // stays lazy: only application and EXCEPT are possible
        }
        d.counted()?;
        let dom = d.elems()?;
        let mut vals = Vec::with_capacity(dom.len());
        let mark = !self.is_rec() && (sourced || !self.kl);
        // (TLC builds a function in the mode it was made in: keep-lazy for one made so)
        let k0 = ev.kl.get();
        if self.kl {
            ev.kl.set(2);
        }
        for x in dom {
            let v = self.apply(ev, x, false).and_then(|v| match &v {
                Value::LazyFcn(f) => f.force(ev),
                _ => Ok(v),
            });
            // (TLC's error of a function value, as in `eval_fn_def`; a recursive function is not one)
            let v = if mark { v.map_err(in_fcn) } else { v };
            if v.is_err() {
                ev.kl.set(k0);
            }
            vals.push(v?);
        }
        ev.kl.set(k0);
        let f = make_fcn(dom, vals);
        if ev.st_touch.get() == s0 && ev.pr_touch.get() == p0 && ev.kl.get() == 0 {
            *self.forced.borrow_mut() = Some(f.clone());
        }
        Ok(f)
    }
}

/// Does `v` hold a function TLC has not built (`LazyFcn::kl`)?
pub fn has_kl(v: &Value) -> bool {
    match v {
        Value::LazyFcn(f) => f.kl,
        Value::Tuple(t) => t.e.iter().any(has_kl),
        Value::Record(r) => r.vals.iter().any(has_kl),
        Value::Fcn(f) => f.vals.iter().any(has_kl) || f.dom.iter().any(has_kl),
        Value::Set(s) => matches!(&s.k, SetK::Enum(es) if es.iter().any(has_kl)),
        _ => false,
    }
}

pub fn set_stack_limit(bytes: usize) {
    let x = 0u8;
    STACK_BASE.with(|c| c.set(&x as *const u8 as usize));
    STACK_LIMIT.with(|c| c.set(bytes));
}
// anabasis: a deadline or a limit of states stops the run from inside (`Host::cancelled`)
const CANCEL_EVERY: u32 = 4096;
thread_local! {
    /// How many more `cancel_point`s pass before the host is asked; 0: this thread's host never stops
    /// a run (`Host::has_cancel`).
    static CANCEL_LEFT: Cell<u32> = const { Cell::new(0) };
}
/// It is set from the host a model is loaded with: whoever gives a loaded model another host, one
/// that may stop the run, has to call this.
pub fn set_cancel_enabled(on: bool) {
    CANCEL_LEFT.with(|c| c.set(if on { CANCEL_EVERY } else { 0 }));
}
#[inline]
pub(crate) fn cancel_enabled() -> bool {
    CANCEL_LEFT.with(|c| c.get()) != 0
}
/// Called wherever an evaluation can go on for long: asks the host now and then whether to stop, and
/// fails with `host::CANCELLED` from then on if so.
#[inline]
pub(crate) fn cancel_point() -> R<()> {
    let left = CANCEL_LEFT.with(|c| c.get());
    if left > 1 {
        CANCEL_LEFT.with(|c| c.set(left - 1));
        return Ok(());
    }
    if left == 0 {
        return Ok(());
    }
    ask_cancelled()
}
#[cold]
#[inline(never)]
fn ask_cancelled() -> R<()> {
    if EV.with(|e| e.get()).is_some_and(|ev| ev.host.borrow().cancelled()) {
        return err("cancelled", crate::host::CANCELLED.into());
    }
    CANCEL_LEFT.with(|c| c.set(CANCEL_EVERY));
    Ok(())
}
#[cold]
#[inline(never)]
fn stack_overflow_err() -> R<()> {
    err("stack", "Stack overflow while evaluating the specification (recursion too deep). Re-run with a larger stack.".into())
}
#[inline]
pub fn check_stack() -> R<()> {
    // anabasis: a deadline stops the run with an error
    cancel_point()?;
    let x = 0u8;
    let here = &x as *const u8 as usize;
    let used = STACK_BASE.with(|c| c.get()).wrapping_sub(here);
    if used > STACK_LIMIT.with(|c| c.get()) {
        return stack_overflow_err();
    }
    Ok(())
}

/// `v` with every lazy filtered set in it enumerated; None when there is none.
fn settle_value(v: &Value) -> R<Option<Value>> {
    fn lazy(s: &SetV) -> bool {
        match &s.k {
            SetK::Filter(_) => true,
            SetK::Cup(a, b) | SetK::Cap(a, b) | SetK::Diff(a, b) | SetK::FcnSet(a, b) => lazy(a) || lazy(b),
            SetK::Subset(a) | SetK::Seq(a) | SetK::KSubset(_, a) => lazy(a),
            SetK::RecSet(_, ss) | SetK::Cross(ss) | SetK::Union(ss) => ss.iter().any(|x| lazy(x)),
            _ => false,
        }
    }
    fn all(vs: &[Value]) -> R<Option<Vec<Value>>> {
        let mut out: Option<Vec<Value>> = None;
        for (i, x) in vs.iter().enumerate() {
            if let Some(n) = settle_value(x)? {
                out.get_or_insert_with(|| vs.to_vec())[i] = n;
            }
        }
        Ok(out)
    }
    Ok(match v {
        Value::Set(s) if lazy(s) => {
            if !s.enumerable() {
                return Ok(None);
            }
            let es = s.elems()?;
            Some(SetV::of(all(es)?.unwrap_or_else(|| es.to_vec())))
        }
        Value::Set(s) => match &s.k {
            SetK::Enum(es) => all(es)?.map(SetV::of),
            _ => None,
        },
        Value::Tuple(t) => all(&t.e)?.map(|e| Value::Tuple(TupleV::rc(e))),
        Value::Record(r) => all(&r.vals)?.map(|e| Value::Record(Rc::new(RecordV::new(r.names.clone(), e)))),
        Value::Fcn(f) => all(&f.vals)?.map(|e| Value::Fcn(Rc::new(FcnV::new(f.dom.clone(), e)))),
        _ => None,
    })
}

fn captures_ctx(v: &Value) -> bool {
    fn set(s: &SetV) -> bool {
        match &s.k {
            SetK::Filter(_) => true,
            SetK::Cup(a, b) | SetK::Cap(a, b) | SetK::Diff(a, b) | SetK::FcnSet(a, b) => set(a) || set(b),
            SetK::Subset(a) | SetK::Seq(a) | SetK::KSubset(_, a) => set(a),
            SetK::RecSet(_, ss) | SetK::Cross(ss) | SetK::Union(ss) => ss.iter().any(|x| set(x)),
            _ => false,
        }
    }
    match v {
        Value::Closure(_) | Value::LazyFcn(_) | Value::DefRef(_) => true,
        Value::Set(s) => set(s),
        _ => false,
    }
}

/// Does `v` hold, at any depth, something that is evaluated later (a lazy filter, a function that is
/// not built, an operator)? What that will read is not counted when `v` is made, and its result stays
/// in `v`: one made from `T == TLCGet(1)` answers in every state with the register of the first.
fn delayed(v: &Value) -> bool {
    fn set(s: &SetV) -> bool {
        match &s.k {
            SetK::Filter(_) => true,
            SetK::Enum(es) | SetK::Raw(es) => es.iter().any(delayed),
            SetK::Cup(a, b) | SetK::Cap(a, b) | SetK::Diff(a, b) | SetK::FcnSet(a, b) => set(a) || set(b),
            SetK::Subset(a) | SetK::Seq(a) | SetK::KSubset(_, a) => set(a),
            SetK::RecSet(_, ss) | SetK::Cross(ss) | SetK::Union(ss) => ss.iter().any(|x| set(x)),
            SetK::Interval(..) | SetK::Inf(_) | SetK::Any => false,
        }
    }
    match v {
        Value::Closure(_) | Value::LazyFcn(_) | Value::DefRef(_) | Value::Thunk(_) => true,
        Value::Set(s) => set(s),
        Value::Tuple(t) => t.e.iter().any(delayed),
        Value::Record(r) => r.vals.iter().any(delayed),
        Value::Fcn(f) => f.dom.iter().any(delayed) || f.vals.iter().any(delayed),
        Value::Undef | Value::Bool(_) | Value::Int(_) | Value::Str(_) | Value::Model(_) => false,
    }
}

/// Action composition (\cdot) is off by default, as in TLC; `-cdot` or the Java property
/// `-Dtlc2.tool.impl.Tool.cdot=true` (Java shim) switches it on.
pub static CDOT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
// anabasis: the number of workers (`WORKERS` upstream) is per check: `intern::workers`
pub fn cdot_enabled() -> bool {
    CDOT.load(std::sync::atomic::Ordering::Relaxed)
}
/// The primes TLC draws the strides of its random orders from (RandomGenerator.primes): the 1341
/// primes from 1277011 to 1295953.
fn gen_primes() -> &'static [u32] {
    static PRIMES: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    PRIMES.get_or_init(|| (1277011u32..=1295953).filter(|&p| (2..).take_while(|d| d * d <= p).all(|d| p % d != 0)).collect())
}

/// `-generate`: TLC's random order of the indices `0..n` of a set (EnumerableValue.SubsetEnumerator),
/// a linear congruential generator of full period `m >= n` whose values from `n` on are skipped. The
/// order is not a uniformly random one, and statistics over generated behaviours depend on which it
/// is, so it is TLC's: `m` is the smallest number from max(n, 9) on that is neither a multiple of 4 nor
/// square-free, the multiplier is the product of its prime factors plus 1, the increment a random prime.
struct GenOrder {
    n: u64,
    m: u64,
    a: u64,
    c: u64,
    x: u64,
}
impl GenOrder {
    /// The modulus and the multiplier for `n` indices.
    fn modulus(n: usize) -> (u64, u64) {
        let mut m = n.max(9) as u64;
        loop {
            let (mut rest, mut rad, mut square_free) = (m, 1u64, true);
            let mut d = 2;
            while d * d <= rest {
                if rest % d == 0 {
                    rad *= d;
                    rest /= d;
                    while rest % d == 0 {
                        rest /= d;
                        square_free = false;
                    }
                }
                d += 1;
            }
            if m % 4 != 0 && !square_free {
                return (m, rad * rest + 1);
            }
            m += 1;
        }
    }
    fn new(ev: &Evaluator, n: usize) -> GenOrder {
        // (for a large set the search above costs more than the step that draws from it, and the
        // same sets come back at every step: TLC keeps them too, SubsetEnumerator.MULTIPLIERS)
        let (m, a) = match n < 1 << 12 {
            true => GenOrder::modulus(n),
            false => GEN_MODULUS.with(|t| {
                let mut t = t.borrow_mut();
                // (a size that depends on the state can take many values: the table starts again)
                if t.len() >= 1 << 10 && !t.contains_key(&n) {
                    t.clear();
                }
                *t.entry(n).or_insert_with(|| GenOrder::modulus(n))
            }),
        };
        let x = ev.gen_below(n.max(1)) as u64;
        GenOrder { n: n as u64, m, a, c: ev.gen_prime() as u64, x }
    }
    /// The next index; after `n` of them the order starts again.
    fn next(&mut self) -> usize {
        loop {
            self.x = ((self.a as u128 * self.x as u128 + self.c as u128) % self.m as u128) as u64;
            if self.x < self.n {
                return self.x as usize;
            }
        }
    }
}
/// `-generate`: the elements of a set by their index, for a `GenOrder` over them. A set that gives
/// an element by its position is not built to take one element of it (`SetV::by_index`: an interval,
/// a set of functions or of records, a product, a set of subsets). Of the others, subsets that are
/// made one at a time are all made here.
enum GenElems<'a> {
    At(ByIndex<'a>),
    Made(Vec<Value>),
}
impl<'a> GenElems<'a> {
    fn of(s: &'a SetV) -> R<GenElems<'a>> {
        // TLC counts the elements first (Enumerable.elements with Ordering.RANDOMIZED), and a set
        // of 2^31 elements or more ends the run there
        if s.enumerable() {
            s.counted()?;
        }
        if let Some(ix) = s.by_index() {
            return Ok(GenElems::At(ix));
        }
        Ok(match s.walk()? {
            Elems::Kept(es) => GenElems::At(ByIndex::Kept(es)),
            walked => {
                let mut v = vec![];
                walked.until(&mut |x| {
                    v.push(x.clone());
                    Ok(false)
                })?;
                GenElems::Made(v)
            }
        })
    }
    fn len(&self) -> usize {
        match self {
            GenElems::At(ix) => ix.len(),
            GenElems::Made(es) => es.len(),
        }
    }
    fn get(&self, i: usize) -> Value {
        match self {
            GenElems::At(ix) => ix.get(i),
            GenElems::Made(es) => es[i].clone(),
        }
    }
}
const NO_CDOT: &str = "The current version of TLC does not support action composition.  An incomplete implementation can be enabled via the tlc2.tool.impl.Tool.cdot=true java property.";

pub fn ev() -> &'static Evaluator {
    EV.with(|e| e.get()).expect("evaluator not initialised")
}
// anabasis: clear the thread-local evaluator before the per-run arena frees it
pub(crate) fn clear_ev() {
    EV.with(|e| e.set(None));
    set_cancel_enabled(false);
}

/// What a name stands for in `Evaluator::sany`: a level, the level of what an instance substitutes for a
/// declaration, or a LET operator with the names around its definition
#[derive(Clone)]
enum SanyB {
    Lv(i8),
    Decl(i8),
    Op(&'static DefNode, Rc<Vec<(Name, SanyB)>>),
}
type SanyMemo = HashMap<(usize, Vec<i8>), i8>;
fn sany_memo(memo: &mut SanyMemo, at: usize, key: &[i8], f: impl FnOnce(&mut SanyMemo) -> i8) -> i8 {
    let key = (at, key.to_vec());
    if let Some(v) = memo.get(&key) {
        return *v;
    }
    memo.insert(key.clone(), 0);
    let v = f(memo);
    memo.insert(key, v);
    v
}
enum Looked {
    Val(Value),
    LetLazy(Rc<Ctx>, Rc<Ctx>),
    LetOp(&'static DefNode, Rc<Ctx>),
    LetInst(&'static Def, Rc<Ctx>),
}

pub type Expansion = Option<(N, C)>;

/// Counters the checker exposes to TLCGet.
#[derive(Default)]
pub struct Stats {
    pub level: Cell<i64>,
    /// the level of the next state where that is not one more (set by the checks of temporal formulas)
    pub next_level: Cell<Option<i64>>,
    pub distinct: Cell<i64>,
    pub generated: Cell<i64>,
    pub queue: Cell<i64>,
    pub diameter: Cell<i64>,
    pub check_deadlock: Cell<bool>,
    pub stop_requested: Cell<bool>,
    pub active: Cell<bool>,
    /// simulation mode: (trace depth, number of traces asked for or -1, seed, aril, `-generate`)
    pub sim: Cell<Option<(i64, i64, i64, i64, bool)>>,
    /// simulation mode: number of the behaviour being generated
    pub traces: Cell<i64>,
}

#[derive(PartialEq, Eq, Hash, Clone)]
pub enum RegKey {
    Int(i64),
    Str(StrId),
}

/// What `Trace` reads: the states the search has found, by their number, each with the number of the
/// state it was first reached from (u32::MAX: an initial state). Kept only for a model that uses
/// `Trace` (`Checker::tlog`).
#[derive(Default)]
pub struct TraceLog {
    steps: RefCell<Vec<(u32, StateRef)>>,
}
impl TraceLog {
    pub fn push(&self, parent: u32, s: &StateRef) {
        self.steps.borrow_mut().push((parent, s.clone()));
    }
    pub fn len(&self) -> usize {
        self.steps.borrow().len()
    }
}

/// Which behaviour leads to the state the evaluator is in, for `Trace`.
#[derive(Default)]
pub enum TraceAt {
    /// nothing says (simulation, trace conformance): `Trace` is an error
    #[default]
    Unknown,
    /// an initial state: the behaviour is that state
    Init,
    /// The search is at state `id` of `log`, which is the state `here`. In any other state the evaluator
    /// is in a successor of it (under a prime, in a constraint or an invariant on a state just found):
    /// the behaviour is the one to `here`, then that state.
    At { log: Rc<TraceLog>, id: u32, here: StateRef },
    /// an ALIAS on a state of a counterexample: the records of the counterexample's states, and how
    /// many of them, from the first, are the behaviour
    Upto(Rc<Vec<Value>>, usize),
}

pub struct Evaluator {
    pub nvars: Cell<usize>,
    pub var_names: RefCell<Vec<Name>>,
    pub cur: RefCell<StateRef>,         // current state (unprimed variables)
    pub nxt: RefCell<Option<StateRef>>, // next state (primed variables); may be partial during enumeration
    pub init_mode: Cell<bool>,          // enumerating initial states: `cur` is partial and mutable
    /// initial states: how often a conjunct did not hold in a state with every variable assigned
    /// (TLC's coverage report counts these; `Checker::each_init` reads it)
    pub init_unsat: Cell<u64>,
    pub prime_depth: Cell<u32>,
    pub st_touch: Cell<u64>,
    /// A pair of complete states that stays as it is while a predicate on the step is evaluated (see
    /// `with_pair`): (id of `cur`, address of `nxt`, a number unique to this evaluation; 0 when none).
    pair: Cell<(u64, usize, u64)>,
    pair_seq: Cell<u64>,
    /// a number for each run of a compiled plan, in which its state does not change (`compile::FnMemo`);
    /// `plan_seq` the last one given. (Only in plans that have one: `Plans::fn_memo`.)
    pub plan_run: Cell<u64>,
    plan_seq: Cell<u64>,
    /// lazy filtered sets made so far whose predicate reads the state (see `settle`)
    pub lazy_made: Cell<u64>,
    /// the argument of the last `TLCDefer` evaluated, not yet run (simulate.rs)
    pub deferred: RefCell<Option<Value>>,
    pub pr_touch: Cell<u64>,
    pub call_depth: Cell<u32>,
    pub n_assigned: Cell<i64>, // number of target variables assigned during enumeration
    pub in_enabled: Cell<u32>,
    pub extra_generated: Cell<u64>, // intermediate states of action compositions (TLC counts them as generated)
    scratch: RefCell<Vec<(*const Decl, usize)>>, // ENABLED: primed variables of instantiated modules are existentially bound
    pub stats: Stats,
    pub registers: RefCell<HashMap<RegKey, Value>>,
    pub tlc_cache: RefCell<HashMap<(usize, String), Value>>,
    /// TLCCache: by occurrence, the level SANY gives the expression and whether it may have an effect
    pub tlc_cache_kind: RefCell<HashMap<usize, (i8, bool)>>,
    /// the sets of `x \in S` in the initial predicate that are the same wherever they are met
    /// (`init_set`), by occurrence; None for one that is not
    pub init_sets: RefCell<HashMap<usize, Option<Rc<SetV>>>>,
    /// the conjuncts (by address, `stepmemo::conjuncts` in no context) of the parts of the initial
    /// predicate found to hold in the state being enumerated, once every variable had a value
    /// (`InitEnum::walk`): what the invariants of that initial state need not evaluate again
    pub init_held: RefCell<Vec<usize>>,
    pub host: RefCell<crate::host::HostRef>,
    /// while set, `eval` records the chain of expressions being evaluated (for TLC's message 2103)
    pub tracing: Cell<bool>,
    pub trace_stack: RefCell<Vec<N>>,
    /// lazily built records for TLCGet("spec")
    pub spec_info: RefCell<Option<Box<dyn Fn() -> R<Value>>>>,
    /// what `Trace` is where the evaluator is now; whoever evaluates on a state of a behaviour sets it
    pub trace_at: RefCell<TraceAt>,
    /// a POSTCONDITION after a violation: the value of `CounterExample` (None: the empty graph)
    pub counterexample: RefCell<Option<Value>>,
    pub rng: Cell<u64>,
    /// `-generate` (simulate.rs): the choices of an action are tried in a random order, and the enumeration
    /// of its successors ends at the first one `gen_found` is set for (TLC: `nss.hasStates()`).
    pub gen: Cell<bool>,
    pub gen_found: Cell<bool>,
    /// TLC's keep-lazy evaluation, only while `Checker::kl_own` evaluates a step once more: 0 off, 1 on,
    /// 2 on and inside the function of an application (`fn_app_kl`), where a function constructor is
    /// not built (`LazyFcn::kl`).
    pub kl: Cell<u8>,
    pub(crate) at: Name,
    lambda: Name,
    enabled_mark: Name,
}

/// The index of the variable an expression names directly: a declared variable used outside any instance
/// environment (where a substitution could stand for it). None for everything else.
#[inline]
pub(crate) fn plain_var(e: N, ctx: &C) -> Option<i64> {
    if let E::App { args, r, .. } = &e.e {
        if let Res::Decl(d) = r.get() {
            if d.is_var && d.idx.get() >= 0 && args.is_empty() && ctx.as_ref().map_or(true, |c| !c.env && c.base.is_none()) {
                return Some(d.idx.get() as i64);
            }
        }
    }
    None
}

fn undefined_ident<T>(name: Name) -> R<T> {
    eval_err(format!("In evaluation, the identifier {} is either undefined or not an operator.", name))
}

impl Evaluator {
    pub fn create() -> &'static Evaluator {
        // anabasis: allocate in the per-run arena so in-process runs free the evaluator
        let e: &'static Evaluator = crate::arena::leak(Evaluator {
            nvars: Cell::new(0),
            var_names: RefCell::new(vec![]),
            cur: RefCell::new(StateData::blank(0)),
            nxt: RefCell::new(None),
            init_mode: Cell::new(false),
            init_unsat: Cell::new(0),
            prime_depth: Cell::new(0),
            st_touch: Cell::new(0),
            pair: Cell::new((0, 0, 0)),
            pair_seq: Cell::new(0),
            plan_run: Cell::new(0),
            plan_seq: Cell::new(0),
            lazy_made: Cell::new(0),
            deferred: RefCell::new(None),
            pr_touch: Cell::new(0),
            call_depth: Cell::new(0),
            n_assigned: Cell::new(0),
            in_enabled: Cell::new(0),
            extra_generated: Cell::new(0),
            scratch: RefCell::new(vec![]),
            stats: Stats::default(),
            registers: RefCell::new(HashMap::new()),
            tlc_cache: RefCell::new(HashMap::new()),
            tlc_cache_kind: RefCell::new(HashMap::new()),
            init_sets: RefCell::new(HashMap::new()),
            init_held: RefCell::new(vec![]),
            host: RefCell::new(Rc::new(crate::host::NullHost)),
            tracing: Cell::new(false),
            trace_stack: RefCell::new(Vec::new()),
            spec_info: RefCell::new(None),
            trace_at: RefCell::new(TraceAt::Unknown),
            counterexample: RefCell::new(None),
            rng: Cell::new(0x9E3779B97F4A7C15),
            gen: Cell::new(false),
            gen_found: Cell::new(false),
            kl: Cell::new(0),
            at: name("@"),
            lambda: name("LAMBDA"),
            enabled_mark: name("\u{0}enabled"),
        });
        EV.with(|c| c.set(Some(e)));
        e
    }

    pub fn set_tracing(&self, on: bool) {
        self.tracing.set(on);
    }
    pub fn fail<T>(&self, msg: String, n: N) -> R<T> {
        Err(Box::new(Fail::Tla(TlaError { msg, loc: Some(n.loc), module: n.module_str(), kind: "eval", in_fcn: false })))
    }
    /// Where an expression is, as the last line of the message of an error TLC's evaluator raises on it
    /// (Tool.java: `Assert.fail(... + "\n" + expr, ...)`). It is part of the message: AssertError
    /// compares it. The error of a module's operator has no such line.
    fn place(&self, n: N) -> String {
        crate::model::loc_str(&n.loc, &n.module_str().unwrap_or_default())
    }
    fn at_node<T>(&self, r: R<T>, n: N) -> R<T> {
        match r {
            Err(mut e) => {
                if let Fail::Tla(t) = &mut *e {
                    if t.loc.is_none() {
                        t.loc = Some(n.loc);
                        t.module = n.module_str();
                    }
                }
                Err(e)
            }
            ok => ok,
        }
    }

    /// Ready to evaluate from the top in a complete state: not enumerating initial states, under no
    /// prime, in no call, nothing assigned yet.
    #[inline]
    pub fn reset_top(&self) {
        self.init_mode.set(false);
        self.prime_depth.set(0);
        self.call_depth.set(0);
        self.n_assigned.set(0);
    }

    pub fn set_state(&self, cur: &StateRef, nxt: Option<&StateRef>) {
        // (the actions of a state are run one after the other on the same two buffers)
        let mut c = self.cur.borrow_mut();
        if !Rc::ptr_eq(&c, cur) {
            *c = cur.clone();
        }
        let mut x = self.nxt.borrow_mut();
        match (&*x, nxt) {
            (Some(a), Some(b)) if Rc::ptr_eq(a, b) => {}
            (None, None) => {}
            _ => *x = nxt.cloned(),
        }
    }

    /// A state as the record of its variables (TLC's RecordValue of a state).
    pub fn state_record(&self, s: &StateRef) -> Value {
        let names: Vec<StrId> = self.var_names.borrow().iter().map(|v| str_id(&name_str(*v))).collect();
        if names.is_empty() {
            return empty_tuple();
        }
        make_record(&names, s.snapshot(names.len()))
    }

    /// TLCExt!Trace (TLCExt.getTrace): the behaviour from an initial state to the state the evaluator
    /// is in, as a sequence of records. During the search that is the behaviour by which the state
    /// being expanded was first reached, followed by the state the evaluator is in when that is another
    /// one (see `TraceAt`).
    pub fn trace(&self) -> R<Value> {
        let at = self.trace_at.borrow();
        if let TraceAt::Upto(recs, n) = &*at {
            return Ok(Value::Tuple(TupleV::rc(recs[..*n].to_vec())));
        }
        let cur = self.cur.borrow().clone();
        let nv = self.nvars.get();
        if !cur.all_defined(nv) {
            // (TLC sorts the names as text)
            let mut missing: Vec<String> = self.var_names.borrow().iter().enumerate().filter(|(i, _)| cur.is_undef(*i)).map(|(_, v)| v.to_string()).collect();
            missing.sort();
            return eval_err(format!(
                "Attempted to apply the operator overridden by the Java method\npublic static tlc2.value.impl.TupleValue tlc2.module.TLCExt.getTrace(tlc2.tool.impl.Tool,tla2sany.semantic.ExprOrOpArgNode[],tlc2.util.Context,tlc2.tool.TLCState,tlc2.tool.TLCState,int,tlc2.tool.coverage.CostModel) throws java.io.IOException,\nbut it produced the following error:\nIn evaluating TLCExt!Trace, the state is not completely specified yet (variable{} {} undefined).",
                if missing.len() > 1 { "s" } else { "" },
                missing.join(", ")
            ));
        }
        let unknown = || eval_err("Trace is not available in this context.".into());
        let mut out: Vec<Value> = vec![];
        match &*at {
            TraceAt::Init => {}
            TraceAt::At { log, id, here } => {
                let steps = log.steps.borrow();
                let mut i = *id;
                loop {
                    let (parent, s) = match steps.get(i as usize) {
                        Some(x) => x,
                        None => return unknown(),
                    };
                    out.push(self.state_record(s));
                    if *parent == u32::MAX {
                        break;
                    }
                    i = *parent;
                }
                out.reverse();
                // (under a prime the state is a successor also when a step leads back to the same state)
                if Rc::ptr_eq(&cur, here) && self.prime_depth.get() == 0 {
                    return Ok(Value::Tuple(TupleV::rc(out)));
                }
            }
            _ => return unknown(),
        }
        out.push(self.state_record(&cur));
        Ok(Value::Tuple(TupleV::rc(out)))
    }
    #[inline]
    fn cur_id(&self) -> u64 {
        self.cur.borrow().id()
    }

    // ---------- context helpers ----------
    fn lookup(&self, ctx: &C, name: Name) -> R<Looked> {
        let mut head: Option<&Rc<Ctx>> = None;
        let mut c = ctx.as_ref();
        while let Some(n) = c {
            if n.let_head {
                head = Some(n);
            }
            if n.name == name {
                return Ok(match &n.val {
                    Bind::Val(v) => Looked::Val(v.clone()),
                    Bind::LetLazy { .. } => Looked::LetLazy(n.clone(), head.unwrap().clone()),
                    Bind::LetOp(d) => Looked::LetOp(d, head.unwrap().clone()),
                    Bind::LetInst(d) => Looked::LetInst(d, head.unwrap().clone()),
                });
            }
            c = n.next.as_ref();
        }
        eval_err(format!("Internal error: unbound local identifier {}", name))
    }
    /// The level of what the names in `n` stand for in `ctx` where that is delayed: 0, 1 (it reads the
    /// state) or 2 (the next state). `level_of` takes a local name for a constant, but an operator
    /// argument, a LET definition and the substitution of an instance are expressions, evaluated when the
    /// name is used and in the state the evaluator is in then. `seen`: the bindings already looked at.
    fn delayed_level(&self, n: N, ctx: &C, seen: &mut Vec<usize>) -> i8 {
        let mut l = 0;
        if let E::App { name, r, .. } = &n.e {
            match r.get() {
                Res::Local => l = self.binding_level(*name, ctx, seen),
                // inside an instance: a constant of the instantiated module, and the constants a definition
                // of that module reaches, stand for the expressions substituted for them
                Res::Decl(d) if !d.is_var => l = self.env_lookup(&base_of(ctx), d.name).map_or(0, |v| self.value_level(&v, seen)),
                Res::Def(d) => {
                    let base = base_of(ctx);
                    if base.is_some() {
                        let refs: Vec<Name> = crate::modules::decl_refs(d).borrow().iter().copied().collect();
                        for nm in refs {
                            l = l.max(self.env_lookup(&base, nm).map_or(0, |v| self.value_level(&v, seen)));
                        }
                    }
                }
                _ => {}
            }
        }
        crate::modules::for_children(n, &mut |c| {
            if l < 2 {
                l = l.max(self.delayed_level(c, ctx, seen));
            }
        });
        l
    }
    fn binding_level(&self, name: Name, ctx: &C, seen: &mut Vec<usize>) -> i8 {
        let mut head: Option<&Rc<Ctx>> = None;
        let mut c = ctx.as_ref();
        while let Some(x) = c {
            if x.let_head {
                head = Some(x);
            }
            if x.name == name {
                return match &x.val {
                    Bind::Val(v) => self.value_level(v, seen),
                    Bind::LetLazy { body, .. } => self.node_level(body, &head.cloned(), Rc::as_ptr(x) as usize, seen),
                    Bind::LetOp(d) => self.node_level(&d.body, &head.cloned(), Rc::as_ptr(x) as usize, seen),
                    Bind::LetInst(_) => 2,
                };
            }
            c = x.next.as_ref();
        }
        0 // bound inside the expression itself
    }
    fn value_level(&self, v: &Value, seen: &mut Vec<usize>) -> i8 {
        match v {
            Value::Thunk(lz) => self.node_level(lz.e, &lz.ctx, Rc::as_ptr(lz) as usize, seen),
            Value::Closure(c) => self.node_level(c.body, &c.ctx, Rc::as_ptr(c) as usize, seen),
            Value::LazyFcn(f) => self.node_level(f.node, &f.ctx, Rc::as_ptr(f) as usize, seen),
            Value::DefRef(d) if d.base.is_some() => 2,
            Value::DefRef(d) => crate::modules::def_level(d.def),
            _ => 0,
        }
    }
    /// The level of the delayed expression `n` in `ctx`, held by the binding or value at address `at`.
    fn node_level(&self, n: N, ctx: &C, at: usize, seen: &mut Vec<usize>) -> i8 {
        if seen.contains(&at) {
            return 0; // counted where it was first met (a recursive LET operator meets itself)
        }
        if seen.len() >= 256 {
            return 2;
        }
        seen.push(at);
        let l = crate::modules::level_of(n);
        if l < 2 {
            l.max(self.delayed_level(n, ctx, seen))
        } else {
            l
        }
    }
    /// The level SANY gives `n` in the module it is written in, which is what TLCCache is scoped by
    /// (TLC_NOTES 15): an operator's parameter and a constant are constant whatever they stand for, and
    /// an operator applied has the level its definition has with its parameters at the levels of the
    /// arguments, so an argument the definition does not use, or uses only where SANY does not count it
    /// (`a * b == TRUE` in TLC's Naturals), does not count. `ctx` is where `n` is evaluated: its LET
    /// definitions are looked up there.
    pub fn sany_level(&self, n: N, ctx: &C) -> i8 {
        self.sany(n, &mut Vec::new(), Some(ctx), &mut HashMap::new())
    }
    /// `env`: what names stand for inside a definition being looked into; `top`: the context the names
    /// that are not in `env` are bound in (None inside a definition of a module); `memo`: definitions by
    /// the levels of their arguments, also while they are being looked into (a recursive one meets itself).
    fn sany(&self, n: N, env: &mut Vec<(Name, SanyB)>, top: Option<&C>, memo: &mut SanyMemo) -> i8 {
        let mut l = 0;
        match &n.e {
            E::App { name, args, r, .. } => {
                let al: Vec<i8> = args.iter().map(|a| self.sany(a, env, top, memo)).collect();
                let all = al.iter().copied().max().unwrap_or(0);
                return match r.get() {
                    Res::Local => match env.iter().rev().find(|(x, b)| x == name && !matches!(b, SanyB::Decl(_))) {
                        Some((_, SanyB::Lv(v))) => all.max(*v),
                        Some((_, SanyB::Op(d, e))) => {
                            let (d, mut e) = (*d, (**e).clone());
                            e.extend(d.params.iter().zip(&al).map(|(p, v)| (p.name, SanyB::Lv(*v))));
                            sany_memo(memo, d as *const DefNode as usize, &al, |memo| self.sany(&d.body, &mut e, top, memo))
                        }
                        _ => match top.and_then(|c| self.lookup(c, *name).ok()) {
                            Some(Looked::LetLazy(node, head)) => match &node.val {
                                Bind::LetLazy { body, .. } => sany_memo(memo, Rc::as_ptr(&node) as usize, &[], |memo| self.sany(body, &mut Vec::new(), Some(&Some(head)), memo)),
                                _ => 0,
                            },
                            Some(Looked::LetOp(d, head)) => {
                                let mut e: Vec<(Name, SanyB)> = d.params.iter().zip(&al).map(|(p, v)| (p.name, SanyB::Lv(*v))).collect();
                                sany_memo(memo, d as *const DefNode as usize, &al, |memo| self.sany(&d.body, &mut e, Some(&Some(head)), memo))
                            }
                            Some(Looked::LetInst(..)) => crate::modules::level_of(n),
                            // a parameter, or a name bound inside the expression
                            _ => all,
                        },
                    },
                    Res::Decl(d) => all.max(match env.iter().rev().find(|(x, b)| *x == d.name && matches!(b, SanyB::Decl(_))) {
                        Some((_, SanyB::Decl(v))) => *v,
                        _ => d.is_var as i8,
                    }),
                    Res::Def(d) => {
                        let decls: Vec<(Name, SanyB)> = env.iter().filter(|(_, b)| matches!(b, SanyB::Decl(_))).cloned().collect();
                        self.sany_def(d, &al, decls, memo)
                    }
                    Res::None => all,
                };
            }
            E::Op(k, _) => match k {
                K::Prime | K::Unchanged | K::BoxAct | K::AngleAct | K::Cdot => return 2,
                K::Enabled => return 1,
                K::Always | K::Eventually | K::LeadsTo | K::Guarantee | K::Wf | K::Sf => return 3,
                _ => {}
            },
            E::TQuant { .. } => return 3,
            E::Let { defs, body } => {
                let k = env.len();
                for d in defs.iter() {
                    if let LetDef::Def(d) = d {
                        let b = if d.params.is_empty() { SanyB::Lv(self.sany(&d.body, env, top, memo)) } else { SanyB::Op(d, Rc::new(env.clone())) };
                        env.push((d.name, b));
                    }
                }
                l = self.sany(body, env, top, memo);
                env.truncate(k);
                return l;
            }
            _ => {}
        }
        // the names bound here are constant, and are not found in `env` or `top`
        crate::modules::for_children(n, &mut |c| l = l.max(self.sany(c, env, top, memo)));
        l
    }
    /// `sany` of `d` applied to arguments of levels `al`, inside an instance whose declarations stand
    /// for expressions of the levels in `decls`.
    fn sany_def(&self, d: &'static Def, al: &[i8], decls: Vec<(Name, SanyB)>, memo: &mut SanyMemo) -> i8 {
        if let Some(inst) = &d.inst {
            // the substitutions are written where the instance is, with its parameters
            let np = inst.nparams.min(al.len());
            let mut e = decls;
            e.extend(d.params[..np].iter().zip(al).map(|(p, v)| (p.name, SanyB::Lv(*v))));
            let inner: Vec<(Name, SanyB)> = inst.substs.iter().map(|s| (s.name, SanyB::Decl(self.sany(s.e, &mut e, None, memo)))).collect();
            return self.sany_def(inst.orig, &al[np..], inner, memo);
        }
        let Some(body) = d.body.get() else {
            // TLC's standard modules, whose definitions SANY reads from the stubs in
            // tla2sany/StandardModules: the arguments those do not use
            let skip: &[usize] = match (name_str(d.module).as_ref(), name_str(d.name).as_ref()) {
                ("Naturals", "*") => &[0, 1],
                ("TLC", "Print") => &[0],
                ("TLC", "Assert") | ("TLCExt", "AssertError" | "TLCCache") => &[1],
                ("TLC", "PrintT" | "TLCGet" | "TLCSet") => &[0, 1],
                ("TLCExt", "TLCGetOrDefault" | "TLCGetAndSet" | "ToTrace" | "TLCDefer" | "TLCFP" | "TLCEvalDefinition") => &[0, 1, 2, 3],
                ("Randomization", "RandomSetOfSubsets" | "TestRandomSetOfSubsets") => &[1],
                _ => &[],
            };
            return al.iter().enumerate().filter(|(i, _)| !skip.contains(i)).map(|(_, v)| *v).max().unwrap_or(0);
        };
        let mut key = al.to_vec();
        for (x, b) in &decls {
            if let SanyB::Decl(v) = b {
                key.extend(x.0.to_le_bytes().map(|b| b as i8));
                key.push(*v);
            }
        }
        let mut e = decls;
        e.extend(d.params.iter().zip(al).map(|(p, v)| (p.name, SanyB::Lv(*v))));
        sany_memo(memo, d as *const Def as usize, &key, |memo| self.sany(body, &mut e, None, memo))
    }
    /// The binding of a local name as a value (LET definitions become thunks / closures).
    /// The LET definition that a local name stands for, if it is one.
    pub fn let_def(&self, ctx: &C, name: Name) -> Option<&'static DefNode> {
        match self.lookup(ctx, name).ok()? {
            Looked::LetOp(d, _) => Some(d),
            Looked::LetLazy(node, _) => match &node.val {
                Bind::LetLazy { d, .. } => Some(*d),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn lookup_value(&self, ctx: &C, name: Name, n: Option<N>) -> R<Value> {
        Ok(match self.lookup(ctx, name)? {
            Looked::Val(v) => v,
            Looked::LetLazy(node, head) => match n {
                Some(n) => Lazy::new(n, ctx.clone()),
                None => match &node.val {
                    Bind::LetLazy { body, .. } => Lazy::new(body, Some(head)),
                    _ => unreachable!(),
                },
            },
            Looked::LetOp(d, head) => Value::Closure(Rc::new(Closure { params: &d.params, body: &d.body, ctx: Some(head), name: d.name })),
            Looked::LetInst(d, head) => Value::DefRef(Rc::new(DefRef { def: d, base: Some(head) })),
        })
    }
    pub fn env_lookup(&self, base: &C, name: Name) -> Option<Value> {
        let mut c = base.as_ref();
        while let Some(n) = c {
            if n.name == name {
                return match &n.val {
                    Bind::Val(v) => Some(v.clone()),
                    _ => None,
                };
            }
            c = n.next.as_ref();
        }
        None
    }
    pub fn bind_tuple(&self, names: &[Name], v: &Value, ctx: &C) -> R<C> {
        match v {
            Value::Tuple(t) if t.len() == names.len() => {
                let mut c = ctx.clone();
                for i in 0..names.len() {
                    c = cons(names[i], t[i].clone(), &c);
                }
                Ok(c)
            }
            _ => eval_err(format!(
                "Attempted to match the tuple pattern <<{}>> against the value {}",
                names.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(", "),
                fmt(v)
            )),
        }
    }

    /// Evaluate `f` on the step from the current state to the next state, both complete and unchanged for
    /// the duration (an action property or an action constraint on a generated step). Inside, a cell whose
    /// value read the next state is kept for the rest of this evaluation; without that, an argument such
    /// as `x'` passed down a chain of definitions is recomputed at every use, which is exponential in the
    /// depth of the chain (issue 31).
    pub fn with_pair<T>(&self, f: impl FnOnce() -> T) -> T {
        let seq = self.pair_seq.get() + 1;
        self.pair_seq.set(seq);
        let nxt = self.nxt.borrow().as_ref().map_or(0, |n| Rc::as_ptr(n) as usize);
        let old = self.pair.replace((self.cur_id(), nxt, seq));
        let r = f();
        self.pair.set(old);
        r
    }
    /// The mark of a cell computed from the frozen pair, when the evaluator is looking at exactly that
    /// pair now (not inside a prime, an ENABLED or a lazy set evaluated in other states); else 0.
    #[inline]
    fn pair_mark(&self) -> u64 {
        let (cur, nxt, seq) = self.pair.get();
        if seq == 0 || self.prime_depth.get() != 0 || self.init_mode.get() || self.cur_id() != cur {
            return 0;
        }
        match self.nxt.borrow().as_ref() {
            Some(n) if Rc::as_ptr(n) as usize == nxt => PAIR | seq,
            _ => 0,
        }
    }
    fn force_cell(&self, e: N, ctx: &C, v: &RefCell<Value>, st: &Cell<u64>, lazy: bool) -> R<Value> {
        let s = st.get();
        if s != 0 {
            if s == ANY {
                return Ok(v.borrow().clone());
            }
            if s & PAIR != 0 {
                if s == self.pair_mark() {
                    self.st_touch.set(self.st_touch.get() + 1);
                    self.pr_touch.set(self.pr_touch.get() + 1);
                    return Ok(v.borrow().clone());
                }
            } else if s == self.cur_id() && self.prime_depth.get() == 0 {
                self.st_touch.set(self.st_touch.get() + 1);
                return Ok(v.borrow().clone());
            }
        }
        let (s0, p0, id) = (self.st_touch.get(), self.pr_touch.get(), self.cur_id());
        // (while the initial states are enumerated, TLC evaluates such a value at every use: one with an
        // effect, as `PrintT` or `TLCSet`, or that reads a register or makes a random choice, is not kept)
        let fx = if self.init_mode.get() { effects() } else { 0 };
        let val = if lazy { self.eval_lazy(e, ctx)? } else { self.eval(e, ctx)? };
        if self.pr_touch.get() == p0 {
            if self.st_touch.get() == s0 {
                *v.borrow_mut() = val.clone();
                st.set(ANY);
            } else if self.prime_depth.get() == 0 && self.cur_id() == id && (!self.init_mode.get() || effects() == fx) {
                // (the state may be one being built, changed in place, as while the initial states are
                // enumerated: every change gives it a new id, so the value is kept until the next one)
                *v.borrow_mut() = val.clone();
                st.set(id);
            }
        } else {
            let m = self.pair_mark();
            if m != 0 {
                *v.borrow_mut() = val.clone();
                st.set(m);
            }
        }
        Ok(val)
    }
    #[inline]
    pub fn force(&self, lz: &Lazy) -> R<Value> {
        self.force_cell(lz.e, &lz.ctx, &lz.v, &lz.st, false)
    }
    pub fn force_lazy(&self, lz: &Lazy) -> R<Value> {
        self.force_cell(lz.e, &lz.ctx, &lz.v, &lz.st, true)
    }
    fn force_let(&self, node: &Rc<Ctx>, head: Rc<Ctx>, lazy: bool) -> R<Value> {
        match &node.val {
            Bind::LetLazy { body, v, st, d } => {
                let val = self.force_cell(body, &Some(head), v, st, lazy)?;
                // A closed constant (no state, no free local, no side effect) has one value: keep it on the
                // definition, so that later evaluations of the LET bind it directly.
                // (not a value of TLC's keep-lazy evaluation, `kl`, which is made once more only to see an error)
                if st.get() == ANY && node.base.is_none() && !node.env && d.cval.borrow().is_none() && crate::modules::let_closed(d) && self.kl.get() == 0 {
                    if !captures_ctx(&val) {
                        *d.cval.borrow_mut() = Some(val.clone());
                    } else if let Value::Set(fs) = &val {
                        // a small filtered set: keep its elements rather than the lazy filter (which holds the context)
                        if let SetK::Filter(f) = &fs.k {
                            if f.s.enumerable() && !f.s.long_pass() && matches!(f.s.size(), Ok(n) if n <= 1024) {
                                if let Ok(e) = fs.elems() {
                                    *d.cval.borrow_mut() = Some(SetV::of(e.to_vec()));
                                }
                            }
                        }
                    }
                }
                // A value that captures its context (lazy set, closure, lazy function) must not be cached in a
                // cell of that very context: the reference cycle would never be freed.
                if captures_ctx(&val) && st.get() != 0 {
                    st.set(0);
                    *v.borrow_mut() = Value::Undef;
                }
                Ok(val)
            }
            _ => unreachable!(),
        }
    }

    /// Turn an argument expression into a thunk / value / operator.
    pub fn mk_arg(&self, n: N, ctx: &C) -> R<Value> {
        match &n.e {
            E::Num(v) => return Ok(Value::Int(*v)),
            E::Str(..) => return self.eval(n, ctx),
            E::Bool(b) => return Ok(Value::Bool(*b)),
            E::Lambda { params, body } => return Ok(Value::Closure(Rc::new(Closure { params, body, ctx: ctx.clone(), name: self.lambda }))),
            E::Dot { e, field } => {
                // m.f where m is a local name bound to a record that has the field: the value is at hand,
                // no thunk is needed (anything else, including a missing field, stays delayed)
                if let E::App { name, args, r, .. } = &e.e {
                    if args.is_empty() && matches!(r.get(), Res::Local) {
                        let mut c = ctx.as_ref();
                        while let Some(node) = c {
                            if node.name == *name {
                                if let Bind::Val(Value::Record(rec)) = &node.val {
                                    if let Some(v) = rec.get(*field) {
                                        return Ok(v.clone());
                                    }
                                }
                                break;
                            }
                            c = node.next.as_ref();
                        }
                    }
                }
            }
            E::App { name, args, r, .. } if args.is_empty() => match r.get() {
                Res::Local => return self.lookup_value(ctx, *name, Some(n)),
                Res::Def(d) => {
                    let d = d.resolved();
                    if !d.params.is_empty() {
                        return Ok(Value::DefRef(Rc::new(DefRef { def: d, base: base_of(ctx) })));
                    }
                }
                Res::Decl(d) if !d.is_var => {
                    let base = base_of(ctx);
                    if base.is_some() {
                        if let Some(b) = self.env_lookup(&base, *name) {
                            return Ok(b);
                        }
                    }
                    if let Some(s) = d.subst.get() {
                        return Ok(if !s.params.is_empty() { Value::DefRef(Rc::new(DefRef { def: s, base: None })) } else { Lazy::new(n, ctx.clone()) });
                    }
                    if let Some(v) = d.value.borrow().as_ref() {
                        return Ok(v.clone());
                    }
                }
                _ => {}
            },
            _ => {}
        }
        Ok(Lazy::new(n, ctx.clone()))
    }
    fn mk_args(&self, args: &'static [Node], ctx: &C) -> R<Vec<Value>> {
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            out.push(self.mk_arg(a, ctx)?);
        }
        Ok(out)
    }

    #[inline]
    pub fn unthunk(&self, t: &Value) -> R<Value> {
        match t {
            Value::Thunk(lz) => {
                let v = self.force(lz)?;
                match &v {
                    Value::LazyFcn(f) => f.named(self),
                    _ => Ok(v),
                }
            }
            v => Ok(v.clone()),
        }
    }

    pub(crate) fn build_env(&self, def: &'static Def, thunks: &[Value], caller_base: &C) -> C {
        let inst = def.inst.as_ref().unwrap();
        // (`kl` keeps what it forces out of the substitutions kept here)
        if inst.nparams == 0 && caller_base.is_none() && self.kl.get() == 0 {
            if let Some(c) = inst.env_cache.borrow().as_ref() {
                return c.clone();
            }
        }
        let mut pc = caller_base.clone();
        for i in 0..inst.nparams {
            pc = cons(def.params[i].name, thunks[i].clone(), &pc);
        }
        let mut head: C = None;
        for s in inst.substs.iter() {
            // substitution expressions that fail to resolve surface when they are forced
            let v = self.mk_arg(s.e, &pc).unwrap_or_else(|_| Lazy::new(s.e, pc.clone()));
            head = Some(Rc::new(Ctx { name: s.name, val: Bind::Val(v), next: head, base: None, env: true, let_head: false }));
        }
        if inst.nparams == 0 && caller_base.is_none() && self.kl.get() == 0 {
            *inst.env_cache.borrow_mut() = Some(head.clone());
        }
        head
    }

    /// Expand a definition application into (body, context) without evaluating it.
    pub fn expand_def(&self, def: &'static Def, thunks: &[Value], base: &C) -> R<Expansion> {
        self.expand_def_via(def, thunks, base, false)
    }
    fn expand_def_via(&self, def: &'static Def, thunks: &[Value], base: &C, via_instance: bool) -> R<Expansion> {
        // A config override (Op <- Other) replaces references to Op itself; an instantiated copy (I!Op) keeps the
        // original body, as in TLC where the override is attached to the definition node, not to its body.
        let def = match def.over.get() {
            Some(o) if !(via_instance && o.builtin.get().is_none()) => o,
            _ => def,
        };
        if def.builtin.get().is_some() {
            return Ok(None);
        }
        if let Some(inst) = &def.inst {
            if thunks.len() < inst.nparams {
                return eval_err(format!("The operator {} expects {} arguments but was given {}.", def.name, def.params.len(), thunks.len()));
            }
            let env = self.build_env(def, thunks, base);
            return self.expand_def_via(inst.orig, &thunks[inst.nparams..], &env, true);
        }
        let ps = &def.params;
        if ps.len() != thunks.len() {
            return eval_err(format!("The operator {} expects {} arguments but was given {}.", def.name, ps.len(), thunks.len()));
        }
        let mut c = base.clone();
        for i in 0..ps.len() {
            c = cons(ps[i].name, thunks[i].clone(), &c);
        }
        Ok(Some((def.body.get().unwrap(), c)))
    }

    /// Expand an `app` node one step: the body/context it denotes, or None if it is a plain value or builtin.
    pub fn expand_app(&self, n: N, ctx: &C) -> R<Expansion> {
        check_stack()?;
        let (name, args, r) = match &n.e {
            E::App { name, args, r, .. } => (*name, args, r.get()),
            _ => return Ok(None),
        };
        let mut res: Expansion = None;
        match r {
            Res::Local => match self.lookup(ctx, name)? {
                Looked::Val(Value::Thunk(lz)) => res = Some((lz.e, lz.ctx.clone())),
                Looked::Val(b @ (Value::Closure(_) | Value::DefRef(_))) => res = self.expand_op(&b, &self.mk_args(args, ctx)?)?,
                Looked::Val(_) => {}
                Looked::LetLazy(node, head) => {
                    if let Bind::LetLazy { body, .. } = &node.val {
                        res = Some((body, Some(head)));
                    }
                }
                Looked::LetOp(d, head) => {
                    let b = Value::Closure(Rc::new(Closure { params: &d.params, body: &d.body, ctx: Some(head), name: d.name }));
                    res = self.expand_op(&b, &self.mk_args(args, ctx)?)?;
                }
                Looked::LetInst(d, head) => {
                    let b = Value::DefRef(Rc::new(DefRef { def: d, base: Some(head) }));
                    res = self.expand_op(&b, &self.mk_args(args, ctx)?)?;
                }
            },
            Res::Def(d) => {
                let dd = d.over.get().unwrap_or(d);
                if dd.builtin.get().is_some() {
                    // a builtin operator has no body to expand: do not build thunks for its arguments
                    return Ok(None);
                }
                if dd.inst.is_none() && dd.params.len() == args.len() {
                    // bind the parameters directly, without an intermediate argument vector
                    let mut c = base_of(ctx);
                    for (p, a) in dd.params.iter().zip(args.iter()) {
                        c = cons(p.name, self.mk_arg(a, ctx)?, &c);
                    }
                    res = Some((dd.body.get().unwrap(), c));
                } else {
                    res = self.expand_def(d, &self.mk_args(args, ctx)?, &base_of(ctx))?;
                }
            }
            Res::Decl(d) => {
                let base = base_of(ctx);
                let b = if base.is_some() { self.env_lookup(&base, name) } else { None };
                match b {
                    Some(Value::Thunk(lz)) => res = Some((lz.e, lz.ctx.clone())),
                    Some(b @ (Value::Closure(_) | Value::DefRef(_))) => res = self.expand_op(&b, &self.mk_args(args, ctx)?)?,
                    Some(_) => {}
                    None => {
                        if !d.is_var {
                            if let Some(s) = d.subst.get() {
                                res = self.expand_def(s, &self.mk_args(args, ctx)?, &None)?;
                            }
                        }
                    }
                }
            }
            Res::None => return self.fail(format!("Internal error: unresolved identifier {}", name), n),
        }
        Ok(res)
    }

    pub fn expand_op(&self, op: &Value, thunks: &[Value]) -> R<Expansion> {
        match op {
            Value::DefRef(d) => self.expand_def(d.def, thunks, &d.base),
            Value::Closure(c) => {
                if c.params.len() != thunks.len() {
                    return eval_err(format!("The operator {} expects {} arguments but was given {}.", c.name, c.params.len(), thunks.len()));
                }
                let mut ctx = c.ctx.clone();
                for i in 0..c.params.len() {
                    ctx = cons(c.params[i].name, thunks[i].clone(), &ctx);
                }
                Ok(Some((c.body, ctx)))
            }
            _ => Ok(None),
        }
    }

    pub fn call_builtin(&self, bi: &'static Builtin, args: &[Value]) -> R<Value> {
        match &bi.f {
            BFn::Native(f) => f(self, args),
            BFn::Const(v) => Ok(v.clone()),
            BFn::Table(rows, nm) => {
                'rows: for (ra, rv) in rows.borrow().iter() {
                    for (i, x) in ra.iter().enumerate() {
                        if !val_eq(x, &args[i])? {
                            continue 'rows;
                        }
                    }
                    return Ok(rv.clone());
                }
                eval_err(format!(
                    "Attempted to apply the operator {} to arguments ({}) for which the configuration file gives no value.",
                    nm,
                    args.iter().map(fmt).collect::<Vec<_>>().join(", ")
                ))
            }
        }
    }

    pub fn apply_op(&self, op: &Value, args: &[Value]) -> R<Value> {
        match op {
            Value::DefRef(dr) => {
                let d = dr.def.resolved();
                if let Some(bi) = d.builtin.get() {
                    if bi.lazy {
                        return self.call_builtin(bi, args);
                    }
                    let mut a = Vec::with_capacity(args.len());
                    for x in args {
                        a.push(self.unthunk(x)?);
                    }
                    return self.call_builtin(bi, &a);
                }
            }
            Value::Closure(_) => {}
            _ => return eval_err(format!("Attempted to apply a non-operator value {} as an operator.", fmt(op))),
        }
        match self.expand_op(op, args)? {
            Some((body, ctx)) => {
                check_stack()?;
                self.eval(body, &ctx)
            }
            None => {
                // instance of a builtin operator (e.g. LET T == INSTANCE TLC IN T!PrintT(x))
                let mut d = match op {
                    Value::DefRef(dr) => dr.def.resolved(),
                    _ => unreachable!(),
                };
                let mut args = args;
                while let Some(inst) = &d.inst {
                    args = &args[inst.nparams.min(args.len())..];
                    d = inst.orig.resolved();
                }
                let bi = d.builtin.get().unwrap();
                if bi.lazy {
                    return self.call_builtin(bi, args);
                }
                let mut a = Vec::with_capacity(args.len());
                for (i, x) in args.iter().enumerate() {
                    a.push(if bi.ops & (1 << i) != 0 { x.clone() } else { self.unthunk(x)? });
                }
                self.call_builtin(bi, &a)
            }
        }
    }

    /// The body of operator `def` (of a module, outside any instance) with its parameters bound to
    /// `args` as they are (values, thunks of the arguments, operators), as `apply_def` evaluates it.
    /// A native override gives an input it does not handle to the definition through this.
    pub(crate) fn apply_body(&self, def: &'static Def, args: &[Value]) -> R<Value> {
        let mut c: C = None;
        for (p, a) in def.params.iter().zip(args) {
            c = cons(p.name, a.clone(), &c);
        }
        let cd = self.call_depth.get() + 1;
        self.call_depth.set(cd);
        let r = check_stack().and_then(|_| self.eval(def.body.get().unwrap(), &c));
        self.call_depth.set(cd - 1);
        r
    }

    fn apply_def(&self, def: &'static Def, n: N, args: &'static [Node], ctx: &C) -> R<Value> {
        let def = def.resolved();
        if let Some(bi) = def.builtin.get() {
            // (an operator computed natively where TLC evaluates its definition is a call, as in
            // the definition's path below: `community::or_definition`)
            if bi.lazy && self.call_depth.get() >= 6000 && crate::community::from_definition(def) {
                let msg = format!("Evaluation of {} exceeded the maximum recursion depth; the definition is probably non-terminating.", def.name);
                return Err(Box::new(Fail::Tla(TlaError { msg, loc: Some(n.loc), module: n.module_str(), kind: "deep", in_fcn: false })));
            }
            let na = args.len();
            if bi.arith != 0 && na == 2 {
                // integer arithmetic and comparison without the argument buffer and the indirect call
                let x = self.eval(&args[0], ctx)?;
                let y = self.eval(&args[1], ctx)?;
                if let (Value::Int(a), Value::Int(b)) = (&x, &y) {
                    let (a, b) = (*a, *b);
                    match bi.arith {
                        1 | 2 => {
                            let r = if bi.arith == 1 { a.checked_add(b) } else { a.checked_sub(b) };
                            if let Some(r) = r {
                                if (-2147483648..=2147483647).contains(&r) {
                                    return Ok(Value::Int(r));
                                }
                            }
                        }
                        3 => return Ok(Value::Bool(a < b)),
                        4 => return Ok(Value::Bool(a > b)),
                        5 => return Ok(Value::Bool(a <= b)),
                        _ => return Ok(Value::Bool(a >= b)),
                    }
                }
                return self.call_builtin(bi, &[x, y]);
            }
            let mut buf: [Value; 3] = [Value::Undef, Value::Undef, Value::Undef];
            let mut big: Vec<Value>;
            let slots: &mut [Value] = if na <= 3 {
                &mut buf[..na]
            } else {
                big = vec![Value::Undef; na];
                &mut big[..]
            };
            if bi.lazy {
                for i in 0..na {
                    slots[i] = if bi.raw { Lazy::new(&args[i], ctx.clone()) } else { self.mk_arg(&args[i], ctx)? };
                }
            } else if bi.ops != 0 {
                for i in 0..na {
                    slots[i] = if bi.ops & (1 << i) != 0 { self.mk_arg(&args[i], ctx)? } else { self.eval(&args[i], ctx)? };
                }
            } else {
                for i in 0..na {
                    slots[i] = self.eval(&args[i], ctx)?;
                }
            }
            return self.call_builtin(bi, slots);
        }
        let base = base_of(ctx);
        if def.params.is_empty() && def.inst.is_none() {
            let body = def.body.get().unwrap();
            if base.is_none() {
                if let Some(v) = def.cache.borrow().as_ref() {
                    return Ok(v.clone());
                }
                check_stack()?;
                let (s0, p0) = (self.st_touch.get(), self.pr_touch.get());
                // (the strings a constant definition makes have their place in TLC's order: `intern::arm_late`)
                let _in_const = (late_waits() && crate::modules::def_level(def) == 0).then(InConst::enter);
                let v = self.eval(body, &None)?;
                // (only a definition TLC takes for a constant is one, `def_constant`: reads that a delayed
                // value will make later are not counted yet)
                // (nor what a worker evaluates while the state goes back to the sequential search: it may hold
                // a string id private to the worker, `intern::slow_id`)
                if self.st_touch.get() == s0 && self.pr_touch.get() == p0 && crate::modules::def_constant(def) && self.kl.get() == 0 && !impure_pending() {
                    *def.cache.borrow_mut() = Some(v.clone());
                }
                return Ok(v);
            }
            check_stack()?;
            return self.eval(body, &base);
        }
        let expanded = if def.inst.is_none() {
            // common case: bind the parameters directly, without an intermediate argument vector
            let ps = &def.params;
            if ps.len() != args.len() {
                return eval_err(format!("The operator {} expects {} arguments but was given {}.", def.name, ps.len(), args.len()));
            }
            let mut c = base;
            for i in 0..ps.len() {
                c = cons(ps[i].name, self.mk_arg(&args[i], ctx)?, &c);
            }
            Some((def.body.get().unwrap(), c))
        } else {
            let thunks = self.mk_args(args, ctx)?;
            self.expand_def(def, &thunks, &base)?
        };
        let (body, c) = match expanded {
            Some(x) => x,
            None => {
                // instance of a builtin operator
                let mut d = def;
                while let Some(inst) = &d.inst {
                    d = inst.orig;
                }
                return self.apply_def(d, n, args, ctx);
            }
        };
        let cd = self.call_depth.get() + 1;
        self.call_depth.set(cd);
        // (the depth is that of the caller again after an error too: AssertError and the like catch
        // one and go on)
        let r = if cd > 6000 {
            // (kind "deep": where TLC's stack overflows, `Checker::failed`)
            let msg = format!("Evaluation of {} exceeded the maximum recursion depth; the definition is probably non-terminating.", def.name);
            Err(Box::new(Fail::Tla(TlaError { msg, loc: Some(n.loc), module: n.module_str(), kind: "deep", in_fcn: false })))
        } else if cd & 63 == 0 {
            check_stack().and_then(|_| self.eval(body, &c))
        } else {
            self.eval(body, &c)
        };
        self.call_depth.set(cd - 1);
        r
    }

    #[inline]
    pub fn eval_app(&self, n: N, ctx: &C) -> R<Value> {
        let (name, args, r) = match &n.e {
            E::App { name, args, r, .. } => (*name, &args[..], r.get()),
            _ => unreachable!(),
        };
        match r {
            Res::Local => {
                let b = match self.lookup(ctx, name)? {
                    Looked::Val(v) => v,
                    Looked::LetLazy(node, head) => return self.force_let(&node, head, false),
                    Looked::LetOp(d, head) => {
                        if args.is_empty() && !d.params.is_empty() {
                            return Ok(Value::Closure(Rc::new(Closure { params: &d.params, body: &d.body, ctx: Some(head), name: d.name })));
                        }
                        if d.params.len() != args.len() {
                            return eval_err(format!("The operator {} expects {} arguments but was given {}.", d.name, d.params.len(), args.len()));
                        }
                        let mut c: C = Some(head);
                        for i in 0..args.len() {
                            c = cons(d.params[i].name, self.mk_arg(&args[i], ctx)?, &c);
                        }
                        check_stack()?;
                        return self.eval(&d.body, &c);
                    }
                    Looked::LetInst(d, head) => Value::DefRef(Rc::new(DefRef { def: d, base: Some(head) })),
                };
                match &b {
                    Value::Thunk(lz) => self.force(lz),
                    Value::Closure(c) => {
                        if args.is_empty() && !c.params.is_empty() {
                            return Ok(b);
                        }
                        self.apply_op(&b, &self.mk_args(args, ctx)?)
                    }
                    Value::DefRef(d) => {
                        if args.is_empty() && !d.def.resolved().params.is_empty() {
                            return Ok(b);
                        }
                        self.apply_op(&b, &self.mk_args(args, ctx)?)
                    }
                    _ => Ok(b),
                }
            }
            Res::Def(d) => self.apply_def(d, n, args, ctx),
            Res::Decl(d) => {
                if let Some(c) = ctx {
                    if c.env || c.base.is_some() {
                        let base = base_of(ctx);
                        if let Some(b) = self.env_lookup(&base, name) {
                            if self.in_enabled.get() > 0 && self.prime_depth.get() > 0 && d.is_var {
                                let idx = self.as_var(n, ctx)?;
                                if idx >= 0 {
                                    let v = self.cur.borrow().get(idx as usize);
                                    self.pr_touch.set(self.pr_touch.get() + 1);
                                    if matches!(v, Value::Undef) {
                                        return self.at_node(undefined_ident(d.name), n);
                                    }
                                    return Ok(v);
                                }
                            }
                            return match &b {
                                Value::Thunk(lz) => self.force(lz),
                                Value::Closure(_) | Value::DefRef(_) => self.apply_op(&b, &self.mk_args(args, ctx)?),
                                _ => Ok(b),
                            };
                        }
                    }
                }
                if d.is_var {
                    let idx = d.idx.get();
                    let v = if idx >= 0 { self.cur.borrow().get(idx as usize) } else { Value::Undef };
                    if self.prime_depth.get() > 0 {
                        self.pr_touch.set(self.pr_touch.get() + 1);
                    } else {
                        self.st_touch.set(self.st_touch.get() + 1);
                    }
                    if matches!(v, Value::Undef) {
                        return self.at_node(undefined_ident(d.name), n);
                    }
                    return Ok(v);
                }
                // constant
                if let Some(s) = d.subst.get() {
                    if s.params.is_empty() && args.is_empty() {
                        return self.apply_def(s, n, args, &None);
                    }
                    return match self.expand_def(s, &self.mk_args(args, ctx)?, &None)? {
                        None => self.apply_def(s, n, args, ctx),
                        Some((b, c)) => self.eval(b, &c),
                    };
                }
                if let Some(v) = d.value.borrow().as_ref() {
                    return Ok(v.clone());
                }
                self.fail(format!("The constant parameter {} is not assigned a value by the configuration file.", d.name), n)
            }
            Res::None => self.fail(format!("Internal error: unresolved identifier {}", name), n),
        }
    }

    // ---------- evaluation ----------
    #[inline]
    pub fn eval_bool(&self, n: N, ctx: &C) -> R<bool> {
        match self.eval(n, ctx)? {
            Value::Bool(b) => Ok(b),
            v => self.fail(format!("Attempted to evaluate an expression as a boolean, but it was the non-boolean value:\n{}", fmt(&v)), n),
        }
    }
    /// A new number in `plan_run` while the guard lives, and the one before back after it: a plan run
    /// inside another one (through the tree-walker), in another state, leaves the outer one's values be.
    pub fn plan_scope(&self) -> PlanRun<'_> {
        self.plan_seq.set(self.plan_seq.get() + 1);
        PlanRun(self, self.plan_run.replace(self.plan_seq.get()))
    }
    /// `eval_set` of the set of an `x \in S` that assigns `x` while the initial states are enumerated:
    /// a set that is the same wherever it is met (`modules::closed`) is evaluated once, so that it is not
    /// built again for every value of the variables enumerated before it, and the states made from it
    /// share its elements, which the search then interns once (`hashcons`).
    /// (Not inside an instance, where a constant stands for what the instance substitutes for it, and
    /// not a set whose evaluation read a register after all or left something to evaluate later, as
    /// for `member_set`.)
    fn init_set(&self, n: N, ctx: &C) -> R<Rc<SetV>> {
        if !self.init_mode.get() || base_of(ctx).is_some() {
            return self.eval_set(n, ctx);
        }
        let key = n as *const Node as usize;
        if let Some(c) = self.init_sets.borrow().get(&key) {
            if let Some(s) = c {
                return Ok(s.clone());
            }
        }
        let (s0, p0) = (self.st_touch.get(), self.pr_touch.get());
        let s = self.eval_set(n, ctx)?;
        let mut m = self.init_sets.borrow_mut();
        if !m.contains_key(&key) {
            let same = crate::modules::closed(n) && self.st_touch.get() == s0 && self.pr_touch.get() == p0 && !delayed(&Value::Set(s.clone()));
            m.insert(key, same.then(|| s.clone()));
        }
        Ok(s)
    }
    /// `eval_set` of the set on the right of `\in`: a closed constant (`modules::closed`) is evaluated
    /// once and kept on its node, so that a type invariant does not build its sets again in every
    /// state. Kept only when it is what evaluating again would give: outside an instance (where a
    /// constant stands for what the instance substitutes for it), when the evaluation read no state
    /// after all (a definition of constant level may read a register), and not a set with something
    /// in it that is evaluated later (`delayed`: its reads are still to come) nor one of the
    /// keep-lazy evaluation. An error is not kept: it is raised again where it is met.
    pub(crate) fn member_set(&self, n: N, ctx: &C) -> R<Rc<SetV>> {
        if !crate::modules::closed(n) || base_of(ctx).is_some() {
            return self.eval_set(n, ctx);
        }
        if let Some(s) = n.kept.get() {
            return Ok(s.clone());
        }
        let (s0, p0) = (self.st_touch.get(), self.pr_touch.get());
        let s = self.eval_set(n, ctx)?;
        if n.closed.get() == 1 {
            if self.st_touch.get() == s0 && self.pr_touch.get() == p0 && self.kl.get() == 0 && !delayed(&Value::Set(s.clone())) {
                let _ = n.kept.set(s.clone());
            } else {
                n.closed.set(2);
            }
        }
        Ok(s)
    }
    pub fn eval_set(&self, n: N, ctx: &C) -> R<Rc<SetV>> {
        match self.eval(n, ctx)? {
            Value::Set(s) => Ok(s),
            v => self.fail(format!("Attempted to use the non-set value:\n{}\nas a set.", fmt(&v)), n),
        }
    }
    fn elems_at<'a>(&self, s: &'a SetV, n: N) -> R<&'a [Value]> {
        self.at_node(s.elems(), n)
    }

    /// Iterate over all bindings of a list of bounds; f returns true to stop. Returns true if stopped.
    pub fn for_bindings(&self, bounds: &'static [Bound], ctx: &C, f: &mut dyn FnMut(&C) -> R<bool>) -> R<bool> {
        self.bindings(bounds, ctx, false, f)
    }
    /// As `for_bindings`, for a caller that keeps nothing per binding: a set too large to keep is not
    /// built, its elements are made one at a time (`SetV::walk`).
    fn walk_bindings(&self, bounds: &'static [Bound], ctx: &C, f: &mut dyn FnMut(&C) -> R<bool>) -> R<bool> {
        self.bindings(bounds, ctx, true, f)
    }
    fn bindings(&self, bounds: &'static [Bound], ctx: &C, walk: bool, f: &mut dyn FnMut(&C) -> R<bool>) -> R<bool> {
        #[inline(always)]
        fn elems(s: &SetV, walk: bool) -> R<Elems<'_>> {
            if walk { s.walk() } else { Ok(Elems::Kept(s.elems()?)) }
        }
        if bounds.len() == 1 {
            let b = &bounds[0];
            let set = match &b.set {
                Some(s) => s,
                None => return eval_err("TLC cannot handle unbounded quantification.".into()),
            };
            let s = self.eval_set(set, ctx)?;
            if let (SetK::Interval(lo, hi), Some(names)) = (&s.k, &b.names) {
                if names.len() == 1 {
                    // an integer interval is walked without materializing its elements
                    let nm = names[0];
                    if !walk {
                        // (kept by the caller: TLC's error for 2^31 integers or more)
                        self.at_node(s.counted(), set)?;
                    }
                    for i in *lo..=*hi {
                        if f(&cons(nm, Value::Int(i), ctx))? {
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
            }
            let es = match elems(&s, walk) {
                Ok(Elems::Kept(es)) => es,
                // (an error, or subsets that are made: one name or one tuple here, several names below)
                r => match (self.at_node(r, set)?, &b.tuple, &b.names) {
                    (made, Some(t), _) => return made.until(&mut |x| f(&self.bind_tuple(t, x, ctx)?)),
                    (made, None, Some(names)) if names.len() == 1 => return made.until(&mut |x| f(&cons(names[0], x.clone(), ctx))),
                    _ => &[],
                },
            };
            if let Some(t) = &b.tuple {
                for x in es {
                    if f(&self.bind_tuple(t, x, ctx)?)? {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
            let names = b.names.as_ref().unwrap();
            if names.len() == 1 {
                let nm = names[0];
                for x in es {
                    if f(&cons(nm, x.clone(), ctx))? {
                        return Ok(true);
                    }
                }
                return Ok(false);
            }
        }
        let mut sets: Vec<Rc<SetV>> = Vec::with_capacity(bounds.len());
        for b in bounds {
            let set = match &b.set {
                Some(s) => s,
                None => return eval_err("TLC cannot handle unbounded quantification.".into()),
            };
            let s = self.eval_set(set, ctx)?;
            self.at_node(elems(&s, walk), set)?;
            sets.push(s);
        }
        // TLC varies the FIRST bound variable fastest, so the last one is the outermost loop.
        struct Flat<'a> {
            name: Option<Name>,
            tuple: Option<&'static [Name]>,
            /// None for a set that is not kept: `set` is walked
            es: Option<&'a [Value]>,
            set: &'a SetV,
        }
        let mut flat: Vec<Flat> = vec![];
        for (i, b) in bounds.iter().enumerate() {
            let set = &*sets[i];
            let es = match elems(set, walk)? {
                Elems::Kept(es) => Some(es),
                Elems::Made(_) => None,
            };
            if let Some(t) = &b.tuple {
                flat.push(Flat { name: None, tuple: Some(t), es, set });
            } else {
                for nm in b.names.as_ref().unwrap() {
                    flat.push(Flat { name: Some(*nm), tuple: None, es, set });
                }
            }
        }
        fn rec(ev: &Evaluator, flat: &[Flat], i: isize, c: &C, f: &mut dyn FnMut(&C) -> R<bool>) -> R<bool> {
            if i < 0 {
                // anabasis: a product of bounds can bind millions of times (the symmetry group of
                // several interchangeable sets)
                cancel_point()?;
                return f(c);
            }
            let b = &flat[i as usize];
            let es = match b.es {
                Some(es) => es,
                None => {
                    return b.set.walk()?.until(&mut |v| {
                        let c2 = match b.tuple {
                            Some(t) => ev.bind_tuple(t, v, c)?,
                            None => cons(b.name.unwrap(), v.clone(), c),
                        };
                        rec(ev, flat, i - 1, &c2, f)
                    })
                }
            };
            for v in es {
                let c2 = match b.tuple {
                    Some(t) => ev.bind_tuple(t, v, c)?,
                    None => cons(b.name.unwrap(), v.clone(), c),
                };
                if rec(ev, flat, i - 1, &c2, f)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        rec(self, &flat, flat.len() as isize - 1, ctx, f)
    }

    pub fn bind_let(&self, defs: &'static [LetDef], ctx: &C) -> C {
        let mut total = 0;
        for d in defs {
            total += match d {
                LetDef::Def(_) => 1,
                LetDef::Inst(i) => i.inst_defs.get().map_or(0, |v| v.len()),
            };
        }
        let mut c = ctx.clone();
        let base = base_of(ctx);
        let mut k = 0;
        let mut push = |name: Name, val: Bind, c: &mut C| {
            k += 1;
            *c = Some(Rc::new(Ctx { name, val, next: c.take(), base: base.clone(), env: false, let_head: k == total }));
        };
        for d in defs {
            match d {
                LetDef::Inst(i) => {
                    if let Some(ds) = i.inst_defs.get() {
                        for def in ds {
                            push(def.name, Bind::LetInst(def), &mut c);
                        }
                    }
                }
                LetDef::Def(d) => {
                    let b = if d.params.is_empty() {
                        // a closed constant definition that has been evaluated before
                        let known = if d.closed.get() == 1 && base.is_none() { d.cval.borrow().clone() } else { None };
                        match known {
                            Some(v) => Bind::Val(v),
                            None => Bind::LetLazy { body: &d.body, v: RefCell::new(Value::Undef), st: Cell::new(0), d },
                        }
                    } else {
                        Bind::LetOp(d)
                    };
                    push(d.name, b, &mut c);
                }
            }
        }
        c
    }

    pub(crate) fn str_node(&self, s: &Rc<str>, id: &Cell<Option<StrId>>) -> StrId {
        match id.get() {
            Some(i) => i,
            None => {
                let i = str_id(s);
                id.set(Some(i));
                i
            }
        }
    }

    #[inline(never)]
    pub fn eval(&self, n: N, ctx: &C) -> R<Value> {
        if self.tracing.get() {
            return self.eval_traced(n, ctx);
        }
        self.eval_inner(n, ctx)
    }
    #[cold]
    #[inline(never)]
    fn eval_traced(&self, n: N, ctx: &C) -> R<Value> {
        self.trace_stack.borrow_mut().push(n);
        let r = self.eval_inner(n, ctx);
        if r.is_ok() {
            self.trace_stack.borrow_mut().pop();
        }
        r
    }
    #[inline(always)]
    pub(crate) fn eval_inner(&self, n: N, ctx: &C) -> R<Value> {
        match &n.e {
            E::App { r, name, .. } => {
                // The most frequent leaves, without the general application path: a state variable or a
                // constant outside any instance context, and a local identifier bound to a plain value.
                match r.get() {
                    Res::Decl(d) => {
                        if ctx.as_ref().map_or(true, |c| !c.env && c.base.is_none()) {
                            if d.is_var {
                                let idx = d.idx.get();
                                if idx >= 0 {
                                    let v = self.cur.borrow().get(idx as usize);
                                    if !matches!(v, Value::Undef) {
                                        if self.prime_depth.get() > 0 {
                                            self.pr_touch.set(self.pr_touch.get() + 1);
                                        } else {
                                            self.st_touch.set(self.st_touch.get() + 1);
                                        }
                                        return Ok(v);
                                    }
                                }
                            } else if d.subst.get().is_none() {
                                if let Some(v) = d.value.borrow().as_ref() {
                                    return Ok(v.clone());
                                }
                            }
                        }
                    }
                    Res::Local => {
                        let mut c = ctx.as_ref();
                        while let Some(node) = c {
                            if node.name == *name {
                                if let Bind::Val(v) = &node.val {
                                    if matches!(v, Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) | Value::Tuple(_) | Value::Record(_) | Value::Fcn(_) | Value::Set(_)) {
                                        return Ok(v.clone());
                                    }
                                    if let Value::Thunk(lz) = v {
                                        // a delayed argument: force it here (as eval_app would after a second lookup)
                                        let v = self.force(lz)?;
                                        return match &v {
                                            Value::LazyFcn(f) => f.named(self),
                                            _ => Ok(v),
                                        };
                                    }
                                }
                                break;
                            }
                            c = node.next.as_ref();
                        }
                    }
                    _ => {}
                }
                self.eval_app_forced(n, ctx)
            }
            E::Op(k, a) => self.eval_op_fast(n, *k, a, ctx),
            E::Num(v) => Ok(Value::Int(*v)),
            E::Bool(b) => Ok(Value::Bool(*b)),
            E::Str(s, id) => Ok(Value::Str(self.str_node(s, id))),
            _ => self.eval_slow(n, ctx),
        }
    }

    #[inline(never)]
    fn eval_app_forced(&self, n: N, ctx: &C) -> R<Value> {
        let v = match &n.e {
            // an application of a definition (user-defined or builtin): no need to look at the other cases
            E::App { args, r, .. } => match r.get() {
                Res::Def(d) => self.apply_def(d, n, args, ctx)?,
                _ => self.eval_app(n, ctx)?,
            },
            _ => self.eval_app(n, ctx)?,
        };
        if let Value::LazyFcn(f) = &v {
            return f.named(self);
        }
        Ok(v)
    }

    #[inline(never)]
    fn eval_op_fast(&self, n: N, k: K, a: &'static [Node], ctx: &C) -> R<Value> {
        match k {
            K::And => {
                for x in a {
                    if !self.eval_bool(x, ctx)? {
                        return Ok(Value::Bool(false));
                    }
                }
                Ok(Value::Bool(true))
            }
            K::Or => {
                for x in a {
                    if self.eval_bool(x, ctx)? {
                        return Ok(Value::Bool(true));
                    }
                }
                Ok(Value::Bool(false))
            }
            K::Not => Ok(Value::Bool(!self.eval_bool(&a[0], ctx)?)),
            K::Eq | K::Ne => {
                // S = {} on an enumerated set: no empty set is built
                if let E::Op(K::SetEnum, e) = &a[1].e {
                    if e.is_empty() {
                        let x = self.eval(&a[0], ctx)?;
                        let eq = match &x {
                            Value::Set(s) if matches!(s.k, SetK::Enum(_)) => match &s.k {
                                SetK::Enum(el) => el.is_empty(),
                                _ => unreachable!(),
                            },
                            _ => val_eq(&x, &Value::Set(empty_set()))?,
                        };
                        return Ok(Value::Bool(eq == (k == K::Eq)));
                    }
                }
                let (x, y) = (self.eval(&a[0], ctx)?, self.eval(&a[1], ctx)?);
                let eq = match scalar_cmp(&x, &y) {
                    Some(c) => c == std::cmp::Ordering::Equal,
                    None if self.kl.get() != 0 => self.eq_kl(x, y)?,
                    None => val_eq(&x, &y)?,
                };
                Ok(Value::Bool(eq == (k == K::Eq)))
            }
            K::If => {
                if self.eval_bool(&a[0], ctx)? {
                    self.eval(&a[1], ctx)
                } else {
                    self.eval(&a[2], ctx)
                }
            }
            _ => self.eval_op(n, k, a, ctx),
        }
    }

    #[inline(never)]
    fn eval_slow(&self, n: N, ctx: &C) -> R<Value> {
        match &n.e {
            // eval_inner, the only caller, takes these itself
            E::Num(_) | E::Str(..) | E::Bool(_) | E::App { .. } | E::Op(..) => unreachable!(),
            E::Case { arms, other } => {
                for (c, e) in arms {
                    if self.eval_bool(c, ctx)? {
                        return self.eval(e, ctx);
                    }
                }
                if let Some(o) = other {
                    return self.eval(o, ctx);
                }
                self.fail("Attempted to evaluate a CASE expression in which none of the conditions were true.".into(), n)
            }
            E::Let { defs, body } => self.eval(body, &self.bind_let(defs, ctx)),
            E::Quant { forall, bounds, body } => {
                let body: N = body;
                if *forall {
                    Ok(Value::Bool(!self.walk_bindings(bounds, ctx, &mut |c| Ok(!self.eval_bool(body, c)?))?))
                } else {
                    Ok(Value::Bool(self.walk_bindings(bounds, ctx, &mut |c| self.eval_bool(body, c))?))
                }
            }
            E::Choose { bound, body } => {
                let set = match &bound.set {
                    Some(s) => s,
                    None => return self.fail(format!("TLC attempted to evaluate an unbounded CHOOSE.\nMake sure that the expression is of form CHOOSE x \\in S: P(x).\n{}", self.place(n)), n),
                };
                let s = self.eval_set(set, ctx)?;
                // CHOOSE x \in S : TRUE, the usual way to pick an element: no binding needed
                let first = matches!(body.e, E::Bool(true)) && bound.tuple.is_none();
                let holds = |x: &Value| -> R<bool> {
                    let c = match &bound.tuple {
                        Some(t) => self.bind_tuple(t, x, ctx)?,
                        None => cons(bound.names.as_ref().unwrap()[0], x.clone(), ctx),
                    };
                    self.eval_bool(body, &c)
                };
                let es = match self.at_node(s.walk(), set)? {
                    Elems::Kept(es) => es,
                    made => {
                        let mut found = None;
                        made.until(&mut |x| {
                            if first || holds(x)? {
                                found = Some(x.clone());
                            }
                            Ok(found.is_some())
                        })?;
                        match found {
                            Some(x) => return Ok(x),
                            None => &[],
                        }
                    }
                };
                if first {
                    if let Some(x) = es.first() {
                        return Ok(x.clone());
                    }
                }
                for x in es {
                    if holds(x)? {
                        return Ok(x.clone());
                    }
                }
                self.fail(format!("Attempted to compute the value of an expression of form\nCHOOSE x \\in S: P, but no element of S satisfied P.\n{}", self.place(n)), n)
            }
            E::SetFilter { bound, pred } => {
                let s = self.eval_set(bound.set.as_ref().unwrap(), ctx)?;
                if !s.reducible() {
                    // The predicate is not evaluated now, so the reads it will make are not counted yet. Count
                    // them here: a cell or definition holding this set must not be taken for a constant (or for
                    // a value of this state alone, when the predicate has primes) and reused in another state.
                    let mut lvl = crate::modules::level_of(pred);
                    if lvl < 2 && ctx.is_some() {
                        lvl = lvl.max(self.delayed_level(pred, ctx, &mut Vec::new()));
                    }
                    if lvl > 0 {
                        self.lazy_made.set(self.lazy_made.get() + 1);
                    }
                    if self.prime_depth.get() > 0 {
                        if lvl > 0 {
                            self.pr_touch.set(self.pr_touch.get() + 1);
                        }
                    } else {
                        if lvl > 0 {
                            self.st_touch.set(self.st_touch.get() + 1);
                        }
                        if lvl > 1 {
                            self.pr_touch.set(self.pr_touch.get() + 1);
                        }
                    }
                    // the predicate may depend on the state: capture it for later (lazy) evaluation
                    return Ok(Value::Set(Rc::new(SetV::new(SetK::Filter(Box::new(FilterSet {
                        s,
                        node: n,
                        ctx: ctx.clone(),
                        cur: self.cur.borrow().clone(),
                        nxt: self.nxt.borrow().clone(),
                    }))))));
                }
                let es = s.elems()?;
                let mut out = Vec::new();
                for x in es {
                    let c = match &bound.tuple {
                        Some(t) => self.bind_tuple(t, x, ctx)?,
                        None => cons(bound.names.as_ref().unwrap()[0], x.clone(), ctx),
                    };
                    if self.eval_bool(pred, &c)? {
                        out.push(x.clone());
                    }
                }
                Ok(SetV::of(out))
            }
            E::SetMap { e, bounds } => {
                let mut out: Vec<Value> = Vec::new();
                let e: N = e;
                self.for_bindings(bounds, ctx, &mut |c| {
                    out.push(self.eval(e, c)?);
                    Ok(false)
                })?;
                Ok(set_as_made(out))
            }
            E::FnDef { .. } => self.eval_fn_def(n, ctx),
            E::Rec(fields, shape) => {
                let mut vals = Vec::with_capacity(fields.len());
                for (_, e) in fields {
                    vals.push(self.eval(e, ctx)?);
                }
                let sh = shape.get_or_init(|| {
                    let mut idx: Vec<usize> = (0..fields.len()).collect();
                    idx.sort_by_key(|&i| fields[i].0 .0);
                    let sorted = idx.iter().enumerate().all(|(i, &j)| i == j);
                    RecShape { names: Rc::new(idx.iter().map(|&i| fields[i].0).collect()), order: if sorted { None } else { Some(idx) } }
                });
                let vals = match &sh.order {
                    None => vals,
                    Some(idx) => {
                        let mut slots: Vec<Option<Value>> = vals.into_iter().map(Some).collect();
                        idx.iter().map(|&i| slots[i].take().unwrap()).collect()
                    }
                };
                Ok(Value::Record(Rc::new(RecordV::new(sh.names.clone(), vals))))
            }
            E::RecSet(fields) => {
                let mut idx: Vec<usize> = (0..fields.len()).collect();
                idx.sort_by_key(|&i| fields[i].0 .0);
                // the sets are evaluated in the order written, as in TLC, and kept in the order of the names
                let mut sets = Vec::with_capacity(fields.len());
                for f in fields {
                    sets.push(Some(self.eval_set(&f.1, ctx)?));
                }
                let sets = idx.iter().map(|&i| sets[i].take().unwrap()).collect();
                Ok(Value::Set(Rc::new(SetV::new(SetK::RecSet(Rc::new(idx.iter().map(|&i| fields[i].0).collect()), sets)))))
            }
            E::Except { base, updates } => {
                let mut f = self.eval(base, ctx)?;
                for (path, val) in updates {
                    // the keys of the path, on the stack when there are at most two (the usual case)
                    let mut short: [Value; 2] = [Value::Undef, Value::Undef];
                    let long: Vec<Value>;
                    let p: &[Value] = if path.len() <= 2 {
                        for (i, x) in path.iter().enumerate() {
                            short[i] = self.eval(x, ctx)?;
                        }
                        &short[..path.len()]
                    } else {
                        let mut v = Vec::with_capacity(path.len());
                        for x in path {
                            v.push(self.eval(x, ctx)?);
                        }
                        long = v;
                        &long
                    };
                    f = self.except_update(f, p, 0, val, ctx, n)?;
                }
                Ok(f)
            }
            E::FnApp { f, args } => {
                if self.kl.get() != 0 {
                    return self.fn_app_kl(n, f, args, ctx);
                }
                let fv = self.eval_fn_operand(f, ctx)?;
                let arg = self.eval_fn_arg(args, ctx)?;
                let v = self.apply_fcn(&fv, &arg, Some(n))?;
                if let Value::LazyFcn(lf) = &v {
                    return lf.named(self);
                }
                Ok(v)
            }
            E::Dot { e, field } => {
                let r = self.eval(e, ctx)?;
                if let Value::Record(rec) = &r {
                    return match rec.get(*field) {
                        Some(v) => Ok(v.clone()),
                        None => self.fail(format!("Attempted to access nonexistent field '{}' of record\n{}", str_of(*field), fmt(&r)), n),
                    };
                }
                self.fail(format!("Attempted to select field '{}' from the non-record value {}", str_of(*field), fmt(&r)), n)
            }
            E::Lambda { params, body } => Ok(Value::Closure(Rc::new(Closure { params, body, ctx: ctx.clone(), name: self.lambda }))),
            E::At => match self.lookup(ctx, self.at)? {
                Looked::Val(v) => Ok(v),
                _ => unreachable!(),
            },
            E::TQuant { .. } => self.fail("TLC attempted to evaluate a temporal formula where a state or action-level expression was expected.".into(), n),
            E::StepRef => self.fail("TLC does not support the construct 'stepref' here.".into(), n),
            E::AssumeProve(..) => self.fail("TLC does not support the construct 'assumeprove' here.".into(), n),
        }
    }

    #[inline(never)]
    fn eval_op(&self, n: N, k: K, a: &'static [Node], ctx: &C) -> R<Value> {
        match k {
            // eval_op_fast, the only caller, takes these itself
            K::And | K::Or | K::Not | K::Eq | K::Ne | K::If => unreachable!(),
            K::Imp => Ok(Value::Bool(!self.eval_bool(&a[0], ctx)? || self.eval_bool(&a[1], ctx)?)),
            K::Eqv => Ok(Value::Bool(self.eval_bool(&a[0], ctx)? == self.eval_bool(&a[1], ctx)?)),
            K::In | K::NotIn => {
                let x = self.eval(&a[0], ctx)?;
                let r = match &a[1].e {
                    // x \in {e1, ..., en}: the set is not built
                    E::Op(K::SetEnum, e) => {
                        let mut es = Vec::with_capacity(e.len());
                        for y in e {
                            es.push(self.eval(y, ctx)?);
                        }
                        in_as_made(&es, &x)?
                    }
                    _ => self.member_set(&a[1], ctx)?.contains(&x)?,
                };
                Ok(Value::Bool(r == (k == K::In)))
            }
            K::Subseteq => {
                let (mut x, mut y) = (self.eval_set(&a[0], ctx)?, self.eval_set(&a[1], ctx)?);
                // SUBSET A \subseteq SUBSET B  iff  A \subseteq B
                loop {
                    let (bx, by) = match (&x.k, &y.k) {
                        (SetK::Subset(bx), SetK::Subset(by)) => (bx.clone(), by.clone()),
                        _ => break,
                    };
                    x = bx;
                    y = by;
                }
                if !x.enumerable() {
                    // (TLC refuses Nat, Int, STRING, Seq(S) and Any here, and enumerates any other set,
                    // which refuses in its own words)
                    if x.overridden() {
                        return self.fail(format!("Attempted to evaluate an expression of form S \\subseteq T, but S was not enumerable.\n{}", self.place(n)), n);
                    }
                    self.at_node(x.elems().map(|_| ()), n)?;
                    return self.fail(format!("Attempted to check if the non-enumerable set {} is a subset of {}", fmt_set(&x), fmt_set(&y)), n);
                }
                if let (SetK::Interval(l1, h1), SetK::Interval(l2, h2)) = (&x.k, &y.k) {
                    return Ok(Value::Bool(h1 < l1 || (l1 >= l2 && h1 <= h2)));
                }
                for e in x.elems()? {
                    if !y.contains(e)? {
                        return Ok(Value::Bool(false));
                    }
                }
                Ok(Value::Bool(true))
            }
            K::Cup => self.set_union(self.eval_set(&a[0], ctx)?, self.eval_set(&a[1], ctx)?),
            K::Cap => {
                let (x, y) = (self.eval_set(&a[0], ctx)?, self.eval_set(&a[1], ctx)?);
                if let Some(r) = op_as_made(1, &x, &y) {
                    return r;
                }
                if x.reducible() && y.reducible() {
                    let mut out = Vec::new();
                    for e in x.elems()? {
                        if y.contains(e)? {
                            out.push(e.clone());
                        }
                    }
                    return Ok(SetV::of(out));
                }
                Ok(Value::Set(Rc::new(SetV::new(SetK::Cap(x, y)))))
            }
            K::Diff => {
                let (x, y) = (self.eval_set(&a[0], ctx)?, self.eval_set(&a[1], ctx)?);
                if let Some(r) = op_as_made(2, &x, &y) {
                    return r;
                }
                if x.reducible() {
                    let mut out = Vec::new();
                    for e in x.elems()? {
                        if !y.contains(e)? {
                            out.push(e.clone());
                        }
                    }
                    return Ok(SetV::of(out));
                }
                Ok(Value::Set(Rc::new(SetV::new(SetK::Diff(x, y)))))
            }
            K::Powerset => Ok(Value::Set(Rc::new(SetV::new(SetK::Subset(self.eval_set(&a[0], ctx)?))))),
            K::BigUnion => {
                let s = self.eval_set(&a[0], ctx)?;
                let es = self.elems_at(&s, &a[0])?;
                // TLC keeps UNION lazy (UnionValue) unless every element is an explicit set: membership works
                // even over non-enumerable sets, and nothing is enumerated until it has to be.
                if es.iter().any(|x| matches!(x, Value::Set(xs) if !matches!(xs.k, SetK::Enum(_)))) {
                    let mut sets: Vec<Rc<SetV>> = Vec::with_capacity(es.len());
                    for x in es {
                        match x {
                            Value::Set(xs) => sets.push(xs.clone()),
                            _ => return self.fail(format!("Attempted to apply UNION to a set containing the non-set value {}", fmt(x)), n),
                        }
                    }
                    return Ok(Value::Set(Rc::new(SetV::new(SetK::Union(sets)))));
                }
                let mut all: Vec<Value> = Vec::new();
                for x in es {
                    match x {
                        Value::Set(xs) => all.extend_from_slice(xs.elems()?),
                        _ => return self.fail(format!("Attempted to apply UNION to a set containing the non-set value {}", fmt(x)), n),
                    }
                }
                mk_set(all)
            }
            K::Domain => {
                let f = self.eval_fn_operand(&a[0], ctx)?;
                if let Value::LazyFcn(lf) = &f {
                    return Ok(Value::Set(lf.domain(self)?));
                }
                match domain_of(&f) {
                    Some(d) => Ok(Value::Set(d)),
                    None => self.fail(format!("Attempted to apply the operator DOMAIN to the non-function value\n{}", fmt(&f)), n),
                }
            }
            K::Prime => {
                let sn = match self.nxt.borrow_mut().take() {
                    Some(s) => s,
                    None => return self.fail("Attempted to evaluate a primed expression where no next state is available (the expression is not a state-level expression).".into(), n),
                };
                let im = self.init_mode.get();
                let sc = self.cur.replace(sn);
                self.prime_depth.set(self.prime_depth.get() + 1);
                self.init_mode.set(false);
                let r = self.eval(&a[0], ctx);
                let sn = self.cur.replace(sc);
                *self.nxt.borrow_mut() = Some(sn);
                self.prime_depth.set(self.prime_depth.get() - 1);
                self.init_mode.set(im);
                r
            }
            K::Enabled => Ok(Value::Bool(self.enabled(&a[0], ctx)?)),
            K::Unchanged => {
                let v0 = self.eval(&a[0], ctx)?;
                if self.nxt.borrow().is_none() {
                    return self.fail("Attempted to evaluate UNCHANGED where no next state is available.".into(), n);
                }
                Ok(Value::Bool(self.primed_eq(&a[0], ctx, &v0)?))
            }
            K::Cross => {
                let mut sets = Vec::with_capacity(a.len());
                for x in a {
                    sets.push(self.eval_set(x, ctx)?);
                }
                Ok(Value::Set(Rc::new(SetV::new(SetK::Cross(sets)))))
            }
            K::SetEnum => {
                let mut out = Vec::with_capacity(a.len());
                for x in a {
                    out.push(self.eval(x, ctx)?);
                }
                Ok(set_as_made(out))
            }
            K::FnSet => Ok(Value::Set(Rc::new(SetV::new(SetK::FcnSet(self.eval_set(&a[0], ctx)?, self.eval_set(&a[1], ctx)?))))),
            K::Tuple => {
                let mut out = Vec::with_capacity(a.len());
                for x in a {
                    out.push(self.eval(x, ctx)?);
                }
                Ok(Value::Tuple(TupleV::rc(out)))
            }
            K::BoxAct => Ok(Value::Bool(self.eval_bool(&a[0], ctx)? || self.unchanged_val(&a[1], ctx)?)),
            K::AngleAct => Ok(Value::Bool(self.eval_bool(&a[0], ctx)? && !self.unchanged_val(&a[1], ctx)?)),
            K::Cdot if !cdot_enabled() => self.fail(NO_CDOT.into(), n),
            K::Cdot => match self.enumerate(n, ctx, &mut || Err(Box::new(Fail::Found))) {
                Ok(()) => Ok(Value::Bool(false)),
                Err(e) if matches!(*e, Fail::Found) => Ok(Value::Bool(true)),
                Err(e) => Err(e),
            },
            K::Always | K::Eventually | K::LeadsTo | K::Wf | K::Sf | K::Guarantee => {
                self.fail("TLC attempted to evaluate a temporal formula where a state or action-level expression was expected.".into(), n)
            }
        }
    }

    /// The function operand of f[x] / DOMAIN f: kept lazy when it can be a function constructor.
    #[inline]
    fn eval_fn_operand(&self, f: N, ctx: &C) -> R<Value> {
        let tf = f.tf.get();
        if if tf >= 0 { tf == 1 } else { crate::modules::tail_fn(f) } {
            self.eval_lazy(f, ctx)
        } else if let E::App { name, args, r, .. } = &f.e {
            // An operator parameter or bound identifier: TLC forces its lazy value in keep-lazy mode too, so
            // `Op(f, x) == f[x]` applied to a function definition computes one point, not the whole function.
            if let Res::Decl(d) = r.get() {
                // a state variable (pc[self], grid[p]): read it directly
                if d.is_var && ctx.as_ref().map_or(true, |c| !c.env && c.base.is_none()) {
                    let idx = d.idx.get();
                    if idx >= 0 {
                        let v = self.cur.borrow().get(idx as usize);
                        if !matches!(v, Value::Undef) {
                            if self.prime_depth.get() > 0 {
                                self.pr_touch.set(self.pr_touch.get() + 1);
                            } else {
                                self.st_touch.set(self.st_touch.get() + 1);
                            }
                            return Ok(v);
                        }
                    }
                }
            }
            if args.is_empty() && matches!(r.get(), Res::Local) {
                match self.lookup(ctx, *name)? {
                    Looked::Val(Value::Thunk(lz)) => return self.force_lazy(&lz),
                    Looked::Val(v) if matches!(v, Value::Tuple(_) | Value::Record(_) | Value::Fcn(_) | Value::LazyFcn(_)) => return Ok(v),
                    _ => {}
                }
            }
            self.eval_app(f, ctx)
        } else {
            self.eval(f, ctx)
        }
    }
    #[inline]
    pub(crate) fn eval_fn_arg(&self, args: &'static [Node], ctx: &C) -> R<Value> {
        if args.len() == 1 {
            return self.eval(&args[0], ctx);
        }
        let mut t = Vec::with_capacity(args.len());
        for a in args {
            t.push(self.eval(a, ctx)?);
        }
        Ok(Value::Tuple(TupleV::rc(t)))
    }

    /// Evaluate in TLC's "keep lazy" mode: a function constructor reached through IF/CASE/LET/definitions is
    /// returned as an unevaluated LazyFcn (the caller applies it, takes its DOMAIN or enumerates its body).
    pub fn eval_lazy(&self, n: N, ctx: &C) -> R<Value> {
        match &n.e {
            E::FnDef { .. } => return Ok(Value::LazyFcn(LazyFcn::new(n, ctx.clone()))),
            E::Op(K::If, a) => return if self.eval_bool(&a[0], ctx)? { self.eval_lazy(&a[1], ctx) } else { self.eval_lazy(&a[2], ctx) },
            E::Case { arms, other } => {
                for (c, e) in arms {
                    if self.eval_bool(c, ctx)? {
                        return self.eval_lazy(e, ctx);
                    }
                }
                if let Some(o) = other {
                    return self.eval_lazy(o, ctx);
                }
                return self.fail("Attempted to evaluate a CASE expression in which none of the conditions were true.".into(), n);
            }
            E::Let { defs, body } => return self.eval_lazy(body, &self.bind_let(defs, ctx)),
            E::FnApp { f, args } => {
                if crate::modules::tail_fn(n) {
                    let fv = self.eval_lazy(f, ctx)?;
                    let arg = self.eval_fn_arg(args, ctx)?;
                    return match &fv {
                        Value::LazyFcn(lf) => lf.apply(self, &arg, true),
                        _ => self.apply_fcn(&fv, &arg, Some(n)),
                    };
                }
            }
            E::App { name, r, .. } => {
                if !crate::modules::tail_fn(n) {
                    return self.eval_app(n, ctx);
                }
                match r.get() {
                    Res::Local => {
                        return match self.lookup(ctx, *name)? {
                            Looked::Val(Value::Thunk(lz)) => self.force_lazy(&lz),
                            Looked::LetLazy(node, head) => self.force_let(&node, head, true),
                            _ => self.eval_app(n, ctx),
                        };
                    }
                    Res::Def(d) => {
                        let def = d.resolved();
                        if def.builtin.get().is_none() {
                            let top = def.params.is_empty() && def.inst.is_none() && base_of(ctx).is_none();
                            if top {
                                if let Some(v) = def.cache.borrow().as_ref() {
                                    return Ok(v.clone());
                                }
                            }
                            if let Some((b, c)) = self.expand_app(n, ctx)? {
                                let (s0, p0) = (self.st_touch.get(), self.pr_touch.get());
                                let _in_const = (top && late_waits() && crate::modules::def_level(def) == 0).then(InConst::enter);
                                let v = self.eval_lazy(b, &c)?;
                                if top && self.st_touch.get() == s0 && self.pr_touch.get() == p0 && self.kl.get() == 0 && crate::modules::def_constant(def) && !impure_pending() {
                                    // a constant: evaluate it completely once (TLC precomputes constant definitions),
                                    // unless that fails (not on a worker that has to go back: `impure_pending`)
                                    let mut w = v.clone();
                                    if let Value::LazyFcn(lf) = &v {
                                        match lf.force(self) {
                                            Ok(x) => w = x,
                                            Err(e) if matches!(*e, Fail::Tla(_)) => {}
                                            Err(e) => return Err(e),
                                        }
                                        if self.st_touch.get() != s0 || self.pr_touch.get() != p0 {
                                            return Ok(v);
                                        }
                                    }
                                    *def.cache.borrow_mut() = Some(w.clone());
                                    return Ok(w);
                                }
                                return Ok(v);
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.eval(n, ctx)
    }

    /// Evaluates `e` in the next state and compares it with `v0` (the value in the current state).
    fn primed_eq(&self, e: N, ctx: &C, v0: &Value) -> R<bool> {
        let sn = self.nxt.borrow_mut().take().unwrap();
        let sc = self.cur.replace(sn);
        self.prime_depth.set(self.prime_depth.get() + 1);
        let r = self.eval(e, ctx);
        let sn = self.cur.replace(sc);
        *self.nxt.borrow_mut() = Some(sn);
        self.prime_depth.set(self.prime_depth.get() - 1);
        val_eq(&r?, v0)
    }

    /// `[A]_v` (`a`: the two) on the step the evaluator is at: whether `A` is true, and the value of the
    /// whole.
    pub(crate) fn box_act(&self, a: &'static [Node], ctx: &C) -> R<(bool, bool)> {
        if self.eval_bool(&a[0], ctx)? {
            return Ok((true, true));
        }
        Ok((false, self.unchanged_val(&a[1], ctx)?))
    }
    fn unchanged_val(&self, e: N, ctx: &C) -> R<bool> {
        let v0 = self.eval(e, ctx)?;
        if self.nxt.borrow().is_none() {
            return self.fail("Attempted to evaluate an action where no next state is available.".into(), e);
        }
        self.primed_eq(e, ctx, &v0)
    }

    pub(crate) fn set_union(&self, a: Rc<SetV>, b: Rc<SetV>) -> R<Value> {
        if let Some(r) = op_as_made(0, &a, &b) {
            return r;
        }
        if !a.reducible() || !b.reducible() {
            // TLC unites an enumeration or an interval with the other side when it meets one
            // (Reducible.cup): the empty one is the other side, and a lazy union starts with it
            let (x, y) = if !a.reducible() && b.reducible() { (b, a) } else { (a, b) };
            if x.reducible() && x.void() == Some(true) {
                return Ok(Value::Set(y));
            }
            return Ok(Value::Set(Rc::new(SetV::new(SetK::Cup(x, y)))));
        }
        let (x, y) = (a.elems()?, b.elems()?);
        if x.is_empty() {
            return Ok(Value::Set(b.clone()));
        }
        if y.is_empty() {
            return Ok(Value::Set(a.clone()));
        }
        let mut out = Vec::with_capacity(x.len() + y.len());
        let (mut i, mut j) = (0, 0);
        while i < x.len() && j < y.len() {
            match compare(&x[i], &y[j])? {
                std::cmp::Ordering::Less => {
                    out.push(x[i].clone());
                    i += 1;
                }
                std::cmp::Ordering::Greater => {
                    out.push(y[j].clone());
                    j += 1;
                }
                std::cmp::Ordering::Equal => {
                    out.push(x[i].clone());
                    i += 1;
                    j += 1;
                }
            }
        }
        out.extend_from_slice(&x[i..]);
        out.extend_from_slice(&y[j..]);
        Ok(SetV::of(out))
    }

    // ---------- TLC's keep-lazy evaluation (`kl`, `Checker::kl_own`) ----------
    /// The function of an application, as TLC evaluates it: keep-lazy (Tool's OPCODE_fa).
    #[cold]
    #[inline(never)]
    fn fn_operand_kl(&self, f: N, ctx: &C) -> R<Value> {
        let k0 = self.kl.replace(2);
        let fv = self.eval_fn_operand(f, ctx);
        self.kl.set(k0);
        fv
    }
    /// `f[args]` under `kl`: the argument in the mode of the application, a `kl` function applied as it
    /// is (where its error is the error's own), and a function that results passed on unbuilt.
    #[cold]
    #[inline(never)]
    fn fn_app_kl(&self, n: N, f: N, args: &'static [Node], ctx: &C) -> R<Value> {
        let fv = self.fn_operand_kl(f, ctx)?;
        let arg = self.eval_fn_arg(args, ctx)?;
        let v = self.apply_fcn(&fv, &arg, Some(n))?;
        if let Value::LazyFcn(lf) = &v {
            return lf.named(self);
        }
        Ok(v)
    }
    /// A function constructor under keep-lazy evaluation: its domain is evaluated, its values are not.
    #[cold]
    #[inline(never)]
    fn fn_def_kl(&self, n: N, bounds: &'static [Bound], ctx: &C) -> R<Value> {
        let mut sets = vec![];
        for b in bounds {
            let s = self.eval_set(b.set.as_ref().unwrap(), ctx)?;
            let cnt = if b.tuple.is_some() { 1 } else { b.names.as_ref().unwrap().len() };
            for _ in 0..cnt {
                sets.push(s.clone());
            }
        }
        Ok(Value::LazyFcn(Rc::new(LazyFcn { node: n, ctx: ctx.clone(), memo: Rc::new(RefCell::new(HashMap::new())), forced: RefCell::new(None), over: Vec::new(), origin: None, doms: RefCell::new(Some(Rc::new(sets))), kl: true })))
    }
    /// `x = y` under `kl`: TLC asks `x.equals(y)`, so a `kl` function on the left is built by itself,
    /// and so is one on the right of it; on the right of anything else it is built by that value
    /// (`force`). (A scalar does not build it at all: it refuses with an error of its own, which TLC
    /// reports as "unable to fingerprint" all the same.)
    #[cold]
    #[inline(never)]
    fn eq_kl(&self, x: Value, y: Value) -> R<bool> {
        let built = |v: Value, sourced: bool| match v {
            Value::LazyFcn(lf) if lf.kl => lf.force_as(self, sourced),
            v => Ok(v),
        };
        let own = matches!(&x, Value::LazyFcn(lf) if lf.kl);
        let x = built(x, false)?;
        let y = built(y, !own)?;
        val_eq(&x, &y)
    }

    /// TLC's fingerprint of a value of a successor under `kl`: a function it has not built is built by
    /// itself when it is the value (`own`), else by the value that holds it.
    pub fn kl_built(&self, v: &Value, own: bool) -> R<()> {
        match v {
            Value::LazyFcn(f) if f.kl => match f.force_as(self, !own)? {
                Value::LazyFcn(_) => Ok(()),
                w => self.kl_built(&w, false),
            },
            Value::Tuple(t) => t.e.iter().try_for_each(|x| self.kl_built(x, false)),
            Value::Record(r) => r.vals.iter().try_for_each(|x| self.kl_built(x, false)),
            Value::Fcn(f) => f.vals.iter().try_for_each(|x| self.kl_built(x, false)),
            Value::Set(s) => match &s.k {
                SetK::Enum(es) => es.iter().try_for_each(|x| self.kl_built(x, false)),
                _ => Ok(()),
            },
            _ => Ok(()),
        }
    }

    fn eval_fn_def(&self, n: N, ctx: &C) -> R<Value> {
        let (bounds, body, is_rec) = match &n.e {
            E::FnDef { bounds, body, is_rec, .. } => (bounds, &**body, is_rec.get()),
            _ => unreachable!(),
        };
        let lazy = || Value::LazyFcn(LazyFcn::new(n, ctx.clone()));
        if is_rec {
            return Ok(lazy());
        }
        if self.kl.get() == 2 {
            return self.fn_def_kl(n, bounds, ctx);
        }
        // (an error in the body is one of TLC's function value: `in_fcn`)
        if bounds.len() == 1 && (bounds[0].tuple.is_some() || bounds[0].names.as_ref().unwrap().len() == 1) {
            let b = &bounds[0];
            let s = self.eval_set(b.set.as_ref().unwrap(), ctx)?;
            if !s.enumerable() || s.long_pass() {
                return Ok(lazy());
            }
            if let (SetK::Interval(1, hi), None) = (&s.k, &b.tuple) {
                // [i \in 1..n |-> e] is a sequence: no domain needs to be materialized
                let nm = b.names.as_ref().unwrap()[0];
                let mut vals = Vec::with_capacity((*hi).max(0) as usize);
                for i in 1..=*hi {
                    vals.push(self.eval(body, &cons(nm, Value::Int(i), ctx)).map_err(in_fcn)?);
                }
                return Ok(if vals.is_empty() { empty_tuple() } else { Value::Tuple(TupleV::rc(vals)) });
            }
            // (TLC counts the domain of a function it builds: FcnLambdaValue.toFcnRcd)
            s.counted()?;
            let dom = s.elems()?;
            let mut vals = Vec::with_capacity(dom.len());
            match &b.tuple {
                Some(t) => {
                    for d in dom {
                        vals.push(self.bind_tuple(t, d, ctx).and_then(|c| self.eval(body, &c)).map_err(in_fcn)?);
                    }
                }
                None => {
                    let nm = b.names.as_ref().unwrap()[0];
                    for d in dom {
                        vals.push(self.eval(body, &cons(nm, d.clone(), ctx)).map_err(in_fcn)?);
                    }
                }
            }
            return Ok(s.fcn_shape()?.make(vals));
        }
        let mut dom: Vec<Value> = vec![];
        let mut vals: Vec<Value> = vec![];
        let mut sets: Vec<Rc<SetV>> = vec![];
        enum Nm {
            One(Name),
            Tup(&'static [Name]),
        }
        let mut names: Vec<Nm> = vec![];
        let mut bsets: Vec<Rc<SetV>> = Vec::with_capacity(bounds.len());
        for b in bounds.iter() {
            let bs = self.eval_set(b.set.as_ref().unwrap(), ctx)?;
            if !bs.enumerable() || bs.long_pass() {
                return Ok(lazy());
            }
            bsets.push(bs);
        }
        for (bi, b) in bounds.iter().enumerate() {
            let set = b.set.as_ref().unwrap();
            let s = bsets[bi].clone();
            s.counted()?;
            self.elems_at(&s, set)?;
            match &b.tuple {
                Some(t) => {
                    sets.push(s);
                    names.push(Nm::Tup(t));
                }
                None => {
                    for nm in b.names.as_ref().unwrap() {
                        sets.push(s.clone());
                        names.push(Nm::One(*nm));
                    }
                }
            }
        }
        struct St<'a> {
            ev: &'a Evaluator,
            sets: &'a [Rc<SetV>],
            names: &'a [Nm],
            body: N,
            cur: Vec<Value>,
            dom: &'a mut Vec<Value>,
            vals: &'a mut Vec<Value>,
        }
        fn rec(st: &mut St, i: usize, c: &C) -> R<()> {
            if i == st.sets.len() {
                st.dom.push(Value::Tuple(TupleV::rc(st.cur.clone())));
                st.vals.push(st.ev.eval(st.body, c).map_err(in_fcn)?);
                return Ok(());
            }
            let sets = st.sets;
            for v in sets[i].elems()? {
                st.cur.push(v.clone());
                let c2 = match &st.names[i] {
                    Nm::One(nm) => cons(*nm, v.clone(), c),
                    Nm::Tup(t) => st.ev.bind_tuple(t, v, c).map_err(in_fcn)?,
                };
                rec(st, i + 1, &c2)?;
                st.cur.pop();
            }
            Ok(())
        }
        rec(&mut St { ev: self, sets: &sets, names: &names, body, cur: vec![], dom: &mut dom, vals: &mut vals }, 0, ctx)?;
        Ok(make_fcn(&dom, vals))
    }

    pub fn apply_fcn(&self, f: &Value, arg: &Value, n: Option<N>) -> R<Value> {
        let r = match f {
            Value::Tuple(t) => match arg {
                Value::Int(i) if *i >= 1 && *i as usize <= t.len() => return Ok(t[*i as usize - 1].clone()),
                Value::Int(i) => eval_err(format!("Attempted to apply tuple\n{}\nto integer {} which is out of domain.", fmt(f), i)),
                _ => eval_err(format!("Attempted to apply tuple\n{}\nto non-integer argument {}", fmt(f), fmt(arg))),
            },
            Value::Record(r) => {
                if let Value::Str(s) = arg {
                    if let Some(v) = r.get(*s) {
                        return Ok(v.clone());
                    }
                }
                eval_err(format!("Attempted to apply function:\n{}\nto argument {}, which is not in the domain of the function.", crate::pprint::pfmt(f), crate::pprint::pfmt(arg)))
            }
            Value::Fcn(fc) => match bsearch(&fc.dom, arg) {
                Ok(Some(i)) => return Ok(fc.vals[i].clone()),
                Ok(None) => eval_err(format!("Attempted to apply function:\n{}\nto argument {}, which is not in the domain of the function.", crate::pprint::pfmt(f), crate::pprint::pfmt(arg))),
                Err(e) => Err(e),
            },
            Value::LazyFcn(lf) => return lf.apply(self, arg, false),
            Value::Closure(_) | Value::DefRef(_) => eval_err("Attempted to apply an operator as if it were a function (use parentheses, not brackets).".into()),
            _ => eval_err(format!("A non-function ({}) was applied as a function.", fmt(f))),
        };
        match n {
            Some(n) => self.at_node(r, n),
            None => r,
        }
    }

    fn except_update(&self, f: Value, path: &[Value], i: usize, val_node: N, ctx: &C, n: N) -> R<Value> {
        self.except_with(f, path, i, &mut |old: Value| -> R<Value> {
            if matches!(val_node.e, E::Num(_) | E::Bool(_) | E::Str(..)) || matches!(&val_node.e, E::App { args, .. } if args.is_empty()) {
                // a literal or a name: `@` cannot occur in it, so it needs no binding
                return self.eval(val_node, ctx);
            }
            self.eval(val_node, &cons(self.at, old, ctx))
        }, n)
    }
    /// `[f EXCEPT !path = leaf(old)]` from position `i` of the path: `leaf` computes the new value of the
    /// element from its old one. A level that nothing else holds (made by an earlier path of the same
    /// EXCEPT) is changed in place (`Rc::make_mut`; another is copied first), with its element taken
    /// out, so that the levels below it can be too.
    pub(crate) fn except_with(&self, f: Value, path: &[Value], i: usize, leaf: &mut dyn FnMut(Value) -> R<Value>, n: N) -> R<Value> {
        let key = &path[i];
        let last = i == path.len() - 1;
        let mut upd = |old: Value| -> R<Value> {
            if last {
                leaf(old)
            } else {
                self.except_with(old, path, i + 1, &mut *leaf, n)
            }
        };
        match f {
            Value::Tuple(mut t) => {
                let k = match key {
                    Value::Int(k) if *k >= 1 && *k as usize <= t.len() => *k as usize - 1,
                    _ => return Ok(Value::Tuple(t)),
                };
                let v = Rc::make_mut(&mut t);
                v.e[k] = upd(std::mem::replace(&mut v.e[k], Value::Undef))?;
                v.m.reset();
                Ok(Value::Tuple(t))
            }
            Value::Record(mut r) => {
                let k = match key {
                    Value::Str(s) => r.names.iter().position(|x| x == s),
                    _ => None,
                };
                let k = match k {
                    Some(k) => k,
                    None => return Ok(Value::Record(r)),
                };
                let v = Rc::make_mut(&mut r);
                v.vals[k] = upd(std::mem::replace(&mut v.vals[k], Value::Undef))?;
                v.m.reset();
                Ok(Value::Record(r))
            }
            Value::Fcn(mut fc) => {
                let k = match bsearch(&fc.dom, key)? {
                    Some(k) => k,
                    None => return Ok(Value::Fcn(fc)),
                };
                let v = Rc::make_mut(&mut fc);
                v.vals[k] = upd(std::mem::replace(&mut v.vals[k], Value::Undef))?;
                v.m.reset();
                Ok(Value::Fcn(fc))
            }
            Value::LazyFcn(lf) => {
                let d = lf.domain(self)?;
                if d.enumerable() && !d.long_pass() {
                    drop(upd);
                    return self.except_with(lf.force(self)?, path, i, leaf, n);
                }
                if !d.contains(key)? {
                    return Ok(Value::LazyFcn(lf));
                }
                let nv = upd(lf.apply(self, key, false)?)?;
                Ok(Value::LazyFcn(lf.with_override(key.clone(), nv)))
            }
            f => self.fail(format!("Attempted to apply EXCEPT to the non-function value\n{}", fmt(&f)), n),
        }
    }

    /// A value about to become the value of a variable. A lazy filtered set inside it keeps the states it was
    /// made in, and those are buffers that change once the enumeration moves on: enumerate it now. Nothing
    /// is looked at unless the run has made such a set.
    #[inline]
    pub fn settle(&self, v: Value) -> R<Value> {
        if self.lazy_made.get() == 0 {
            return Ok(v);
        }
        Ok(settle_value(&v)?.unwrap_or(v))
    }

    // ---------- lazy filtered sets ----------
    fn in_state<T>(&self, f: &FilterSet, g: impl FnOnce() -> R<T>) -> R<T> {
        let c0 = self.cur.replace(f.cur.clone());
        let n0 = self.nxt.replace(f.nxt.clone());
        let r = g();
        *self.cur.borrow_mut() = c0;
        *self.nxt.borrow_mut() = n0;
        r
    }
    fn filter_pred(&self, f: &FilterSet, v: &Value) -> R<bool> {
        let (bound, pred) = match &f.node.e {
            E::SetFilter { bound, pred } => (bound, &**pred),
            _ => unreachable!(),
        };
        let c = match &bound.tuple {
            Some(t) => self.bind_tuple(t, v, &f.ctx)?,
            None => cons(bound.names.as_ref().unwrap()[0], v.clone(), &f.ctx),
        };
        self.eval_bool(pred, &c)
    }
    pub fn filter_test(&self, f: &FilterSet, v: &Value) -> R<bool> {
        self.in_state(f, || self.filter_pred(f, v))
    }
    pub fn filter_elems(&self, f: &FilterSet) -> R<Vec<Value>> {
        self.in_state(f, || {
            // Of a set that is never built, only as much is kept as TLC keeps of any set it constructs
            // (TLCGlobals.setBound): what such a filter lets through could be as large as the set.
            let most = if f.s.never_built() { 1_000_000 } else { usize::MAX };
            let mut out = Vec::new();
            match f.s.walk()? {
                Elems::Kept(es) => {
                    for x in es {
                        if self.filter_pred(f, x)? {
                            out.push(x.clone());
                        }
                    }
                }
                made => {
                    made.until(&mut |x| {
                        if self.filter_pred(f, x)? {
                            if out.len() == most {
                                return bound_err();
                            }
                            out.push(x.clone());
                        }
                        Ok(false)
                    })?;
                }
            }
            Ok(out)
        })
    }

    // ---------- ENABLED ----------
    fn enabled(&self, a: N, ctx: &C) -> R<bool> {
        self.enabled_by(ctx, &mut |c, k| self.enumerate(a, c, k))
    }
    /// ENABLED <<A>>_v for an action and subscript given separately (fairness conditions).
    pub fn enabled_angle(&self, a: N, v: N, ctx: &C) -> R<bool> {
        self.enabled_by(ctx, &mut |c, k| {
            self.enumerate(a, c, &mut || {
                if !self.unchanged_val(v, c)? {
                    return k();
                }
                Ok(())
            })
        })
    }
    /// <<A>>_v as a predicate on a pair of states in a temporal formula: `v` first, and `A` only on a
    /// step that changes it (TLC's LNAction.eval; an expression `<<A>>_v` evaluates `A` first).
    pub fn eval_angle(&self, a: N, v: N, ctx: &C) -> R<bool> {
        Ok(!self.unchanged_val(v, ctx)? && self.eval_bool(a, ctx)?)
    }
    #[allow(clippy::type_complexity)]
    fn enabled_by(&self, ctx: &C, run: &mut dyn FnMut(&C, &mut dyn FnMut() -> R<()>) -> R<()>) -> R<bool> {
        let marked: C;
        let mut ctx = ctx;
        let base = base_of(ctx);
        if let Some(b) = &base {
            if b.name != self.enabled_mark {
                // mark the instance environment the ENABLED is evaluated in (see as_var)
                let env = Rc::new(Ctx { name: self.enabled_mark, val: Bind::Val(Value::Bool(true)), next: base.clone(), base: None, env: true, let_head: false });
                marked = Some(Rc::new(Ctx { name: self.enabled_mark, val: Bind::Val(Value::Bool(true)), next: ctx.clone(), base: Some(env), env: false, let_head: false }));
                ctx = &marked;
            }
        }
        let sn = self.nxt.replace(Some(StateData::blank(self.nvars.get())));
        let (im, na, cd) = (self.init_mode.get(), self.n_assigned.get(), self.call_depth.get());
        self.init_mode.set(false);
        self.n_assigned.set(-1_000_000_000); // no all-assigned shortcut inside ENABLED
        self.in_enabled.set(self.in_enabled.get() + 1);
        let r = run(ctx, &mut || Err(Box::new(Fail::Found)));
        *self.nxt.borrow_mut() = sn;
        self.init_mode.set(im);
        self.n_assigned.set(na);
        self.call_depth.set(cd);
        self.in_enabled.set(self.in_enabled.get() - 1);
        match r {
            Ok(()) => Ok(false),
            Err(e) if matches!(*e, Fail::Found) => Ok(true),
            Err(e) => Err(e),
        }
    }

    // ---------- action / initial-predicate enumeration ----------
    /// Resolve an expression to a variable index if it denotes a variable (possibly through substitutions).
    pub fn as_var(&self, e: N, ctx: &C) -> R<i64> {
        if let Some(i) = plain_var(e, ctx) {
            return Ok(i);
        }
        let mut e = e;
        let mut ctx = ctx.clone();
        for _ in 0..100 {
            if let E::Let { defs, body } = &e.e {
                ctx = self.bind_let(defs, &ctx);
                e = body;
                continue;
            }
            let (name, r) = match &e.e {
                E::App { name, args, r, .. } if args.is_empty() => (*name, r.get()),
                _ => return Ok(-1),
            };
            match r {
                Res::Local => match self.lookup(&ctx, name)? {
                    Looked::Val(Value::Thunk(lz)) => {
                        e = lz.e;
                        ctx = lz.ctx.clone();
                        continue;
                    }
                    Looked::LetLazy(node, head) => {
                        if let Bind::LetLazy { body, .. } = &node.val {
                            e = body;
                            ctx = Some(head);
                        }
                        continue;
                    }
                    _ => return Ok(-1),
                },
                Res::Def(_) => match self.expand_app(e, &ctx)? {
                    None => return Ok(-1),
                    Some((b, c)) => {
                        e = b;
                        ctx = c;
                        continue;
                    }
                },
                Res::Decl(d) if d.is_var => {
                    let base = base_of(&ctx);
                    if let Some(bh) = &base {
                        if let Some(b) = self.env_lookup(&base, name) {
                            if bh.name == self.enabled_mark {
                                // Like TLC's context cut-off: a variable of an instantiated module that is reached from
                                // inside an ENABLED evaluated in that module stands for itself, not for the expression
                                // substituted for it, also when that is a constant (issue 140).
                                let mut sc = self.scratch.borrow_mut();
                                let key = d as *const Decl;
                                if let Some(x) = sc.iter().find(|x| x.0 == key) {
                                    return Ok(x.1 as i64);
                                }
                                let si = self.nvars.get() + sc.len();
                                sc.push((key, si));
                                return Ok(si as i64);
                            }
                            match b {
                                Value::Thunk(lz) => {
                                    e = lz.e;
                                    ctx = lz.ctx.clone();
                                    continue;
                                }
                                _ => return Ok(-1),
                            }
                        }
                    }
                    return Ok(d.idx.get() as i64);
                }
                _ => return Ok(-1),
            }
        }
        Ok(-1)
    }

    fn target_var(&self, lhs: N, ctx: &C) -> R<i64> {
        if self.init_mode.get() {
            return if matches!(lhs.e, E::App { .. }) { self.as_var(lhs, ctx) } else { Ok(-1) };
        }
        if self.nxt.borrow().is_none() || self.prime_depth.get() > 0 {
            return Ok(-1);
        }
        match &lhs.e {
            E::Op(K::Prime, a) => return self.as_var(&a[0], ctx),
            E::Let { .. } => {}
            E::App { args, .. } if args.is_empty() => {}
            _ => return Ok(-1),
        }
        // look through operator parameters bound to primed variables, e.g. Send(p, d, mem, mem')
        let mut lhs = lhs;
        let mut ctx = ctx.clone();
        for _ in 0..100 {
            match &lhs.e {
                E::Let { defs, body } => {
                    ctx = self.bind_let(defs, &ctx);
                    lhs = body;
                }
                E::App { name, args, r, .. } if args.is_empty() => match r.get() {
                    Res::Local => match self.lookup(&ctx, *name)? {
                        Looked::Val(Value::Thunk(lz)) => {
                            lhs = lz.e;
                            ctx = lz.ctx.clone();
                        }
                        Looked::LetLazy(node, head) => {
                            if let Bind::LetLazy { body, .. } = &node.val {
                                lhs = body;
                                ctx = Some(head);
                            }
                        }
                        _ => return Ok(-1),
                    },
                    Res::Def(_) => match self.expand_app(lhs, &ctx)? {
                        // a definition whose body is a primed variable (a == x')
                        None => return Ok(-1),
                        Some((b, c)) => {
                            lhs = b;
                            ctx = c;
                        }
                    },
                    _ => return Ok(-1),
                },
                _ => break,
            }
        }
        match &lhs.e {
            E::Op(K::Prime, a) => self.as_var(&a[0], &ctx),
            _ => Ok(-1),
        }
    }

    fn target_state(&self) -> StateRef {
        if self.init_mode.get() {
            self.cur.borrow().clone()
        } else {
            self.nxt.borrow().as_ref().unwrap().clone()
        }
    }

    /// Enumerate all ways of satisfying `e`, assigning unassigned target variables (primed variables in
    /// next-state mode, unprimed variables in init mode). Calls k for each satisfying (partial) assignment.
    pub fn enumerate(&self, e: N, ctx: &C, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        // Like TLC: once every variable is assigned, the remaining conjuncts are plain predicates.
        if self.n_assigned.get() == self.nvars.get() as i64 && !e.is_k(K::Cdot) {
            if self.eval_bool(e, ctx)? {
                return k();
            }
            if self.init_mode.get() {
                self.init_unsat.set(self.init_unsat.get() + 1);
            }
            return Ok(());
        }
        match &e.e {
            E::Op(kind, a) => match kind {
                K::Cdot if !cdot_enabled() => return self.fail(NO_CDOT.into(), e),
                K::Cdot => {
                    // s -(A \cdot B)-> u  iff  there is a t with  s -A-> t  and  t -B-> u
                    if !self.init_mode.get() {
                        let nv = self.nvars.get();
                        let na = self.n_assigned.get();
                        let mid = StateData::blank(nv);
                        let sn = self.nxt.replace(Some(mid.clone()));
                        self.n_assigned.set(0);
                        let mut mids: Vec<StateRef> = vec![];
                        let r = self.enumerate(&a[0], ctx, &mut || {
                            for i in 0..nv {
                                if mid.is_undef(i) {
                                    return self.fail("The first action of an action composition (\\cdot) does not completely specify the intermediate state.".into(), e);
                                }
                            }
                            mids.push(StateData::new(mid.snapshot(nv)));
                            Ok(())
                        });
                        *self.nxt.borrow_mut() = sn;
                        self.n_assigned.set(na);
                        r?;
                        if self.in_enabled.get() == 0 {
                            self.extra_generated.set(self.extra_generated.get() + mids.len() as u64);
                        }
                        let sc = self.cur.borrow().clone();
                        for t in mids {
                            *self.cur.borrow_mut() = t.clone();
                            let r = self.enumerate(&a[1], ctx, &mut || {
                                let c = self.cur.replace(sc.clone());
                                let r = k();
                                *self.cur.borrow_mut() = c;
                                r
                            });
                            *self.cur.borrow_mut() = sc.clone();
                            r?;
                        }
                        return Ok(());
                    }
                }
                K::And => return self.enum_conj(a, 0, ctx, k),
                K::Or => {
                    if self.generating() {
                        return self.gen_or(a, e.junction, ctx, k);
                    }
                    for d in a {
                        self.enumerate(d, ctx, k)?;
                    }
                    return Ok(());
                }
                K::Imp => {
                    if !self.eval_bool(&a[0], ctx)? {
                        return k();
                    }
                    return self.enumerate(&a[1], ctx, k);
                }
                K::Subseteq => {
                    let tgt = self.target_var(&a[0], ctx)?;
                    if tgt >= 0 {
                        let arr = self.target_state();
                        let tgt = tgt as usize;
                        if arr.is_undef(tgt) {
                            let sub = SetV::new(SetK::Subset(self.eval_set(&a[1], ctx)?));
                            if self.generating() {
                                return self.gen_assign(&arr, tgt, &sub, k);
                            }
                            let es = sub.walk()?;
                            self.n_assigned.set(self.n_assigned.get() + 1);
                            let mut r = Ok(());
                            match es {
                                Elems::Kept(es) => {
                                    for x in es {
                                        arr.set(tgt, x.clone());
                                        r = k();
                                        if r.is_err() {
                                            break;
                                        }
                                    }
                                }
                                made => {
                                    r = made
                                        .until(&mut |x| {
                                            arr.set(tgt, x.clone());
                                            k()?;
                                            Ok(false)
                                        })
                                        .map(|_| ())
                                }
                            }
                            arr.set(tgt, Value::Undef);
                            self.n_assigned.set(self.n_assigned.get() - 1);
                            return r;
                        }
                    }
                }
                K::If => {
                    return if self.eval_bool(&a[0], ctx)? { self.enumerate(&a[1], ctx, k) } else { self.enumerate(&a[2], ctx, k) };
                }
                K::Eq => {
                    let tgt = self.target_var(&a[0], ctx)?;
                    if tgt >= 0 {
                        let arr = self.target_state();
                        let tgt = tgt as usize;
                        if arr.is_undef(tgt) {
                            let v = self.eval(&a[1], ctx)?;
                            let v = self.settle(v)?;
                            arr.set(tgt, v);
                            self.n_assigned.set(self.n_assigned.get() + 1);
                            let r = k();
                            arr.set(tgt, Value::Undef);
                            self.n_assigned.set(self.n_assigned.get() - 1);
                            return r;
                        }
                    }
                }
                K::In => {
                    let tgt = self.target_var(&a[0], ctx)?;
                    if tgt >= 0 {
                        let arr = self.target_state();
                        let tgt = tgt as usize;
                        if arr.is_undef(tgt) {
                            let s = self.init_set(&a[1], ctx)?;
                            if self.generating() {
                                return self.gen_assign(&arr, tgt, &s, k);
                            }
                            // The filter of a set that is never built is not built here either, as in TLC
                            // (SetPredValue.elements): each element of that set is tested as it comes,
                            // with the variable unassigned as it is when a filter is enumerated first.
                            let test = s.unbuilt_filter();
                            let es = match test {
                                Some(f) => f.s.walk()?,
                                None => s.walk()?,
                            };
                            self.n_assigned.set(self.n_assigned.get() + 1);
                            let mut r = Ok(());
                            match (es, test) {
                                (Elems::Kept(es), None) => {
                                    for x in es {
                                        arr.set(tgt, self.settle(x.clone())?);
                                        r = k();
                                        if r.is_err() {
                                            break;
                                        }
                                    }
                                }
                                (es, _) => {
                                    r = es
                                        .until(&mut |x| {
                                            if let Some(f) = test {
                                                arr.set(tgt, Value::Undef);
                                                if !self.filter_test(f, x)? {
                                                    return Ok(false);
                                                }
                                            }
                                            arr.set(tgt, self.settle(x.clone())?);
                                            k()?;
                                            Ok(false)
                                        })
                                        .map(|_| ())
                                }
                            }
                            arr.set(tgt, Value::Undef);
                            self.n_assigned.set(self.n_assigned.get() - 1);
                            return r;
                        }
                    }
                }
                K::Unchanged => {
                    if !self.init_mode.get() {
                        return self.enum_unchanged(&a[0], ctx, k);
                    }
                }
                K::BoxAct => {
                    if !self.init_mode.get() {
                        self.enumerate(&a[0], ctx, k)?;
                        return self.enum_unchanged(&a[1], ctx, k);
                    }
                }
                K::AngleAct => {
                    if !self.init_mode.get() {
                        return self.enumerate(&a[0], ctx, &mut || {
                            if !self.unchanged_val(&a[1], ctx)? {
                                return k();
                            }
                            Ok(())
                        });
                    }
                }
                _ => {}
            },
            E::Quant { forall, bounds, body } => {
                let body: N = body;
                if !*forall && self.generating() {
                    return self.gen_exists(bounds, body, ctx, k);
                }
                if !*forall {
                    self.walk_bindings(bounds, ctx, &mut |c| {
                        self.enumerate(body, c, k)?;
                        Ok(false)
                    })?;
                    return Ok(());
                }
                // \A is a conjunction over all bindings
                let mut ctxs: Vec<C> = vec![];
                self.for_bindings(bounds, ctx, &mut |c| {
                    ctxs.push(c.clone());
                    Ok(false)
                })?;
                fn go(ev: &Evaluator, body: N, ctxs: &[C], i: usize, k: &mut dyn FnMut() -> R<()>) -> R<()> {
                    if i == ctxs.len() {
                        return k();
                    }
                    ev.enumerate(body, &ctxs[i], &mut || go(ev, body, ctxs, i + 1, &mut *k))
                }
                return go(self, body, &ctxs, 0, k);
            }
            E::Case { arms, other } => {
                if self.generating() {
                    // TLC's generator has no CASE: java.lang.UnsupportedOperationException
                    return Err(Box::new(Fail::Check { status: "generate-case", message: "Probabilistic evaluation of next-state relation not implemented for CASE yet.".into() }));
                }
                for (c, x) in arms {
                    if self.eval_bool(c, ctx)? {
                        return self.enumerate(x, ctx, k);
                    }
                }
                if let Some(o) = other {
                    return self.enumerate(o, ctx, k);
                }
                return self.fail("Attempted to evaluate a CASE expression in which none of the conditions were true.".into(), e);
            }
            E::Let { defs, body } => return self.enumerate(body, &self.bind_let(defs, ctx), k),
            E::App { .. } => {
                if let Some((b, c)) = self.expand_app(e, ctx)? {
                    return self.enumerate(b, &c, k);
                }
            }
            E::FnApp { f, args } => {
                // TLC enters the body of a lazily evaluated (recursive) function
                let fv = if self.kl.get() != 0 { self.fn_operand_kl(f, ctx)? } else { self.eval_fn_operand(f, ctx)? };
                if let Value::LazyFcn(lf) = &fv {
                    let arg = if args.len() == 1 {
                        self.eval(&args[0], ctx)?
                    } else {
                        let mut t = Vec::with_capacity(args.len());
                        for x in args {
                            t.push(self.eval(x, ctx)?);
                        }
                        Value::Tuple(TupleV::rc(t))
                    };
                    let c = lf.bind(self, &arg)?;
                    return self.enumerate(lf.body(), &c, k);
                }
            }
            _ => {}
        }
        if self.eval_bool(e, ctx)? {
            return k();
        }
        Ok(())
    }

    /// `-generate`, while the successors of an action are enumerated (not under ENABLED, which TLC
    /// evaluates as always).
    #[inline]
    fn generating(&self) -> bool {
        self.gen.get() && self.in_enabled.get() == 0 && !self.init_mode.get()
    }

    pub fn gen_below(&self, n: usize) -> usize {
        let mut x = self.rng.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng.set(x);
        ((x.wrapping_mul(0x2545F4914F6CDD1D) as u128 * n as u128) >> 64) as usize
    }

    /// One of the primes TLC takes the stride of a random order from.
    pub fn gen_prime(&self) -> usize {
        let primes = gen_primes();
        primes[self.gen_below(primes.len())] as usize
    }

    /// `-generate`: the disjuncts in a random order (from a random one on, by a stride that is a random
    /// prime, as TLC goes through them), until one has given the successor. A chain of infix `\/` is
    /// kept as one node here but is nested to the left in TLC, which chooses between the last disjunct
    /// and all the others first: `a \/ b \/ c` gives `c` half of the time.
    fn gen_or(&self, items: &'static [Node], junction: bool, ctx: &C, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        let n = items.len();
        let chain = n > 2 && !junction;
        let alen = if chain { 2 } else { n };
        let mut i = self.gen_below(alen);
        let stride = self.gen_prime();
        for _ in 0..alen {
            match (chain, i) {
                (true, 0) => self.gen_or(&items[..n - 1], false, ctx, k)?,
                (true, _) => self.enumerate(&items[n - 1], ctx, k)?,
                _ => self.enumerate(&items[i], ctx, k)?,
            }
            if self.gen_found.get() {
                break;
            }
            i = (i + stride) % alen;
        }
        Ok(())
    }

    /// The elements of the set of a bound of `gen_exists`. An error is located at the bound, but
    /// not that of a set TLC cannot count, which it raises without an expression.
    fn gen_elems<'a>(&self, s: &'a SetV, set: N) -> R<GenElems<'a>> {
        match GenElems::of(s) {
            Err(e) if count_msg(&e).is_some() => Err(e),
            r => self.at_node(r, set),
        }
    }

    /// `-generate`: `\E` with the values of each bound variable in a random order (`GenOrder`), the
    /// first variable changing fastest, until one binding has given the successor. Each set is
    /// evaluated once, as for any `\E` (it may print or count), and no binding is made before its turn.
    fn gen_exists(&self, bounds: &'static [Bound], body: N, ctx: &C, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        let mut sets: Vec<Rc<SetV>> = Vec::with_capacity(bounds.len());
        for b in bounds {
            match &b.set {
                Some(set) => sets.push(self.eval_set(set, ctx)?),
                None => return eval_err("TLC cannot handle unbounded quantification.".into()),
            }
        }
        // one entry for each bound variable or tuple of them: its name or names, and the elements
        let mut vars: Vec<(Option<Name>, Option<&'static [Name]>, GenElems)> = vec![];
        for (b, s) in bounds.iter().zip(&sets) {
            let set = b.set.as_ref().unwrap();
            match (&b.tuple, &b.names) {
                (Some(t), _) => vars.push((None, Some(t), self.gen_elems(s, set)?)),
                (None, names) => {
                    for nm in names.iter().flatten() {
                        vars.push((Some(*nm), None, self.gen_elems(s, set)?));
                    }
                }
            }
        }
        if vars.iter().any(|v| v.2.len() == 0) {
            return Ok(());
        }
        // (an order comes round again after all its indices: `at` counts them)
        let mut orders: Vec<GenOrder> = vars.iter().map(|v| GenOrder::new(self, v.2.len())).collect();
        let mut index: Vec<usize> = orders.iter_mut().map(|o| o.next()).collect();
        let mut at = vec![0usize; vars.len()];
        loop {
            let mut c = ctx.clone();
            for (j, (name, tuple, es)) in vars.iter().enumerate().rev() {
                let x = es.get(index[j]);
                c = match tuple {
                    Some(t) => self.bind_tuple(t, &x, &c)?,
                    None => cons(name.unwrap(), x, &c),
                };
            }
            self.enumerate(body, &c, k)?;
            if self.gen_found.get() {
                return Ok(());
            }
            let mut j = 0;
            loop {
                index[j] = orders[j].next();
                at[j] += 1;
                if at[j] < vars[j].2.len() {
                    break;
                }
                at[j] = 0;
                j += 1;
                if j == vars.len() {
                    return Ok(());
                }
            }
        }
    }

    /// `-generate`: `x' \in S` with the elements of `S` in a random order (`GenOrder`), until one has
    /// given the successor. When none does, TLC goes through `S` once more in its usual order; that
    /// pass is made here too, by index, so that a set the random pass did not build is not built for it.
    fn gen_assign(&self, arr: &StateRef, tgt: usize, s: &SetV, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        let test = s.unbuilt_filter();
        let es = GenElems::of(match test {
            Some(f) => &f.s,
            None => s,
        })?;
        let mut order = GenOrder::new(self, es.len());
        self.n_assigned.set(self.n_assigned.get() + 1);
        let mut one = |x: Value| -> R<()> {
            if let Some(f) = test {
                arr.set(tgt, Value::Undef);
                if !self.filter_test(f, &x)? {
                    return Ok(());
                }
            }
            arr.set(tgt, self.settle(x)?);
            k()
        };
        let mut r = Ok(());
        for _ in 0..es.len() {
            r = one(es.get(order.next()));
            if r.is_err() || self.gen_found.get() {
                break;
            }
        }
        if r.is_ok() && !self.gen_found.get() {
            for i in 0..es.len() {
                r = one(es.get(i));
                if r.is_err() {
                    break;
                }
            }
        }
        arr.set(tgt, Value::Undef);
        self.n_assigned.set(self.n_assigned.get() - 1);
        r
    }

    pub(crate) fn enum_conj(&self, items: &'static [Node], i: usize, ctx: &C, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        if i == items.len() {
            return k();
        }
        if i == items.len() - 1 {
            return self.enumerate(&items[i], ctx, k);
        }
        self.enumerate(&items[i], ctx, &mut || self.enum_conj(items, i + 1, ctx, &mut *k))
    }

    fn enum_unchanged(&self, e: N, ctx: &C, k: &mut dyn FnMut() -> R<()>) -> R<()> {
        if let E::Op(K::Tuple, items) = &e.e {
            // The usual shape, a tuple of variables: one pass instead of a continuation per variable.
            // anabasis: support arbitrarily many variables and variable indices >= 64 (not capped at 32/64).
            let mut small = [0u32; 32];
            let mut big: Vec<u32> = Vec::new();
            let mut plain = true;
            if items.len() <= 32 {
                for (j, it) in items.iter().enumerate() {
                    match plain_var(it, ctx) {
                        Some(i) => small[j] = i as u32,
                        None => {
                            plain = false;
                            break;
                        }
                    }
                }
            } else {
                big.reserve(items.len());
                for it in items {
                    match plain_var(it, ctx) {
                        Some(i) => big.push(i as u32),
                        None => {
                            plain = false;
                            break;
                        }
                    }
                }
            }
            if plain {
                let nxt = self.nxt.borrow().as_ref().unwrap().clone();
                let cur = self.cur.borrow().clone();
                let ids: &[u32] = if items.len() <= 32 { &small[..items.len()] } else { &big };
                // Nearly always: distinct variables, none assigned yet, all defined. Copy them over in one go.
                let max_idx = ids.iter().copied().max().unwrap_or(0) as usize;
                let distinct = if max_idx < 64 {
                    let mut seen: u64 = 0;
                    ids.iter().all(|&i| {
                        let fresh = seen & (1u64 << i) == 0;
                        seen |= 1u64 << i;
                        fresh
                    })
                } else {
                    let mut seen = vec![0u64; (max_idx / 64) + 1];
                    ids.iter().all(|&i| {
                        let w = (i as usize) / 64;
                        let bit = 1u64 << ((i as usize) % 64);
                        let fresh = seen[w] & bit == 0;
                        seen[w] |= bit;
                        fresh
                    })
                };
                if distinct && !Rc::ptr_eq(&nxt, &cur) && nxt.can_fill(&cur, ids) {
                    nxt.fill(&cur, ids);
                    drop(cur);
                    self.st_touch.set(self.st_touch.get() + ids.len() as u64);
                    self.n_assigned.set(self.n_assigned.get() + ids.len() as i64);
                    let r = k();
                    for &i in ids.iter().rev() {
                        nxt.clear(i as usize);
                    }
                    self.n_assigned.set(self.n_assigned.get() - ids.len() as i64);
                    return r;
                }
                let mut set: Vec<u32> = Vec::new(); // the items assigned here
                let mut r: R<()> = Ok(());
                let mut go_on = true;
                for (j, it) in items.iter().enumerate() {
                    let idx = ids[j] as usize;
                    if nxt.is_undef(idx) {
                        let v = cur.get(idx);
                        self.st_touch.set(self.st_touch.get() + 1);
                        if matches!(v, Value::Undef) {
                            r = self.at_node(undefined_ident(self.var_names.borrow().get(idx).copied().unwrap_or(self.at)), it);
                            go_on = false;
                            break;
                        }
                        nxt.set(idx, v);
                        self.n_assigned.set(self.n_assigned.get() + 1);
                        set.push(ids[j]);
                    } else {
                        match val_eq(&nxt.get(idx), &cur.get(idx)) {
                            Ok(true) => {}
                            Ok(false) => {
                                go_on = false;
                                break;
                            }
                            Err(e) => {
                                r = Err(e);
                                go_on = false;
                                break;
                            }
                        }
                    }
                }
                drop(cur);
                if go_on {
                    r = k();
                }
                for &i in set.iter().rev() {
                    nxt.clear(i as usize);
                }
                self.n_assigned.set(self.n_assigned.get() - set.len() as i64);
                return r;
            }
            fn go(ev: &Evaluator, items: &'static [Node], i: usize, ctx: &C, k: &mut dyn FnMut() -> R<()>) -> R<()> {
                if i == items.len() {
                    return k();
                }
                ev.enum_unchanged(&items[i], ctx, &mut || go(ev, items, i + 1, ctx, &mut *k))
            }
            return go(self, items, 0, ctx, k);
        }
        if let E::App { args, r, .. } = &e.e {
            // a name for a tuple of variables (UNCHANGED vars): straight to the tuple
            if let (Res::Def(d), true) = (r.get(), args.is_empty()) {
                let d = d.over.get().unwrap_or(d);
                if d.builtin.get().is_none() && d.inst.is_none() && d.params.is_empty() {
                    if let Some(body) = d.body.get() {
                        if matches!(body.e, E::Op(K::Tuple, _)) {
                            return self.enum_unchanged(body, &base_of(ctx), k);
                        }
                    }
                }
            }
        }
        // As TLC's processUnchanged: a variable, also behind a LET, a name or a substitution, is assigned; a
        // name without arguments is expanded; anything else (an operator with arguments, a LET or an
        // instance's operator that is not a variable) is compared with its value in the next state.
        if let E::App { .. } | E::Let { .. } = &e.e {
            let idx = self.as_var(e, ctx)?;
            if idx >= 0 {
                let idx = idx as usize;
                let nxt = self.nxt.borrow().as_ref().unwrap().clone();
                let nv = self.nvars.get();
                if nxt.is_undef(idx) {
                    let v = if idx >= nv { self.eval(e, ctx)? } else { self.cur.borrow().get(idx) };
                    self.st_touch.set(self.st_touch.get() + 1);
                    if matches!(v, Value::Undef) {
                        return self.at_node(undefined_ident(self.var_names.borrow().get(idx).copied().unwrap_or(self.at)), e);
                    }
                    nxt.set(idx, v);
                    self.n_assigned.set(self.n_assigned.get() + 1);
                    let r = k();
                    nxt.set(idx, Value::Undef);
                    self.n_assigned.set(self.n_assigned.get() - 1);
                    return r;
                }
                let old = if idx >= nv { self.eval(e, ctx)? } else { self.cur.borrow().get(idx) };
                if val_eq(&nxt.get(idx), &old)? {
                    return k();
                }
                return Ok(());
            }
        }
        if let E::App { args, r, .. } = &e.e {
            let inst = matches!(r.get(), Res::Def(d) if d.over.get().unwrap_or(d).inst.is_some());
            if args.is_empty() && !inst {
                if let Some((b, c)) = self.expand_app(e, ctx)? {
                    return self.enum_unchanged(b, &c, k);
                }
            }
        }
        if self.unchanged_val(e, ctx)? {
            return k();
        }
        Ok(())
    }

    pub fn random(&self) -> f64 {
        // xorshift64*; only used by RandomElement and the Randomization module
        worker_impure("a random choice (RandomElement or the Randomization module)");
        let mut x = self.rng.get();
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng.set(x);
        (x.wrapping_mul(0x2545F4914F6CDD1D) >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// The guard of `Evaluator::plan_scope`.
pub struct PlanRun<'a>(&'a Evaluator, u64);
impl Drop for PlanRun<'_> {
    fn drop(&mut self) {
        self.0.plan_run.set(self.1);
    }
}

