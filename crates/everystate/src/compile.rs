//! A compiled form of actions, invariants and state constraints (the default; EVERYSTATE_EVAL=tree turns it off); the tree-walker of eval.rs stays
//! the reference.
//!
//! Before the search each top-level action, each invariant and each CONSTRAINT is turned into a tree of closures:
//! identifiers are resolved to what they denote (a state variable's index, a slot of a frame, a constant),
//! applications of definitions with value parameters are inlined, and the enumerator's work (which
//! conjunct assigns which primed variable, which leave variables unchanged, where the branches are) is
//! decided once instead of being rediscovered for every state. Nothing is memoised across states.
//!
//! The rules that keep it equal to the tree-walker:
//! * Whatever the compiler does not handle is compiled to a *fallback*: the expression is evaluated by the
//!   tree-walker in a context rebuilt from the frame. Coverage is a matter of speed only.
//! * A parameter of an inlined definition is bound by name: every use evaluates the argument where it is
//!   used (so an unused argument is never evaluated, as with the tree-walker's thunks); the value is kept
//!   for the rest of the call when the argument is a state-level expression.
//! * The compiled code only has to be right when it succeeds. If it fails in any way, what it produced
//!   for the action (or invariant) is discarded and the tree-walker evaluates it again from the start, so
//!   error messages, locations and precedence are the tree-walker's by construction. For that to be
//!   sound, an action that may reach an operator with an effect (printing, TLCSet, random choice, I/O, a
//!   new string) is not compiled at all.
use crate::ast::*;
use crate::eval::*;
use crate::intern::*;
use crate::modules::{for_children, level_of, tail_fn, BFn, Builtin, Def};
use crate::stepcache::{self as sc_, DOp, Loc, Table, Write};
use crate::value::*;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

#[derive(Clone, Copy)]
pub struct Cx<'a> {
    pub ev: &'a Evaluator,
    /// the frame: bound variables, values of by-name parameters and LET definitions, `@`
    pub f: &'a StateData,
    pub cur: &'a StateData,
    /// the next state being assigned (the blank state for an invariant)
    pub nxt: &'a StateData,
    pub nv: i64,
    pub fallbacks: &'a Cell<u64>,
    /// the step cache (stepcache.rs), when it is on; `rec_on` while a unit's evaluation is being recorded
    pub cache: Option<&'a RefCell<Table>>,
    pub rec_on: &'a Cell<bool>,
    pub rec: &'a RefCell<Rec>,
    pub cache_always: bool,
    pub meas: &'a Meas,
    /// the ids of the current state's variables (`hashcons`; `NOT_INTERNED` for a value that is not
    /// interned), for the step cache; empty when not known
    pub cur_ids: &'a [crate::hashcons::Id],
    /// where successors go as rows of ids, when the caller collects them so (a step-cache hit then adds
    /// its rows directly instead of handing each successor to the continuation)
    pub out: Option<&'a RefCell<sc_::Rows>>,
    /// when the action runs on ids (`Skel`): builds the current state's values in `cur` and sets the
    /// evaluator's state, the first time something needs them
    pub vals: Option<&'a dyn Fn()>,
    /// a successor found from a step-cache entry is fingerprinted there, and dropped when it is a known
    /// state
    pub fpx: Option<&'a FpCtx<'a>>,
    /// inside a call of a recursive definition (`RecFn`): the call, and the caller's `Cx`, in which the
    /// arguments are evaluated
    call: Option<(&'a Call, &'a Cx<'a>)>,
}
/// What fingerprinting a successor from its parent's ids needs (see `Checker::row_fingerprint`).
pub struct FpCtx<'a> {
    pub seen: &'a crate::checker::FpSet,
    pub ids: crate::hashcons::Local,
    /// the parent's word and term per variable, and the sum of the terms
    pub words: &'a [u64],
    pub terms: &'a [u64],
    pub sum: u64,
    /// EVERYSTATE_VERIFY_DELTAS (see `verify_delta`)
    pub verify: bool,
}

/// The top of an action as it runs on ids (RFD0002): disjunctions, existential quantifiers over one
/// variable, LETs and inlined definitions above the units. A state whose units all hit is expanded
/// without building any of its values.
enum Skel {
    Or(Vec<Skel>),
    Exists {
        slot: usize,
        dom: Dom,
        body: Box<Skel>,
        /// the quantifier as compiled, for a domain that cannot be taken on ids
        run: Rc<AE>,
    },
    /// entering a LET or an inlined definition: what is done on values before its body
    Pre { ops: Vec<PreOp>, body: Box<Skel> },
    Unit(Rc<UnitNode>),
}
/// Where an existential quantifier of a skeleton takes its values from.
enum Dom {
    /// a set that does not depend on the state or on any bound variable: evaluated once
    Const { set: Rc<CE>, ids: OnceCell<Option<Box<[crate::hashcons::Id]>>> },
    /// `DOMAIN v`, `v` a variable
    Domain(usize),
}
/// A unit (see `Comp::unit`): what it depends on besides the state, and its compiled code.
struct UnitNode {
    id: u64,
    /// the slots of the variables bound by the quantifiers above it
    bound: Vec<usize>,
    /// slots of by-name bindings, computed again inside it when it is recorded
    clear: Vec<usize>,
    inner: AE,
    stat: Rc<UnitStat>,
    n: N,
}
/// A step of the way from the top of a skeleton to a unit, replayed on values when the unit needs them.
#[derive(Clone, Copy)]
enum Step<'a> {
    Bind(usize, crate::hashcons::Id),
    Pre(&'a [PreOp]),
}
/// The steps from the top of a skeleton to where it is being run. (A skeleton deeper than this has none.)
const PATH_MAX: usize = 24;
struct Path<'a> {
    n: usize,
    /// (the first `n` are set: an action runs its skeleton once per state, and this is not cleared)
    a: [std::mem::MaybeUninit<Step<'a>>; PATH_MAX],
}
impl<'a> Path<'a> {
    #[inline]
    fn new() -> Path<'a> {
        Path { n: 0, a: [std::mem::MaybeUninit::uninit(); PATH_MAX] }
    }
    #[inline]
    fn push(&mut self, s: Step<'a>) {
        self.a[self.n].write(s);
        self.n += 1;
    }
    #[inline]
    fn pop(&mut self) {
        self.n -= 1;
    }
    #[inline]
    fn steps(&self) -> impl Iterator<Item = &Step<'a>> {
        // SAFETY: the first `n` steps were written by `push`
        self.a[..self.n].iter().map(|s| unsafe { s.assume_init_ref() })
    }
}
impl Skel {
    fn depth(&self) -> usize {
        match self {
            Skel::Or(items) => items.iter().map(Skel::depth).max().unwrap_or(0),
            Skel::Exists { body, .. } | Skel::Pre { body, .. } => 1 + body.depth(),
            Skel::Unit(_) => 0,
        }
    }
}

/// Runs a skeleton on the current state's ids (see `Plans::run_skel`).
fn skel_run<'s>(sk: &'s Skel, cx: &Cx, path: &mut Path<'s>, bids: &mut SmallIds, k: &mut dyn FnMut() -> R<()>) -> R<()> {
    match sk {
        Skel::Or(items) => {
            for it in items {
                skel_run(it, cx, path, bids, k)?;
            }
            Ok(())
        }
        Skel::Pre { ops, body } => {
            path.push(Step::Pre(ops));
            let r = skel_run(body, cx, path, bids, k);
            path.pop();
            r
        }
        Skel::Exists { slot, dom, body, run } => {
            use crate::hashcons as hc;
            let n0 = bids.n;
            let each = |x: crate::hashcons::Id, path: &mut Path<'s>, bids: &mut SmallIds, k: &mut dyn FnMut() -> R<()>| -> R<()> {
                // (a skeleton has at most PATH_MAX steps, so its bound variables fit)
                bids.push(x);
                path.push(Step::Bind(*slot, x));
                let r = skel_run(body, cx, path, bids, k);
                path.pop();
                bids.n = n0;
                r
            };
            match dom {
                Dom::Domain(var) => {
                    let d = cx.cache.and_then(|t| t.borrow().domain_ids(cx.cur_ids[*var]));
                    if let Some(d) = d {
                        for &x in d.iter() {
                            each(x, path, bids, k)?;
                        }
                        return Ok(());
                    }
                }
                Dom::Const { set, ids } => {
                    let got = ids.get_or_init(|| {
                        on_values(cx, path);
                        let s = as_set(set(cx).ok()?).ok()?;
                        if let SetK::Interval(lo, hi) = &s.k {
                            return (*lo..=*hi).map(|i| hc::id(&Value::Int(i))).collect();
                        }
                        // (a set too large to keep is walked by the quantifier as compiled)
                        if s.walked().ok()?.is_some() {
                            return None;
                        }
                        s.elems().ok()?.iter().map(hc::id).collect()
                    });
                    if let Some(xs) = got {
                        for &x in xs.iter() {
                            each(x, path, bids, k)?;
                        }
                        return Ok(());
                    }
                }
            }
            // (the quantifier as compiled says what this domain is, or what is wrong with it)
            on_values(cx, path);
            run(cx, k)
        }
        Skel::Unit(u) => {
            let table = cx.cache.expect("a skeleton runs with the step cache on");
            if !use_cache(cx, &u.stat) {
                on_values(cx, path);
                return (u.inner)(cx, k);
            }
            unit_cached(cx, k, table, u, bids.as_slice(), &|| on_values(cx, path))
        }
    }
}
/// The state's values in `cur`, the evaluator's state set, and the frame as the closures above the
/// current point of the skeleton would have left it.
fn on_values(cx: &Cx, path: &Path) {
    if let Some(v) = cx.vals {
        v();
    }
    for st in path.steps() {
        match st {
            Step::Bind(slot, x) => cx.f.set(*slot, crate::hashcons::value(*x)),
            Step::Pre(ops) => run_pre(ops, cx),
        }
    }
}
/// What the evaluation of a unit read and did, noted for the step cache.
#[derive(Default)]
pub struct Rec {
    reads: Vec<(Loc, Value)>,
    /// something happened that an entry cannot describe
    bad: bool,
    /// per variable: the changes that turn the parent's value into the value now assigned (None: the value
    /// was computed some other way)
    delta: Vec<Option<Vec<DOp>>>,
    succs: Vec<Vec<Write>>,
}
/// A program that, for an expression known to compute a change of one variable's value, produces the
/// changes instead of the value (false: not expressible this time).
type DProg = dyn Fn(&Cx, &mut Vec<DOp>) -> R<bool>;
#[derive(Clone)]
struct DShape {
    var: usize,
    /// the expression is the variable itself
    direct: bool,
    prog: Rc<DProg>,
}
/// The parent's value of a variable after the changes; None when one of them cannot be applied.
fn apply_ops(cx: &Cx, parent: &Value, ops: &[DOp], n: N) -> Option<Value> {
    let mut v = parent.clone();
    for op in ops {
        v = match op {
            DOp::Bag { e, plus } => crate::stdlib::bag_one(&v, e, *plus)?,
            DOp::Set { e, add } => match &v {
                Value::Set(s) => set_one(s, e, *add)?,
                _ => return None,
            },
            DOp::Exc { path, v: nv } => {
                let mut hit = false;
                let r = cx
                    .ev
                    .except_with(
                        v,
                        path,
                        0,
                        &mut |_| {
                            hit = true;
                            Ok(nv.clone())
                        },
                        n,
                    )
                    .ok()?;
                if !hit {
                    return None;
                }
                r
            }
        };
    }
    Some(v)
}
fn uses_at(n: N) -> bool {
    if matches!(n.e, E::At) {
        return true;
    }
    let mut r = false;
    for_children(n, &mut |c| {
        if !r && uses_at(c) {
            r = true;
        }
    });
    r
}
type CE = Box<dyn Fn(&Cx) -> R<Value>>;
/// The most copies a bag added to a variable's bag may have for the step cache to record the addition as
/// changes (`Comp::builtin`, B (+) C).
const BAG_DELTA_MAX: i64 = 64;
type AE = Box<dyn Fn(&Cx, &mut dyn FnMut() -> R<()>) -> R<()>>;

#[cold]
fn bail<T>() -> R<T> {
    // any failure: the caller discards the compiled attempt and asks the tree-walker
    eval_err(String::new())
}

// ---------- scopes: what the tree-walker's context would be ----------
struct Sc {
    k: ScK,
    next: Option<Rc<Sc>>,
}
enum ScK {
    /// the bottom: the context the tree-walker starts from (an action's own context, or none)
    Root(C),
    Slot { name: Name, slot: usize },
    At { slot: usize },
    /// a value parameter of an inlined definition, bound to an argument of the call
    Arg { name: Name, node: N, sc: Rc<Sc>, bd: ArgBd },
    /// one definition of a LET group; `below` is the scope under the whole group
    /// (`root`: the definition is part of the context the action starts from, see `root_scope`)
    Let { d: &'static DefNode, defs: &'static [LetDef], below: Rc<Sc>, head: bool, cache: usize, ce: RefCell<Option<(Rc<CE>, bool, bool)>>, root: bool },
    /// a value bound in the context the action starts from
    RootVal { name: Name, v: Value },
    /// parameter `idx` of a recursive definition compiled as a function (`RecFn`): its value is kept in
    /// `slot` of the call's frame once computed, and the tree-walker's thunk for it in `thunk` once a
    /// fallback needed one
    Param { name: Name, idx: usize, slot: usize, thunk: usize },
}
enum ArgBd {
    Const(Value),
    /// `stable`: the value cannot change while the binding lives (no dependence on the next state)
    /// `lazy`: what a use as the function of `f[x]` evaluates, when that is not `ce` (see `Comp::lazy_arg`)
    /// `rec`: evaluating it may call a recursive definition (see `Comp::rec_seen`)
    ByName { ce: Rc<CE>, lazy: Option<Rc<CE>>, cache: Option<usize>, stable: bool, rec: bool },
}
/// A call of a recursive definition: its arguments, compiled in the caller's scope `sc`.
struct Call {
    args: Vec<CallArg>,
    sc: Rc<Sc>,
}
struct CallArg {
    node: N,
    ce: CE,
    lazy: Option<Rc<CE>>,
}
/// A definition that can apply itself again (RECURSIVE), compiled once as a function: every call
/// evaluates the body in a frame of its own. A parameter is evaluated in the caller's frame the first
/// time the body uses it and kept for the rest of the call, as the tree-walker's thunk is. Only for a
/// definition that cannot prime or assign, so that a value once computed stays right.
struct RecFn {
    /// (set when the body is compiled, which is after the calls inside it are)
    body: OnceCell<CE>,
    nslots: Cell<usize>,
    /// frames not in use, all slots cleared
    pool: RefCell<Vec<StateRef>>,
    /// (set with the body) the definition as a loop over a set, when it has that shape
    fold: OnceCell<Fold>,
}
/// A recursive definition that takes the elements of a set one at a time,
///   `Op(.., S, ..) == IF S = {} THEN base ELSE LET x == CHOOSE x \in S : TRUE IN item + Op(.., S \ {x}, ..)`
/// (for `+` any operator of two values that a standard module implements, such as `-`, `*`, `\o` and
/// `Append`, but not one of the language's own, such as `\cup`; the call on either side, the other
/// parameters passed on as they are, `S` not used elsewhere), evaluated as the loop it is: `item` for
/// each element in the set's order, which is the order CHOOSE takes them in, `base`, and the operator
/// from the last element back. No smaller set is built and no frame is taken per element. The parts are
/// evaluated in the order and at the depths (`DEPTH_MAX`) of the calls they stand for.
struct Fold {
    /// `S`, as a use of the parameter evaluates it
    set: CE,
    /// the slot of `x`
    x: usize,
    base: CE,
    item: CE,
    op: &'static Builtin,
    /// the call is the left operand
    call_left: bool,
    /// `item` is `f[x]` with `f` another parameter (`Sum(f, S)`)
    map: Option<FoldMap>,
    /// a vector for the items, so that a call need not make one
    spare: Cell<Vec<Value>>,
}
/// The item `f[x]` of a `Fold`, `f` a parameter: what the compiled application does (`E::FnApp` in
/// `expr0`), with the function read once for the call, where the parameter's slot would give the same
/// for every element, and the element applied to from where the set has it instead of through `x`.
struct FoldMap {
    /// `f` as the function of `f[x]` (`Comp::param`, lazy)
    f: CE,
    n: N,
    pts: FnPts,
    last: RefCell<Option<(usize, Rc<FnPt>)>>,
}
impl Fold {
    /// The value of the call whose frame is `cx.f`, entered at depth `cd`. `body`: the definition as
    /// compiled, for an `S` that is not a set with its elements at hand.
    fn run(&self, cx: &Cx, body: &CE, cd: u32) -> R<Value> {
        let s = match (self.set)(cx)? {
            Value::Set(s) if s.reducible() => s,
            _ => return body(cx),
        };
        let es = s.elems()?;
        // (the call for the empty set at the end is this many calls further in)
        if cd as usize + es.len() > DEPTH_MAX as usize {
            return bail();
        }
        // (the function of a `FoldMap`: evaluated by the first item, as the parameter is)
        let fv: OnceCell<Value> = OnceCell::new();
        let at = |i: usize| -> R<Value> {
            cx.ev.call_depth.set(cd + i as u32);
            let Some(m) = &self.map else {
                cx.f.set(self.x, es[i].clone());
                return (self.item)(cx);
            };
            let fv = match fv.get() {
                Some(v) => v,
                None => {
                    let _ = fv.set((m.f)(cx)?);
                    fv.get().unwrap()
                }
            };
            let v = match fv {
                Value::LazyFcn(lf) => apply_lazy(cx, lf, &es[i], &m.pts, &m.last)?,
                _ => cx.ev.apply_fcn(fv, &es[i], Some(m.n))?,
            };
            if let Value::LazyFcn(lf) = &v {
                return lf.force(cx.ev);
            }
            Ok(v)
        };
        let base = || {
            cx.ev.call_depth.set(cd + es.len() as u32);
            (self.base)(cx)
        };
        if self.call_left {
            // Op(.., S \ {x}, ..) + item: the innermost call first
            let mut acc = base()?;
            for i in (0..es.len()).rev() {
                let v = at(i)?;
                acc = apply2(cx, self.op, acc, v)?;
            }
            return Ok(acc);
        }
        // (taken while it is in use: an item may call the definition again)
        let mut items = self.spare.take();
        items.clear();
        items.reserve(es.len());
        for i in 0..es.len() {
            items.push(at(i)?);
        }
        let mut acc = base()?;
        while let Some(v) = items.pop() {
            acc = apply2(cx, self.op, v, acc)?;
        }
        self.spare.set(items);
        Ok(acc)
    }
}
/// `x op y` for a builtin operator of two values, as its compiled application computes it (`Comp::builtin`).
#[inline]
fn apply2(cx: &Cx, op: &'static Builtin, x: Value, y: Value) -> R<Value> {
    if let (1 | 2, Value::Int(a), Value::Int(b)) = (op.arith, &x, &y) {
        let r = if op.arith == 1 { a.checked_add(*b) } else { a.checked_sub(*b) };
        if let Some(r) = r {
            if (-2147483648..=2147483647).contains(&r) {
                return Ok(Value::Int(r));
            }
        }
    }
    // (anything else, also a result out of range: the operator itself)
    cx.ev.call_builtin(op, &[x, y])
}
/// Where `f[x]` is among the values of `f` (`elem_at`), for a function that is a plain value; None
/// when that is not so (the application is then made the general way, which words what is wrong).
#[inline]
fn elem_pos(f: &Value, x: &Value) -> Option<usize> {
    match (f, x) {
        (Value::Tuple(t), Value::Int(i)) if *i >= 1 && *i as usize <= t.len() => Some(*i as usize - 1),
        (Value::Record(r), Value::Str(s)) => r.names.iter().position(|n| n == s),
        (Value::Fcn(fc), _) => bsearch(&fc.dom, x).ok()?,
        _ => None,
    }
}
/// The value of `f` at position `i` (`elem_pos`).
#[inline]
fn elem_at(f: &Value, i: usize) -> Option<&Value> {
    match f {
        Value::Tuple(t) => t.get(i),
        Value::Record(r) => r.vals.get(i),
        Value::Fcn(fc) => fc.vals.get(i),
        _ => None,
    }
}
/// `f[x]` where `f` has it, for a function that is a plain value (`elem_pos`, `elem_at`) and an
/// argument that is not a tuple (for one the caller has `apply_ints`).
#[inline(always)]
fn elem_of<'v>(f: &'v Value, x: &Value) -> Option<&'v Value> {
    match (f, x) {
        // (a number below 1 is no index at all)
        (Value::Tuple(t), Value::Int(i)) => t.get((*i as usize).wrapping_sub(1)),
        (_, Value::Tuple(_)) => None,
        _ => elem_at(f, elem_pos(f, x)?),
    }
}
/// `f[<<a, b, ..>>]` for a function `fv` whose domain is tuples of numbers, `items` being the
/// components: the value, found without the tuple being made. None: `fv` is another value, a
/// component is not a number, or the tuple is not in the domain (then the tuple is made, and applied
/// as any argument is, which also words the error).
#[inline]
fn apply_ints(fv: &Value, items: &[Value]) -> Option<Value> {
    let Value::Fcn(fc) = fv else { return None };
    let mut key = [0i64; 4];
    for (k, x) in key.iter_mut().zip(items) {
        let Value::Int(x) = x else { return None };
        *k = *x;
    }
    let i = bsearch_ints(&fc.dom, &key[..items.len()])??;
    Some(fc.vals[i].clone())
}
/// A LET definition without parameters whose value is a function of the values of some names from
/// outside it, and of nothing else (`modules::let_free`: no state, no operator with an effect), as
/// `points == {<<p[1] + x, p[2] + y>> : <<x, y>> \in nbrs}` is of `p`: how to read those values (a
/// bound variable's slot, or the argument of a parameter that is such a name). None when one of them
/// is something else, whose value could not be read without evaluating something the definition
/// might not evaluate.
fn memo_keys(d: &'static DefNode, head: &Rc<Sc>) -> Option<Vec<CE>> {
    // `n` in scope `sc` is a value at hand: reading it evaluates nothing
    fn at_hand(n: N, sc: &Rc<Sc>, depth: u32) -> bool {
        match &n.e {
            E::Num(_) | E::Bool(_) => true,
            E::App { name, args, r, .. } if args.is_empty() && matches!(r.get(), Res::Local) && depth < 16 => match lookup(sc, *name) {
                Found::Slot(_) | Found::Const(_) => true,
                Found::Arg(a) => match &a.k {
                    ScK::Arg { bd: ArgBd::Const(_), .. } => true,
                    ScK::Arg { node, sc, bd: ArgBd::ByName { stable: true, .. }, .. } => at_hand(node, sc, depth + 1),
                    _ => false,
                },
                _ => false,
            },
            _ => false,
        }
    }
    let names = crate::modules::let_free(d, true)?;
    let mut keys: Vec<CE> = vec![];
    for nm in names {
        match lookup(head, nm) {
            Found::Slot(s) => keys.push(Box::new(move |cx| Ok(cx.f.get(s)))),
            Found::Const(_) => {}
            Found::Arg(a) => match &a.k {
                ScK::Arg { bd: ArgBd::Const(_), .. } => {}
                ScK::Arg { node, sc, bd: ArgBd::ByName { ce, cache, stable: true, .. }, .. } if at_hand(node, sc, 0) => keys.push(Comp::by_name(ce.clone(), *cache, false)),
                _ => return None,
            },
            Found::Let(l, _) => match &l.k {
                ScK::Let { d, .. } if crate::modules::let_closed(d) => {}
                _ => return None,
            },
            _ => return None,
        }
    }
    (!keys.is_empty()).then_some(keys)
}
/// The values a definition was found to have, by the values of the names it is a function of
/// (`memo_keys`). A site where fewer than half of the evaluations are found stops looking.
struct LetMemo {
    map: RefCell<std::collections::HashMap<u64, (Vec<Value>, Value), crate::codec::FxBuild>>,
    /// a vector for the values of the keys, so that one found needs none made
    spare: Cell<Vec<Value>>,
    asked: Cell<u32>,
    found: Cell<u32>,
    off: Cell<bool>,
}
impl LetMemo {
    const ROOM: usize = 4096;
    const WINDOW: u32 = 1024;
}
/// A key of a `LetMemo`, or a value kept in one: a value whose equal values are all the same value
/// (no interval, which is equal to the set of its elements but prints otherwise, and nothing lazy).
fn memo_value(v: &Value, depth: u32) -> bool {
    match v {
        Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) => true,
        _ if depth > 8 => false,
        Value::Tuple(t) => t.iter().all(|x| memo_value(x, depth + 1)),
        Value::Record(r) => r.vals.iter().all(|x| memo_value(x, depth + 1)),
        Value::Fcn(f) => f.dom.iter().chain(f.vals.iter()).all(|x| memo_value(x, depth + 1)),
        Value::Set(s) => match &s.k {
            SetK::Enum(e) => e.iter().all(|x| memo_value(x, depth + 1)),
            _ => false,
        },
        _ => false,
    }
}
/// `memo_value` of an argument, without a call for the usual ones: a scalar, or a tuple of scalars.
#[inline(always)]
fn memo_arg(v: &Value) -> bool {
    match v {
        Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) => true,
        Value::Tuple(t) if t.iter().all(|x| matches!(x, Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_))) => true,
        _ => memo_value(v, 0),
    }
}
/// Two `memo_arg`s are equal: a tuple of numbers or strings is compared here, anything else by `val_eq`.
#[inline]
fn same_arg(a: &Value, b: &Value) -> bool {
    if let (Value::Tuple(x), Value::Tuple(y)) = (a, b) {
        if x.len() == y.len() {
            let mut eq = true;
            for (x, y) in x.iter().zip(y.iter()) {
                match (x, y) {
                    (Value::Int(x), Value::Int(y)) => eq &= x == y,
                    (Value::Str(x), Value::Str(y)) => eq &= x == y,
                    _ => return matches!(val_eq(a, b), Ok(true)),
                }
            }
            return eq;
        }
    }
    matches!(val_eq(a, b), Ok(true))
}
/// `body` with a `LetMemo` over the values of `keys`.
fn memo_let(body: CE, keys: Vec<CE>) -> CE {
    let memo = LetMemo { map: RefCell::new(Default::default()), spare: Cell::default(), asked: Cell::new(0), found: Cell::new(0), off: Cell::new(false) };
    Box::new(move |cx| {
        if memo.off.get() {
            return body(cx);
        }
        // (the vector of the last values found, taken while it is in use: a key may evaluate this again)
        let mut kv = memo.spare.take();
        kv.clear();
        let mut h = 0u64;
        for k in &keys {
            let v = k(cx)?;
            // (asked first: the word of an interval or a set not yet enumerated takes as long as its
            // elements)
            if !memo_value(&v, 0) {
                return body(cx);
            }
            let Ok(w) = value_word(&v) else { return body(cx) };
            h = (h ^ w).wrapping_mul(0x9E3779B97F4A7C15);
            kv.push(v);
        }
        let asked = memo.asked.get() + 1;
        memo.asked.set(asked);
        if let Some((ks, v)) = memo.map.borrow().get(&h) {
            if ks.iter().zip(&kv).all(|(a, b)| matches!(val_eq(a, b), Ok(true))) {
                memo.found.set(memo.found.get() + 1);
                kv.clear();
                memo.spare.set(kv);
                return Ok(v.clone());
            }
        }
        if asked == LetMemo::WINDOW && memo.found.get() < LetMemo::WINDOW / 2 {
            memo.off.set(true);
            memo.map.borrow_mut().clear();
        }
        let v = body(cx)?;
        if !memo.off.get() && memo.map.borrow().len() < LetMemo::ROOM && memo_value(&v, 0) {
            memo.map.borrow_mut().entry(h).or_insert_with(|| (kv, v.clone()));
        }
        Ok(v)
    })
}
/// The parts of a definition of the shape `Fold` evaluates.
struct FoldShape {
    /// which parameter is `S`
    set: usize,
    x: Name,
    base: N,
    item: N,
    op: &'static Builtin,
    call_left: bool,
}
/// `n` is the local name `nm`.
fn is_local(n: N, nm: Name) -> bool {
    matches!(&n.e, E::App { name, args, r, .. } if args.is_empty() && *name == nm && matches!(r.get(), Res::Local))
}
fn fold_shape(d: &'static Def, body: N) -> Option<FoldShape> {
    let local = is_local;
    let empty = |n: N| matches!(&n.e, E::Op(K::SetEnum, e) if e.is_empty());
    fn mentions(n: N, nm: Name) -> bool {
        if matches!(&n.e, E::App { name, r, .. } if *name == nm && matches!(r.get(), Res::Local)) {
            return true;
        }
        let mut r = false;
        for_children(n, &mut |c| r = r || mentions(c, nm));
        r
    }
    // IF S = {} THEN base ELSE ..
    let E::Op(K::If, a) = &body.e else { return None };
    let E::Op(K::Eq, c) = &a[0].e else { return None };
    let set = d.params.iter().position(|p| (local(&c[0], p.name) && empty(&c[1])) || (empty(&c[0]) && local(&c[1], p.name)))?;
    let s = d.params[set].name;
    // .. LET x == CHOOSE x \in S : TRUE IN ..
    let E::Let { defs, body: step } = &a[2].e else { return None };
    let [LetDef::Def(ld)] = &defs[..] else { return None };
    let E::Choose { bound, body: any } = &ld.body.e else { return None };
    let (_, from) = one_bound(bound)?;
    let x = ld.name;
    if !ld.params.is_empty() || !matches!(any.e, E::Bool(true)) || !local(from, s) || d.params.iter().any(|p| p.name == x) {
        return None;
    }
    // .. item + Op(.., S \ {x}, ..)
    let E::App { args: sides, r, .. } = &step.e else { return None };
    let Res::Def(od) = r.get() else { return None };
    let od = od.resolved();
    let op = od.builtin.get()?;
    // (the applications of the bag operators are compiled in ways of their own)
    if sides.len() != 2 || op.lazy || op.ops != 0 || name_str(od.module).as_ref() == "Bags" {
        return None;
    }
    let again = |n: N| -> bool {
        let E::App { args, r, .. } = &n.e else { return false };
        if !matches!(r.get(), Res::Def(rd) if std::ptr::eq(rd.resolved(), d)) || args.len() != d.params.len() {
            return false;
        }
        args.iter().zip(&d.params).enumerate().all(|(i, (arg, p))| {
            if i != set {
                return local(arg, p.name);
            }
            matches!(&arg.e, E::Op(K::Diff, m) if local(&m[0], s) && matches!(&m[1].e, E::Op(K::SetEnum, e) if e.len() == 1 && local(&e[0], x)))
        })
    };
    let call_left = again(&sides[0]);
    if !call_left && !again(&sides[1]) {
        return None;
    }
    let (base, item): (N, N) = (&a[1], &sides[if call_left { 1 } else { 0 }]);
    if mentions(base, s) || mentions(item, s) {
        return None;
    }
    Some(FoldShape { set, x, base, item, op, call_left })
}
impl RecFn {
    fn frame(&self) -> StateRef {
        self.pool.borrow_mut().pop().unwrap_or_else(|| StateData::blank(self.nslots.get().max(1)))
    }
    fn release(&self, f: StateRef) {
        for i in 0..self.nslots.get() {
            f.clear(i);
        }
        self.pool.borrow_mut().push(f);
    }
}
/// The tree-walker stops at 6000 nested applications of definitions with parameters. Compiled code
/// counts the calls of recursive definitions and the inlined definitions around them in the same
/// counter, and gives up some way before that (it may count a few less: `One` moves an element out of
/// the definitions it was written in), so that the tree-walker decides the cases near the limit.
const DEPTH_MAX: u32 = 6000 - 100;
/// A function constructor at the top of a definition (`f[x \in S] == e`, not recursive), compiled for
/// application to one argument: what `LazyFcn::apply` does for a function that is `bare`.
struct FnPt {
    sets: OnceCell<Vec<CE>>,
    /// per bound: the index of its set, and where the names it binds go
    pats: OnceCell<Vec<(usize, Pat)>>,
    body: OnceCell<CE>,
    nslots: Cell<usize>,
    pool: RefCell<Vec<StateRef>>,
    /// the values found in this evaluation, for a function that gives the same value again
    memo: Option<FnMemo>,
}
thread_local! {
    /// the `FnMemo`s made on this thread so far (`compile` tells from it whether its plans made one)
    static FN_MEMOS: Cell<u64> = const { Cell::new(0) };
}
/// The values a `FnPt` was found to have in one evaluation of a plan (`Evaluator::plan_run`), whose
/// state does not change while it runs, by the argument (a `memo_value`). A function of the state such
/// as `sc[<<x, y>> \in ..] == .. grid[<<x, y>>] ..` is otherwise evaluated again at every application
/// (GameOfLife: 128 applications at 36 arguments per state). A site where fewer than half of the
/// applications are found stops looking, as a `LetMemo`.
struct FnMemo {
    run: Cell<u64>,
    map: RefCell<std::collections::HashMap<u64, (Value, Value), crate::codec::FxBuild>>,
    /// the values by place, for a domain of numbers in intervals (`Dense`), once this run knows it
    dense: RefCell<Dense>,
    asked: Cell<u32>,
    found: Cell<u32>,
    off: Cell<bool>,
}
/// The values of a `FnMemo` in a table with a place for every argument, when the domain is an interval
/// of numbers, or tuples of numbers each from an interval (`[i \in 1..N |-> ..]`, `sc[<<x, y>> \in
/// (0..N) \X (0..N)]`): an argument that is such a number or tuple is its place, which is found without
/// a word or a comparison, and is in the domain. Its shape is learnt in each run from the domain the
/// first application evaluates; until then the values go by word.
#[derive(Default)]
struct Dense {
    /// the components (0: not known in this run, or not such a domain), and the first number and the
    /// length of each interval
    k: usize,
    /// one component that is a number, not a tuple of one
    scalar: bool,
    lo: [i64; 4],
    len: [i64; 4],
    vals: Vec<Value>,
    /// the places given a value since the last `reset`
    used: Vec<u32>,
}
impl Dense {
    /// Forgets the shape and the values. Only the places given a value are cleared: a run may apply
    /// a function over a large domain only a few times.
    fn reset(&mut self) {
        self.k = 0;
        for i in self.used.drain(..) {
            self.vals[i as usize] = Value::Undef;
        }
    }
    /// (a place is given a value where it has none, or again by an application that evaluates itself:
    /// a place noted twice is cleared twice)
    #[inline]
    fn put(&mut self, i: usize, v: Value) {
        self.used.push(i as u32);
        self.vals[i] = v;
    }
    /// The place of `arg`, when it has one.
    #[inline]
    fn place(&self, arg: &Value) -> Option<usize> {
        if self.k == 0 {
            return None;
        }
        let one = |i: usize, x: &Value| match x {
            Value::Int(x) if *x >= self.lo[i] && *x - self.lo[i] < self.len[i] => Some((*x - self.lo[i]) as usize),
            _ => None,
        };
        if self.scalar {
            return one(0, arg);
        }
        let Value::Tuple(t) = arg else { return None };
        if t.len() != self.k {
            return None;
        }
        let mut at = 0usize;
        for (i, x) in t.iter().enumerate() {
            at = at * self.len[i] as usize + one(i, x)?;
        }
        Some(at)
    }
    /// Learns the shape from the domain sets `doms` of a function with bounds `pats`: one name or one
    /// tuple over an interval or a product of intervals, or names over intervals.
    fn learn(&mut self, doms: &[Rc<SetV>], pats: &[(usize, Pat)]) {
        let mut ivs: Vec<(i64, i64)> = vec![];
        let interval = |s: &SetV| match s.k {
            SetK::Interval(lo, hi) if lo <= hi => Some((lo, hi - lo + 1)),
            _ => None,
        };
        let mut scalar = false;
        match pats {
            [(si, pat)] if matches!(pat, Pat::Tuple(_)) || matches!(pat, Pat::Names(s) if s.len() == 1) => match &doms[*si].k {
                SetK::Cross(ss) => {
                    for s in ss {
                        let Some(iv) = interval(s) else { return };
                        ivs.push(iv);
                    }
                    if let Pat::Tuple(slots) = pat {
                        if slots.len() != ss.len() {
                            return;
                        }
                    }
                }
                _ if matches!(pat, Pat::Names(_)) => {
                    let Some(iv) = interval(&doms[*si]) else { return };
                    ivs.push(iv);
                    scalar = true;
                }
                _ => return,
            },
            _ => {
                for (si, pat) in pats {
                    let Pat::Names(slots) = pat else { return };
                    let Some(iv) = interval(&doms[*si]) else { return };
                    ivs.extend(std::iter::repeat_n(iv, slots.len()));
                }
            }
        }
        if ivs.is_empty() || ivs.len() > 4 {
            return;
        }
        let mut n: i64 = 1;
        for &(_, len) in &ivs {
            n = n.saturating_mul(len);
        }
        if n > LetMemo::ROOM as i64 {
            return;
        }
        for (i, &(lo, len)) in ivs.iter().enumerate() {
            (self.lo[i], self.len[i]) = (lo, len);
        }
        (self.k, self.scalar) = (ivs.len(), scalar);
        // (every place is empty after `reset`: a table of the same size is kept)
        if self.vals.len() != n as usize {
            self.vals.clear();
            self.vals.resize(n as usize, Value::Undef);
        }
    }
}
enum Pat {
    Names(Vec<usize>),
    Tuple(Vec<usize>),
}
type FnPts = Rc<RefCell<std::collections::HashMap<usize, Rc<FnPt>>>>;

/// The tree-walker's context for a scope, from the current frame.
/// `share`: values the compiled code has already computed for parameters and LET definitions are passed
/// instead of thunks. Only for an expression that cannot prime, assign or test ENABLED: there a parameter
/// is used for the expression it stands for (`q' = ...` with `q` bound to a variable), not for its value.
fn build(sc: &Rc<Sc>, cx: &Cx, share: bool) -> R<C> {
    let below = |cx: &Cx| -> R<C> {
        match &sc.next {
            Some(n) => build(n, cx, share),
            None => Ok(None),
        }
    };
    Ok(match &sc.k {
        ScK::Root(c) => c.clone(),
        ScK::Slot { name, slot } => cons(*name, cx.f.get(*slot), &below(cx)?),
        ScK::At { slot } => cons(cx.ev.at, cx.f.get(*slot), &below(cx)?),
        ScK::Arg { name, node, sc: asc, bd } => {
            // a value the compiled code already has is passed on instead of a thunk that would compute it again
            let known = match bd {
                ArgBd::Const(v) => Some(v.clone()),
                // (not a function that `f[x]` left unevaluated: the tree-walker makes its own of the thunk)
                ArgBd::ByName { cache: Some(slot), .. } if share => Some(cx.f.get(*slot)).filter(|v| !matches!(v, Value::Undef | Value::LazyFcn(_))),
                _ => None,
            };
            let v = match known {
                Some(v) => v,
                None => cx.ev.mk_arg(node, &build(asc, cx, share)?)?,
            };
            cons(*name, v, &below(cx)?)
        }
        ScK::Let { root: true, .. } | ScK::RootVal { .. } => below(cx)?,
        ScK::Param { name, idx, slot, thunk } => {
            let mut v = if share { cx.f.get(*slot) } else { Value::Undef };
            if matches!(v, Value::Undef | Value::LazyFcn(_)) {
                // not evaluated yet: the thunk the tree-walker would have bound, made once per call
                v = cx.f.get(*thunk);
                if matches!(v, Value::Undef) {
                    let Some((call, up)) = cx.call else { return bail() };
                    v = cx.ev.mk_arg(call.args[*idx].node, &build(&call.sc, up, share)?)?;
                    cx.f.set(*thunk, v.clone());
                }
            }
            cons(*name, v, &below(cx)?)
        }
        ScK::Let { defs, below: b, head, .. } => {
            debug_assert!(*head);
            let ctx = cx.ev.bind_let(defs, &build(b, cx, share)?);
            // likewise for the LET definitions already evaluated: their cells start out filled
            let mut s = if share { Some(sc) } else { None };
            while let Some(node) = s {
                match &node.k {
                    ScK::Let { d, cache, root: false, below: b2, .. } if Rc::ptr_eq(b2, b) => {
                        let v = cx.f.get(*cache);
                        if !matches!(v, Value::Undef) {
                            let mut c = ctx.as_ref();
                            while let Some(cn) = c {
                                if cn.name == d.name {
                                    if let Bind::LetLazy { v: cell, st, .. } = &cn.val {
                                        *cell.borrow_mut() = v;
                                        st.set(cx.cur.id());
                                    }
                                    break;
                                }
                                c = cn.next.as_ref();
                            }
                        }
                    }
                    _ => break,
                }
                s = node.next.as_ref();
            }
            ctx
        }
    })
}

/// EVERYSTATE_EVAL_DEBUG, read once: `Comp::act` asks on every step that ends with every variable assigned.
fn eval_debug() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("EVERYSTATE_EVAL_DEBUG").is_some())
}
/// EVERYSTATE_EVAL_DEBUG: each fallback site reports itself the first time it runs.
fn debug_fb(seen: &Cell<bool>, what: &str, node: N) {
    if !seen.replace(true) && eval_debug() {
        eprintln!("fallback {} at line {} col {} to line {} col {}", what, node.loc[0], node.loc[1], node.loc[2], node.loc[3]);
    }
}
/// Nothing reachable from `n` primes, assigns, or asks what is enabled.
fn primeless(n: N, seen: &mut HashSet<usize>) -> bool {
    match &n.e {
        E::Op(K::Prime | K::Enabled | K::Unchanged | K::Cdot | K::BoxAct | K::AngleAct | K::Always | K::Eventually | K::LeadsTo | K::Wf | K::Sf | K::Guarantee, _) => return false,
        E::TQuant { .. } | E::StepRef | E::AssumeProve(..) => return false,
        E::App { r, .. } => {
            let d = match r.get() {
                Res::Def(d) => Some(d),
                Res::Decl(d) => d.subst.get(),
                Res::Local => None,
                Res::None => return false,
            };
            if let Some(d) = d {
                let d = d.over.get().unwrap_or(d);
                if seen.insert(d as *const Def as usize) {
                    if let Some(inst) = &d.inst {
                        let _ = inst;
                        return false;
                    }
                    if d.builtin.get().is_none() {
                        match d.body.get() {
                            Some(b) => {
                                if !primeless(b, seen) {
                                    return false;
                                }
                            }
                            None => return false,
                        }
                    }
                }
            }
        }
        E::Let { defs, .. } => {
            if defs.iter().any(|d| matches!(d, LetDef::Inst(_))) {
                return false;
            }
        }
        _ => {}
    }
    let mut ok = true;
    for_children(n, &mut |c| {
        if ok && !primeless(c, seen) {
            ok = false;
        }
    });
    ok
}
fn fb(node: N, sc: &Rc<Sc>) -> CE {
    let sc = sc.clone();
    let seen = Cell::new(false);
    let share = primeless(node, &mut HashSet::new());
    Box::new(move |cx| {
        debug_fb(&seen, "expression", node);
        cx.fallbacks.set(cx.fallbacks.get() + 1);
        let ctx = build(&sc, cx, share)?;
        cx.ev.eval(node, &ctx)
    })
}
fn fb_act(node: N, sc: &Rc<Sc>) -> AE {
    let sc = sc.clone();
    let seen = Cell::new(false);
    Box::new(move |cx, k| {
        debug_fb(&seen, "action", node);
        cx.fallbacks.set(cx.fallbacks.get() + 1);
        let ctx = build(&sc, cx, false)?;
        cx.ev.enumerate(node, &ctx, k)
    })
}

#[inline]
fn truth(v: Value) -> R<bool> {
    match &v {
        Value::Bool(b) => {
            let b = *b;
            std::mem::forget(v); // nothing to drop: spares the call of the drop glue
            Ok(b)
        }
        _ => bail(),
    }
}
#[inline]
fn as_set(v: Value) -> R<Rc<SetV>> {
    match v {
        Value::Set(s) => Ok(s),
        _ => bail(),
    }
}
fn plain(v: &Value) -> bool {
    match v {
        Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Model(_) | Value::Tuple(_) | Value::Record(_) | Value::Fcn(_) => true,
        Value::Set(s) => s.reducible(),
        _ => false,
    }
}

/// Builtin operators of these modules have no effect and read nothing but their arguments.
fn pure_module(m: Name) -> bool {
    thread_local! {
        static PURE: Vec<Name> = ["Naturals", "Integers", "Reals", "Sequences", "FiniteSets", "Bags"].iter().map(|s| name(s)).collect();
    }
    PURE.with(|p| p.contains(&m))
}
fn pure_builtin(d: &'static Def) -> bool {
    if pure_module(d.module) {
        return true;
    }
    let (m, n) = (name_str(d.module), name_str(d.name));
    if m.as_ref() == "TLC" && matches!(n.as_ref(), ":>" | "@@") {
        return true;
    }
    // (`same_again`: operators the compiler and the step cache do not handle, but which have no effect
    // and give the same value every time)
    AGAIN.with(|a| a.get())
        && match m.as_ref() {
            "TLC" => matches!(n.as_ref(), "Assert" | "ToString" | "Permutations" | "SortSeq" | "TLCEval"),
            "Functions" | "FiniteSetsExt" | "SequencesExt" | "Folds" | "Bitwise" | "BagsExt" | "Combinatorics" | "Relation" | "Graphs" | "UndirectedGraphs" | "DyadicRationals" | "VectorClocks" => true,
            _ => false,
        }
}
thread_local! {
    static AGAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Does evaluating `n` a second time, in the same state, give the same value and have no effect (no
/// output, no register or file written or read, no random choice, no clock)? Conservative, as `impure`.
pub(crate) fn same_again(n: N) -> bool {
    AGAIN.with(|a| a.set(true));
    let r = !impure(n, &mut HashSet::new());
    AGAIN.with(|a| a.set(false));
    r
}

/// `same_again` of `n` where `ctx` gives its local names their meaning: the definitions of a LET
/// around it and the arguments of the operators it is inside of are looked at too.
pub(crate) fn same_again_in(n: N, ctx: &C) -> bool {
    AGAIN.with(|a| a.set(true));
    let (mut seen, mut met) = (HashSet::new(), HashSet::new());
    let r = !(impure(n, &mut seen) || impure_context(ctx, &mut seen, &mut met));
    AGAIN.with(|a| a.set(false));
    r
}
/// `same_again` of applying the operator `v` (an operator argument: a LAMBDA, a definition) to values.
pub(crate) fn op_same_again(v: &Value) -> bool {
    AGAIN.with(|a| a.set(true));
    let r = !impure_value(v, &mut HashSet::new(), &mut HashSet::new());
    AGAIN.with(|a| a.set(false));
    r
}
fn impure_value(v: &Value, seen: &mut HashSet<usize>, met: &mut HashSet<usize>) -> bool {
    match v {
        Value::Thunk(lz) => met.insert(Rc::as_ptr(lz) as usize) && (impure(lz.e, seen) || impure_context(&lz.ctx, seen, met)),
        Value::Closure(c) => met.insert(Rc::as_ptr(c) as usize) && (impure(c.body, seen) || impure_context(&c.ctx, seen, met)),
        Value::DefRef(d) => impure_def(d.def, seen) || impure_context(&d.base, seen, met),
        Value::LazyFcn(f) => met.insert(Rc::as_ptr(f) as usize) && (impure(f.node, seen) || impure_context(&f.ctx, seen, met)),
        _ => false,
    }
}
fn impure_context(ctx: &C, seen: &mut HashSet<usize>, met: &mut HashSet<usize>) -> bool {
    let mut c = ctx.as_ref();
    while let Some(x) = c {
        if !met.insert(Rc::as_ptr(x) as usize) {
            return false;
        }
        let hit = match &x.val {
            Bind::Val(v) => impure_value(v, seen, met),
            Bind::LetLazy { body, .. } => impure(body, seen),
            Bind::LetOp(d) => impure(&d.body, seen),
            // (as a LET with an instance inside the expression)
            Bind::LetInst(_) => true,
        };
        if hit || impure_context(&x.base, seen, met) {
            return true;
        }
        c = x.next.as_ref();
    }
    false
}

/// `same_again` of a builtin operator.
pub(crate) fn builtin_same_again(d: &'static Def) -> bool {
    AGAIN.with(|a| a.set(true));
    let r = pure_builtin(d) || matches!(d.builtin.get().map(|b| &b.f), Some(BFn::Const(_) | BFn::Table(..)));
    AGAIN.with(|a| a.set(false));
    r
}

/// May evaluating `n` reach an operator with an effect? (Conservative: anything not understood counts.)
fn impure(n: N, seen: &mut HashSet<usize>) -> bool {
    let r = impure0(n, seen);
    if r && eval_debug() {
        if let E::App { name, r, .. } = &n.e {
            eprintln!("  (may have an effect, or is not understood: {}{} at line {})", name, match r.get() { Res::Def(d) => format!(" of module {}{}", d.module, if d.inst.is_some() { " (instance)" } else { "" }), Res::Decl(_) => " (substituted declaration)".into(), _ => String::new() }, n.loc[0]);
        }
    }
    r
}
/// May evaluating `n` have an effect that a later evaluation could see (TLCSet, Print, a file, ...)?
pub(crate) fn may_have_effect(n: N) -> bool {
    impure(n, &mut HashSet::new())
}
/// May evaluating `n` in `ctx` reach TLCExt!Trace? It follows definitions, the substitutions of
/// instances and what the names of the context stand for. (The search keeps what `Trace` reads only
/// for a model where this holds: `Checker::tlog`.)
pub(crate) fn reads_trace(n: N, ctx: &C) -> bool {
    reaches(n, ctx, TRACE)
}
/// May evaluating `n` in `ctx` read TLCGet("level")? As `reads_trace`; a TLCGet of another string
/// or of a number written out does not count. (Temporal formulas that do are checked on the graph TLC builds:
/// `Checker::live_levels`.)
pub(crate) fn reads_level(n: N, ctx: &C) -> bool {
    reaches(n, ctx, LEVEL_ONLY)
}
/// May evaluating `n` in `ctx` reach an operator that TLC gives the level of a state predicate or an
/// action although its definition is constant: TLCGet, Trace, CounterExample, PickSuccessor, ...
/// (the `minLevel` of their Java implementations, which Spec.getLevelBound adds).
pub(crate) fn reads_tlc_state(n: N, ctx: &C) -> bool {
    reaches(n, ctx, TLC_STATE)
}
const TRACE: u8 = 0;
const LEVEL_ONLY: u8 = 1;
const TLC_STATE: u8 = 2;
thread_local! {
    static LEVEL: std::cell::Cell<u8> = const { std::cell::Cell::new(TRACE) };
}
/// `reads_trace`, `reads_level` or `reads_tlc_state`, by `mode`.
fn reaches(n: N, ctx: &C, mode: u8) -> bool {
    fn def(d: &'static Def, seen: &mut HashSet<usize>) -> bool {
        let d = d.over.get().unwrap_or(d);
        if !seen.insert(d as *const Def as usize) {
            return false;
        }
        if d.builtin.get().is_some() {
            let (m, n) = (name_str(d.module), name_str(d.name));
            return match LEVEL.with(|l| l.get()) {
                TRACE => (m.as_ref(), n.as_ref()) == ("TLCExt", "Trace"),
                LEVEL_ONLY => (m.as_ref(), n.as_ref()) == ("TLC", "TLCGet"),
                _ => matches!(
                    (m.as_ref(), n.as_ref()),
                    ("TLC", "TLCGet") | ("TLCExt", "Trace" | "CounterExample" | "PickSuccessor") | ("_TLCTrace" | "_JsonTrace", "_TLCState") | ("_Possible", "_Counts")
                ),
            };
        }
        if let Some(inst) = &d.inst {
            return def(inst.orig, seen) || inst.substs.iter().any(|s| node(s.e, seen));
        }
        d.body.get().is_some_and(|b| node(b, seen))
    }
    fn node(n: N, seen: &mut HashSet<usize>) -> bool {
        match &n.e {
            E::App { r, args, .. } => {
                let d = match r.get() {
                    Res::Def(d) => Some(d),
                    // a constant the configuration replaces by a definition
                    Res::Decl(d) => d.subst.get(),
                    _ => None,
                };
                // (TLCGet("distinct"), TLCGet("config"), the register TLCGet(1): not the level)
                let other = |d: &'static Def| {
                    LEVEL.with(|l| l.get()) == LEVEL_ONLY && d.over.get().unwrap_or(d).builtin.get().is_some() && match args.first().map(|a| &a.e) {
                        Some(E::Str(k, _)) => &**k != "level",
                        Some(E::Num(_)) => true,
                        _ => false,
                    }
                };
                if d.is_some_and(|d| !other(d) && def(d, seen)) {
                    return true;
                }
            }
            E::Let { defs, .. } => {
                // (an operator of a LET instance is a local name where it is used)
                for d in defs.iter() {
                    if let LetDef::Inst(i) = d {
                        if i.inst_defs.get().is_some_and(|ds| ds.iter().any(|d| def(d, seen))) {
                            return true;
                        }
                    }
                }
            }
            _ => {}
        }
        let mut hit = false;
        for_children(n, &mut |c| hit = hit || node(c, seen));
        hit
    }
    fn value(v: &Value, seen: &mut HashSet<usize>) -> bool {
        match v {
            Value::Thunk(lz) => seen.insert(Rc::as_ptr(lz) as usize) && (node(lz.e, seen) || context(&lz.ctx, seen)),
            Value::Closure(c) => seen.insert(Rc::as_ptr(c) as usize) && (node(c.body, seen) || context(&c.ctx, seen)),
            Value::DefRef(d) => def(d.def, seen) || context(&d.base, seen),
            Value::LazyFcn(f) => seen.insert(Rc::as_ptr(f) as usize) && (node(f.node, seen) || context(&f.ctx, seen)),
            _ => false,
        }
    }
    fn context(ctx: &C, seen: &mut HashSet<usize>) -> bool {
        let mut c = ctx.as_ref();
        while let Some(x) = c {
            if !seen.insert(Rc::as_ptr(x) as usize) {
                return false;
            }
            let hit = match &x.val {
                Bind::Val(v) => value(v, seen),
                Bind::LetLazy { body, .. } => node(body, seen),
                Bind::LetOp(d) => node(&d.body, seen),
                Bind::LetInst(d) => def(d, seen),
            };
            if hit || context(&x.base, seen) {
                return true;
            }
            c = x.next.as_ref();
        }
        false
    }
    let mut seen = HashSet::new();
    LEVEL.with(|l| l.set(mode));
    let r = node(n, &mut seen) || context(ctx, &mut seen);
    LEVEL.with(|l| l.set(TRACE));
    r
}
fn impure_def(d: &'static Def, seen: &mut HashSet<usize>) -> bool {
    let d = d.over.get().unwrap_or(d);
    if !seen.insert(d as *const Def as usize) {
        return false;
    }
    if let Some(bi) = d.builtin.get() {
        // a value given by the configuration is as pure as an operator of the standard modules
        return !(pure_builtin(d) || matches!(bi.f, BFn::Const(_) | BFn::Table(..)));
    }
    if let Some(inst) = &d.inst {
        // a definition of an instantiated module: the original and what is substituted into it
        return impure_def(inst.orig, seen) || inst.substs.iter().any(|s| impure(s.e, seen));
    }
    match d.body.get() {
        Some(b) => impure(b, seen),
        None => true,
    }
}
fn impure0(n: N, seen: &mut HashSet<usize>) -> bool {
    if let E::App { r, .. } = &n.e {
        match r.get() {
            Res::Def(d) => {
                if impure_def(d, seen) {
                    return true;
                }
            }
            Res::Decl(d) => {
                // a constant the configuration replaces by a definition
                if let Some(sd) = d.subst.get() {
                    if impure_def(sd, seen) {
                        return true;
                    }
                }
            }
            Res::Local => {}
            Res::None => return true,
        }
    }
    if matches!(n.e, E::Let { .. }) {
        if let E::Let { defs, .. } = &n.e {
            if defs.iter().any(|d| matches!(d, LetDef::Inst(_))) {
                return true;
            }
        }
    }
    let mut bad = false;
    for_children(n, &mut |c| {
        if !bad && impure(c, seen) {
            bad = true;
        }
    });
    bad
}

// ---------- the compiler ----------
struct Comp {
    nslots: usize,
    /// definitions and LET definitions being inlined (recursion guard)
    stack: Vec<usize>,
    budget: i64,
    /// set while compiling an expression whose value may depend on the next state
    unstable: bool,
    /// what the expression just compiled is known to build (see `One`); `shape_ok` is set by the cases
    /// of `expr0` that leave a shape for their caller
    shape: Option<One>,
    shape_ok: bool,
    /// likewise, the expression just compiled computes a change of a variable's value
    dshape: Option<DShape>,
    dshape_ok: bool,
    /// the step cache is on: units are marked out (`top`: still above the units; `descend`: the node being
    /// compiled passes `top` on to its parts)
    cache: bool,
    top: bool,
    descend: bool,
    /// every slot that keeps the value of a by-name binding
    cache_slots: Vec<usize>,
    /// the slots of the variables bound by the existential quantifiers above the units
    top_slots: Vec<usize>,
    units: u32,
    unit_stats: Vec<Rc<UnitStat>>,
    plan_id: u32,
    /// the skeleton of what `act_inner` just compiled, when it can run on ids (see `Skel`); `skel_out`:
    /// the one a structural node of `act_inner1` leaves for `act_inner0` to pass on
    skel: Option<Skel>,
    skel_out: Option<Skel>,
    /// the conditions an action starts with (`Quick`); `quick_open`: the node `act_inner1` is about to
    /// compile is what the action evaluates next when all of them hold
    quick: Vec<QTest>,
    quick_open: bool,
    /// the recursive definitions met so far (None: one that cannot be compiled as a function)
    recs: std::collections::HashMap<usize, Option<Rc<RecFn>>>,
    /// whether a definition can reach itself (`recursive`), for all the plans of one `compile`: the
    /// answer takes a walk over everything the definition can reach
    reaches: Rc<RefCell<std::collections::HashMap<usize, bool>>>,
    /// the function constructors compiled for application, by the address of their node
    fnpts: FnPts,
    /// set while compiling an expression that may call a recursive definition: the inlined definitions
    /// around such a call count as nested applications (`DEPTH_MAX`)
    rec_seen: bool,
    /// fallbacks compiled so far
    nfb: u32,
    /// in an invariant: the definitions that are invariants checked before it, which hold when it runs
    held: Vec<usize>,
    // anabasis: LET scopes whose compile-time `ce` cache was filled; cleared on drop to break Rc<Sc> -> CE -> Rc<Sc> cycles
    let_caches: Vec<Rc<Sc>>,
}
// anabasis: break compile-time Rc<Sc> -> ce -> CE -> Rc<Sc> cycles once compilation finishes
impl Drop for Comp {
    fn drop(&mut self) {
        for sc in &self.let_caches {
            if let ScK::Let { ce, .. } = &sc.k {
                *ce.borrow_mut() = None;
            }
        }
    }
}
pub struct UnitStat {
    loc: Loc4,
    lookups: Cell<u64>,
    hits: Cell<u64>,
    /// the last measurement said the cache does not pay for this unit
    off: Cell<bool>,
    skip: Cell<u64>,
    penalty: Cell<u64>,
    phase: Cell<u8>,
    /// evaluations in the current phase
    count: Cell<u64>,
    /// on trial: the time per state expanded without (0) and with (1) the cache
    acc: [Acc; 2],
    /// on trial: the last expansion this unit was evaluated in, and whether it uses the cache in it
    seen: Cell<u64>,
    arm: Cell<bool>,
    /// the means at the last verdict, and the number of states it was based on
    last: Cell<(f64, f64)>,
    trials: Cell<u64>,
    /// evaluations before the next trial (16 times the length of the last one, at least 262144)
    again: Cell<u64>,
    /// on trial: the unit had the cache before
    held: Cell<bool>,
    /// hits and lookups when the warm-up or the current window began
    mark: Cell<u64>,
    mark_l: Cell<u64>,
    /// evaluations whose result was stored, and that count when the warm-up began
    stored: Cell<u64>,
    mark_s: Cell<u64>,
    /// what the thread's table of values held when the warm-up began (`hashcons::kept`)
    mark_k: Cell<usize>,
}
type Loc4 = [u32; 4];
/// What the measurements of one unit of the step cache concluded (`Plans::verdicts`), with where the
/// unit is (the plans of one model on two threads have the same units in the same order).
#[derive(Clone, Copy, Debug)]
pub struct Verdict {
    loc: Loc4,
    kind: VerdictKind,
}
#[derive(Clone, Copy, Debug)]
enum VerdictKind {
    Unknown,
    Pays,
    DoesNotPay { penalty: u64, skip: u64 },
}

/// The expression just compiled is `{e}` or `SetToBag({e})`, possibly behind inlined definitions:
/// `elem` computes `e` after the slots in `clear` are reset. Consumers (`S \cup {e}`, `S \ {e}`,
/// `B (+) SetToBag({e})`, `B (-) SetToBag({e})`) then update the set or bag directly instead of building
/// the one-element value first.
#[derive(Clone)]
struct One {
    bag: bool,
    elem: Rc<CE>,
    clear: Vec<PreOp>,
}
/// What happens when an inlined call (or a LET) is entered, before its body.
#[derive(Clone, Copy)]
enum PreOp {
    /// forget the value kept for a by-name binding
    Clear(usize),
    /// a string literal passed as an argument: the tree-walker evaluates it when it binds the parameter,
    /// which is when the string gets its number if it is new
    Intern(N),
}
#[inline]
fn run_pre(pre: &[PreOp], cx: &Cx) {
    for op in pre {
        match op {
            PreOp::Clear(s) => cx.f.clear(*s),
            PreOp::Intern(n) => {
                if let E::Str(s, id) = &n.e {
                    cx.ev.str_node(s, id);
                }
            }
        }
    }
}
impl One {
    #[inline]
    fn eval(&self, cx: &Cx) -> R<Value> {
        run_pre(&self.clear, cx);
        (self.elem)(cx)
    }
}

/// Position of `e` in the sorted `es`: (index, found). None when a comparison fails.
fn locate(es: &[Value], e: &Value) -> Option<(usize, bool)> {
    let (mut lo, mut hi) = (0, es.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        let c = match scalar_cmp(&es[mid], e) {
            Some(c) => c,
            None => compare_composite(&es[mid], e).ok()?,
        };
        match c {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => return Some((mid, true)),
        }
    }
    Some((lo, false))
}
/// A record constructor on the left of `\in`: its fields are evaluated (in the order written, as when
/// the record is made) and the set searched for them, while the elements met are records compared by
/// scalars (`bsearch_record`); otherwise the record is made from them and the set asked as before. In
/// PaxosCommit's `Decide` the record was made and freed again for every message looked for.
struct RecIn {
    fields: &'static [(StrId, Node)],
    shape: &'static OnceCell<RecShape>,
    ces: Vec<CE>,
}
impl RecIn {
    const MAX: usize = 8;
    /// The values of the fields, in the order of the sorted names.
    fn vals(&self, cx: &Cx) -> R<([Value; RecIn::MAX], &'static Rc<Vec<StrId>>)> {
        let mut vals: [Value; RecIn::MAX] = std::array::from_fn(|_| Value::Undef);
        for (i, c) in self.ces.iter().enumerate() {
            vals[i] = c(cx)?;
        }
        let sh = rec_shape(self.fields, self.shape);
        if let Some(idx) = &sh.order {
            let mut sorted: [Value; RecIn::MAX] = std::array::from_fn(|_| Value::Undef);
            for (j, &i) in idx.iter().enumerate() {
                sorted[j] = std::mem::replace(&mut vals[i], Value::Undef);
            }
            vals = sorted;
        }
        Ok((vals, &sh.names))
    }
    /// Whether the record is in `s`, when that can be told without it.
    fn find(&self, s: &SetV, names: &[StrId], vals: &[Value; RecIn::MAX]) -> Option<bool> {
        match &s.k {
            SetK::Enum(es) => bsearch_record(es, names, &vals[..self.ces.len()]).map(|r| r.is_some()),
            _ => None,
        }
    }
    fn make(&self, names: &Rc<Vec<StrId>>, vals: &mut [Value; RecIn::MAX]) -> Value {
        let vals = vals[..self.ces.len()].iter_mut().map(|v| std::mem::replace(v, Value::Undef)).collect();
        Value::Record(Rc::new(RecordV::new(names.clone(), vals)))
    }
}
/// Field `field` of `rec`. `at` is where the field was in the record read here last: mostly the same
/// place again, and looking there first saves the scan of the names, which costs when a record has many.
#[inline]
fn field_at<'r>(rec: &'r RecordV, field: StrId, at: &Cell<usize>) -> R<&'r Value> {
    let i = at.get();
    if rec.names.get(i) == Some(&field) {
        return Ok(&rec.vals[i]);
    }
    match rec.names.iter().position(|n| *n == field) {
        Some(i) => {
            at.set(i);
            Ok(&rec.vals[i])
        }
        None => bail(),
    }
}
/// The first conjunct of the body of `\E m \in S : m.f = "s" /\ ...` (in an action or an expression)
/// or of `{m \in S : m.f = "s" /\ ...}`, tested on an element before it is bound: where it is false,
/// which it is for most messages of the wrong type, the body is false or gives nothing, and the element
/// is passed over without being bound and the body run for it.
struct Pre {
    field: StrId,
    at: Cell<usize>,
    s: &'static Rc<str>,
    id: &'static Cell<Option<StrId>>,
}
impl Pre {
    fn of(body: N, inner: &Rc<Sc>, slot: usize) -> Option<Pre> {
        let first = match &body.e {
            E::Op(K::And, a) if !a.is_empty() => &a[0],
            _ => body,
        };
        let E::Op(K::Eq, a) = &first.e else { return None };
        let E::Str(s, id) = &a[1].e else { return None };
        match slot_field(&a[0], inner) {
            Some((sl, field)) if sl == slot => Some(Pre { field, at: Cell::new(0), s, id }),
            _ => None,
        }
    }
    /// The conjunct is false for `x`. (Anything else, even an error, is left to the body.)
    #[inline]
    fn fails(&self, cx: &Cx, x: &Value) -> bool {
        match x {
            Value::Record(r) => match field_at(r, self.field, &self.at) {
                Ok(Value::Str(v)) => *v != cx.ev.str_node(self.s, self.id),
                _ => false,
            },
            _ => false,
        }
    }
}
/// `m.f` with `m` a name bound here to a slot: the slot and the field.
fn slot_field(n: N, sc: &Rc<Sc>) -> Option<(usize, StrId)> {
    let E::Dot { e, field } = &n.e else { return None };
    match &e.e {
        E::App { name, args, r, .. } if args.is_empty() && matches!(r.get(), Res::Local) => match lookup(sc, *name) {
            Found::Slot(slot) => Some((slot, *field)),
            _ => None,
        },
        _ => None,
    }
}
/// The first conditions of an action, tested where the state has its values before the plan is run
/// (`Plans::disabled`): most actions of a state are not enabled, and for one of those the test costs
/// a few loads where running the plan to its first false conjunct costs a frame, a `Cx` and a chain of
/// closures. `pc[self] = "lbl"` opens every action of a PlusCal algorithm.
/// The steps are the conjuncts the enumerator meets first, in its order, through conjunctions, LETs
/// and inlined definitions; a step is taken only where the plan evaluates the same thing next.
pub struct Quick {
    steps: Vec<QTest>,
}
/// A value in the current state that is found without evaluating anything: a variable, and from
/// there `t[c]` with `c` a constant of the action, `Head(t)`, `t.f`.
struct QTerm {
    var: usize,
    path: Vec<QPath>,
}
enum QPath {
    Elem(Value),
    Head,
    /// (where the field was in the record read last, as `field_at`)
    Field(StrId, Cell<usize>),
}
struct QTest {
    t: QTerm,
    k: QKind,
    /// `=` and `\in`; false for `#` and `\notin`
    want: bool,
}
/// What the term is compared with.
enum QKind {
    Str(&'static Rc<str>, &'static Cell<Option<StrId>>),
    Int(i64),
    Bool(bool),
    /// `<<>>`
    NoItems,
    /// `{}`
    NoElems,
    /// a constant of the action or of the model
    Val(Value),
    /// a constant definition: the value the tree-walker keeps on it once it has evaluated it
    Def(&'static Def),
    /// `c \in t`
    Has(Value),
    /// anabasis: integer order comparisons `t < c`, `t <= c`, `t > c`, `t >= c`
    Lt(i64),
    Le(i64),
    Gt(i64),
    Ge(i64),
}
impl QTerm {
    #[inline]
    fn get<'v>(&self, vs: &'v [Value]) -> Option<&'v Value> {
        let mut v = vs.get(self.var)?;
        for st in &self.path {
            v = match (st, v) {
                (QPath::Elem(x), _) => elem_of(v, x)?,
                (QPath::Head, Value::Tuple(t)) => t.first()?,
                (QPath::Field(f, at), Value::Record(r)) => {
                    let i = at.get();
                    if r.names.get(i) != Some(f) {
                        at.set(r.names.iter().position(|n| n == f)?);
                    }
                    &r.vals[at.get()]
                }
                _ => return None,
            };
        }
        Some(v)
    }
}
impl QTest {
    /// The value of the condition, when it has one that the plan would find too: only for a value of
    /// the kind compared with. Anything else (an error too) is None, and left to the plan.
    #[inline]
    fn holds(&self, ev: &Evaluator, vs: &[Value]) -> Option<bool> {
        let eq = match (&self.k, self.t.get(vs)?) {
            (QKind::Str(s, id), Value::Str(x)) => *x == ev.str_node(s, id),
            (QKind::Int(i), Value::Int(x)) => x == i,
            (QKind::Bool(b), Value::Bool(x)) => x == b,
            (QKind::NoItems, Value::Tuple(t)) => t.is_empty(),
            (QKind::NoElems, Value::Set(s)) => match &s.k {
                SetK::Enum(e) => e.is_empty(),
                _ => return None,
            },
            (QKind::Has(x), Value::Set(s)) if matches!(s.k, SetK::Enum(_)) => s.contains(x).ok()?,
            (QKind::Lt(i), Value::Int(x)) => x < i,
            (QKind::Le(i), Value::Int(x)) => x <= i,
            (QKind::Gt(i), Value::Int(x)) => x > i,
            (QKind::Ge(i), Value::Int(x)) => x >= i,
            (QKind::Val(y), x) => same(x, y)?,
            (QKind::Def(d), x) => match d.cache.borrow().as_ref() {
                Some(y) if plain(y) => same(x, y)?,
                // (not evaluated yet: the plan asks the tree-walker for it, at its time)
                _ => return None,
            },
            _ => return None,
        };
        Some(eq == self.want)
    }
}
/// `x = y` as `Comp::op` evaluates it for two values; None for an error.
#[inline]
fn same(x: &Value, y: &Value) -> Option<bool> {
    match scalar_cmp(x, y) {
        Some(c) => Some(c == std::cmp::Ordering::Equal),
        None => val_eq(x, y).ok(),
    }
}
impl Quick {
    /// One of the conditions is false in the state with the values `vs`, and those before it hold: the
    /// action gives no successor there. False when a condition has no value here (the plan decides).
    #[inline]
    fn disabled(&self, ev: &Evaluator, vs: &[Value]) -> bool {
        for t in &self.steps {
            match t.holds(ev, vs) {
                Some(true) => {}
                Some(false) => return true,
                None => return false,
            }
        }
        false
    }
}
/// A constant of the action: a number, or a name that stands for a value wherever the action runs.
fn qconst(n: N, sc: &Rc<Sc>, depth: u32) -> Option<Value> {
    match &n.e {
        E::Num(v) => Some(Value::Int(*v)),
        E::App { name, args, r, .. } if args.is_empty() && matches!(r.get(), Res::Local) && depth < 8 => match lookup(sc, *name) {
            Found::Const(v) => Some(v),
            Found::Arg(a) => match &a.k {
                ScK::Arg { bd: ArgBd::Const(v), .. } => Some(v.clone()),
                ScK::Arg { node, sc: asc, .. } => qconst(node, asc, depth + 1),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}
/// `n` as a `QTerm`, when it is one: what a use of the name of a LET definition without parameters or
/// of a parameter of an inlined definition evaluates is looked through.
fn qterm(n: N, sc: &Rc<Sc>, depth: u32) -> Option<QTerm> {
    if depth > 8 {
        return None;
    }
    match &n.e {
        E::App { name, args, r, .. } => match r.get() {
            // (not a variable with a substitution, which the tree-walker reads)
            Res::Decl(d) if d.is_var && d.idx.get() >= 0 && args.is_empty() && d.subst.get().is_none() => Some(QTerm { var: d.idx.get() as usize, path: vec![] }),
            Res::Def(d) => {
                let d = d.over.get().unwrap_or(d);
                let bi = d.builtin.get()?;
                if bi.lazy || bi.ops != 0 || args.len() != 1 || name_str(d.module).as_ref() != "Sequences" || name_str(d.name).as_ref() != "Head" {
                    return None;
                }
                let mut t = qterm(&args[0], sc, depth + 1)?;
                t.path.push(QPath::Head);
                Some(t)
            }
            Res::Local if args.is_empty() => match lookup(sc, *name) {
                Found::Let(def_sc, head) => match &def_sc.k {
                    ScK::Let { d, .. } if d.params.is_empty() => qterm(&d.body, &head, depth + 1),
                    _ => None,
                },
                Found::Arg(a) => match &a.k {
                    ScK::Arg { node, sc: asc, bd: ArgBd::ByName { .. }, .. } => qterm(node, asc, depth + 1),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        },
        E::FnApp { f, args } if args.len() == 1 => {
            let mut t = qterm(f, sc, depth + 1)?;
            // (a tuple is looked for another way: `elem_of`)
            let x = qconst(&args[0], sc, 0).filter(|x| !matches!(x, Value::Tuple(_)))?;
            t.path.push(QPath::Elem(x));
            Some(t)
        }
        E::Dot { e, field } => {
            let mut t = qterm(e, sc, depth + 1)?;
            t.path.push(QPath::Field(*field, Cell::new(0)));
            Some(t)
        }
        _ => None,
    }
}
/// The conjunct `n` of an action as a `QTest`: `t = c` and `t # c` with `c` a literal or a constant,
/// `c \in t` and `c \notin t` with a constant of the action, `t` and `~t`, for the forms that
/// `act_inner1` compiles as a plain condition (`guard`) and `Comp::expr` evaluates as `QTest::holds` does.
fn qtest(n: N, sc: &Rc<Sc>) -> Option<QTest> {
    let k = match &n.e {
        // (a Boolean in the state: `active[i]` with `active` a variable, `v`, `t.f`, as `act_inner1`
        // takes them for conditions)
        E::FnApp { f, .. } if var_of(f).is_some() => return Some(QTest { t: qterm(n, sc, 0)?, k: QKind::Bool(true), want: true }),
        E::App { args, r, .. } if args.is_empty() && matches!(r.get(), Res::Decl(_)) => return Some(QTest { t: qterm(n, sc, 0)?, k: QKind::Bool(true), want: true }),
        E::Dot { .. } => return Some(QTest { t: qterm(n, sc, 0)?, k: QKind::Bool(true), want: true }),
        E::Op(K::Not, a) => return Some(QTest { t: qterm(&a[0], sc, 0)?, k: QKind::Bool(true), want: false }),
        // anabasis: integer order comparisons against constants (e.g. `left > 0`, `crashes < N`)
        E::App { args, r, .. } if args.len() == 2 => {
            let Res::Def(d) = r.get() else { return None };
            if d.over.get().is_some() {
                return None;
            }
            let arith = d.builtin.get()?.arith;
            if !(3..=6).contains(&arith) {
                return None;
            }
            let named = matches!(&args[0].e, E::App { args: a0, r: r0, .. } if a0.is_empty() && !matches!(r0.get(), Res::Decl(_)));
            let rhs = match &args[1].e {
                E::Num(v) => Some(*v),
                E::App { args: ra, r: rr, .. } if ra.is_empty() => match rr.get() {
                    Res::Decl(d) if !d.is_var && d.subst.get().is_none() => match d.value.borrow().as_ref() {
                        Some(Value::Int(v)) => Some(*v),
                        _ => None,
                    },
                    Res::Local => match qconst(&args[1], sc, 0) {
                        Some(Value::Int(v)) => Some(v),
                        _ => None,
                    },
                    _ => None,
                },
                _ => match qconst(&args[1], sc, 0) {
                    Some(Value::Int(v)) => Some(v),
                    _ => None,
                },
            }?;
            let kind = match arith {
                3 => QKind::Lt(rhs),
                4 => QKind::Gt(rhs),
                5 => QKind::Le(rhs),
                6 => QKind::Ge(rhs),
                _ => unreachable!(),
            };
            return Some(QTest { t: qterm(&args[0], sc, 0).filter(|_| !named)?, k: kind, want: true });
        }
        E::Op(k, _) => k,
        _ => return None,
    };
    let E::Op(_, a) = &n.e else { return None };
    match k {
        K::Eq | K::Ne => {
            let eq = *k == K::Eq;
            // (the name of a LET definition or of a parameter alone is the enumerator's to enter)
            let named = matches!(&a[0].e, E::App { args, r, .. } if args.is_empty() && !matches!(r.get(), Res::Decl(_)));
            let k = match &a[1].e {
                E::Str(s, id) => QKind::Str(s, id),
                E::Num(v) => QKind::Int(*v),
                E::Bool(b) => QKind::Bool(*b),
                E::Op(K::Tuple, e) if e.is_empty() => QKind::NoItems,
                E::Op(K::SetEnum, e) if e.is_empty() => QKind::NoElems,
                E::App { args, r, .. } if args.is_empty() => match r.get() {
                    Res::Local => QKind::Val(qconst(&a[1], sc, 0)?),
                    Res::Decl(d) if !d.is_var && d.subst.get().is_none() => QKind::Val(d.value.borrow().clone().filter(plain)?),
                    Res::Def(d) => {
                        // (as `Comp::def_app` takes a constant definition)
                        let d = d.over.get().unwrap_or(d);
                        if d.builtin.get().is_some() || d.body.get().is_none() || d.inst.is_some() || !d.params.is_empty() || crate::modules::def_level(d) != 0 {
                            return None;
                        }
                        QKind::Def(d)
                    }
                    _ => return None,
                },
                _ => return None,
            };
            Some(QTest { t: qterm(&a[0], sc, 0).filter(|_| !named)?, k, want: eq })
        }
        K::In | K::NotIn => {
            let x = match &a[0].e {
                E::Num(v) => Value::Int(*v),
                E::App { name, args, r, .. } if args.is_empty() && matches!(r.get(), Res::Local) => match lookup(sc, *name) {
                    Found::Const(v) => v,
                    _ => return None,
                },
                _ => return None,
            };
            Some(QTest { t: qterm(&a[1], sc, 0)?, k: QKind::Has(x), want: *k == K::In })
        }
        _ => None,
    }
}
/// An operand whose value is at hand when the code runs, so that it is looked at without a call and
/// a copy to drop again: a number, a constant of the action (Next is taken apart over the values of
/// its outer quantifiers, so `p` in `\E p \in Proc : Receive(p)` is one), or a bound variable in its
/// slot.
enum Hand {
    Const(Value),
    Slot(usize),
}
impl Hand {
    #[inline]
    fn with<'a, T>(&self, cx: &Cx<'a>, f: impl FnOnce(&Value) -> Option<T>) -> Option<T> {
        match self {
            Hand::Const(v) => f(v),
            Hand::Slot(slot) => cx.f.with(|fv| f(fv.get(*slot)?)),
        }
    }
}
fn hand(n: N, sc: &Rc<Sc>) -> Option<Hand> {
    match &n.e {
        E::Num(v) => Some(Hand::Const(Value::Int(*v))),
        E::App { name, args, r, .. } if args.is_empty() && matches!(r.get(), Res::Local) => match lookup(sc, *name) {
            Found::Slot(slot) => Some(Hand::Slot(slot)),
            Found::Const(v) => Some(Hand::Const(v)),
            Found::Arg(a) => match &a.k {
                ScK::Arg { bd: ArgBd::Const(v), .. } => Some(Hand::Const(v.clone())),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}
/// The field names of a record constructor in sorted order, and where each comes from.
fn rec_shape<'a>(fields: &[(StrId, Node)], shape: &'a OnceCell<RecShape>) -> &'a RecShape {
    shape.get_or_init(|| {
        let mut idx: Vec<usize> = (0..fields.len()).collect();
        idx.sort_by_key(|&i| fields[i].0 .0);
        let sorted = idx.iter().enumerate().all(|(i, &j)| i == j);
        RecShape { names: Rc::new(idx.iter().map(|&i| fields[i].0).collect()), order: if sorted { None } else { Some(idx) } }
    })
}
/// `s \cup {e}` (add) or `s \ {e}` for an explicit set; None for the general code to decide.
fn set_one(s: &Rc<SetV>, e: &Value, add: bool) -> Option<Value> {
    let es = match &s.k {
        SetK::Enum(es) => es,
        _ => return None,
    };
    let (i, found) = locate(es, e)?;
    if found == add {
        return Some(Value::Set(s.clone()));
    }
    let mut out = Vec::with_capacity(if add { es.len() + 1 } else { es.len() - 1 });
    out.extend_from_slice(&es[..i]);
    if add {
        out.push(e.clone());
        out.extend_from_slice(&es[i..]);
    } else {
        out.extend_from_slice(&es[i + 1..]);
    }
    Some(SetV::of(out))
}

enum Found {
    Slot(usize),
    Const(Value),
    /// a LET definition: its scope node and the head of its group
    Let(Rc<Sc>, Rc<Sc>),
    Arg(Rc<Sc>),
    Param { idx: usize, slot: usize },
    No,
}

fn lookup(sc: &Rc<Sc>, nm: Name) -> Found {
    let mut cur = Some(sc);
    let mut head: Option<&Rc<Sc>> = None;
    while let Some(s) = cur {
        match &s.k {
            ScK::Slot { name, slot } if *name == nm => return Found::Slot(*slot),
            ScK::Arg { name, .. } if *name == nm => return Found::Arg(s.clone()),
            ScK::Param { name, idx, slot, .. } if *name == nm => return Found::Param { idx: *idx, slot: *slot },
            ScK::Let { d, head: h, .. } => {
                if *h {
                    head = Some(s);
                }
                if d.name == nm {
                    return match head {
                        Some(h) => Found::Let(s.clone(), h.clone()),
                        None => Found::No,
                    };
                }
            }
            ScK::RootVal { name, v } if *name == nm => return Found::Const(v.clone()),
            ScK::Root(_) => return Found::No,
            _ => {}
        }
        cur = s.next.as_ref();
    }
    Found::No
}
fn lookup_at(sc: &Rc<Sc>) -> Option<usize> {
    let mut cur = Some(sc);
    while let Some(s) = cur {
        if let ScK::At { slot } = &s.k {
            return Some(*slot);
        }
        cur = s.next.as_ref();
    }
    None
}
fn push(sc: &Rc<Sc>, k: ScK) -> Rc<Sc> {
    Rc::new(Sc { k, next: Some(sc.clone()) })
}
/// Several bounds, several names per bound, tuple patterns: `\E x, y \in S, <<a, b>> \in T : ...`.
struct Bnds {
    sets: Vec<CE>,
    /// one entry per bound name or tuple pattern, in the order written
    flat: Vec<FlatB>,
}
struct FlatB {
    set: usize,
    slots: Vec<usize>,
    tuple: bool,
}
impl Bnds {
    /// Calls `f` for every binding, in the tree-walker's order (the first name varies fastest), until it
    /// returns true; all the sets are evaluated and enumerated before the first binding. With `walk`, for a
    /// caller that keeps nothing per binding, a set too large to keep is not built: its elements are made
    /// one at a time (`SetV::walk`), as the tree-walker's `walk_bindings` makes them.
    fn each(&self, cx: &Cx, walk: bool, f: &mut dyn FnMut() -> R<bool>) -> R<bool> {
        #[inline(always)]
        fn elems(s: &SetV, walk: bool) -> R<Elems<'_>> {
            if walk { s.walk() } else { Ok(Elems::Kept(s.elems()?)) }
        }
        #[inline(always)]
        fn bind(fb: &FlatB, cx: &Cx, v: &Value) -> R<()> {
            if fb.tuple {
                match v {
                    Value::Tuple(t) if t.len() == fb.slots.len() => {
                        for (j, &s) in fb.slots.iter().enumerate() {
                            cx.f.set(s, t[j].clone());
                        }
                    }
                    _ => return bail(),
                }
            } else {
                cx.f.set(fb.slots[0], v.clone());
            }
            Ok(())
        }
        let mut sets: Vec<Rc<SetV>> = Vec::with_capacity(self.sets.len());
        for s in &self.sets {
            let s = as_set(s(cx)?)?;
            elems(&s, walk)?;
            sets.push(s);
        }
        fn rec(b: &Bnds, sets: &[Rc<SetV>], i: isize, cx: &Cx, walk: bool, f: &mut dyn FnMut() -> R<bool>) -> R<bool> {
            if i < 0 {
                crate::eval::cancel_point()?; // anabasis: here and in the loops below, a deadline
                return f();
            }
            let fb = &b.flat[i as usize];
            let es = match elems(&sets[fb.set], walk)? {
                Elems::Kept(es) => es,
                made => {
                    return made.until(&mut |v| {
                        bind(fb, cx, v)?;
                        rec(b, sets, i - 1, cx, walk, &mut *f)
                    })
                }
            };
            for v in es {
                bind(fb, cx, v)?;
                if rec(b, sets, i - 1, cx, walk, f)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        rec(self, &sets, self.flat.len() as isize - 1, cx, walk, f)
    }
}
fn simple_bound(bounds: &'static [Bound]) -> Option<(Name, N)> {
    if bounds.len() != 1 {
        return None;
    }
    one_bound(&bounds[0])
}
fn one_bound(b: &'static Bound) -> Option<(Name, N)> {
    match (&b.names, &b.tuple, &b.set) {
        (Some(ns), None, Some(set)) if ns.len() == 1 => Some((ns[0], set)),
        _ => None,
    }
}
/// `n` does not depend on the state, on a bound variable, a parameter or a LET definition: its value is
/// the same wherever it is evaluated. (A conservative test: an expression that binds names of its own is
/// not taken.)
fn closed_const(n: N) -> bool {
    fn walk(n: N) -> bool {
        match &n.e {
            E::Num(_) | E::Str(..) | E::Bool(_) => true,
            E::Op(_, a) => a.iter().all(walk),
            E::App { args, sel: None, r, .. } => {
                args.iter().all(walk)
                    && match r.get() {
                        Res::Decl(d) => !d.is_var,
                        Res::Def(d) => d.over.get().unwrap_or(d).inst.is_none(),
                        _ => false,
                    }
            }
            E::Rec(fields, _) => fields.iter().all(|(_, x)| walk(x)),
            _ => false,
        }
    }
    walk(n) && crate::modules::level_of(n) == 0
}
fn var_of(n: N) -> Option<usize> {
    if let E::App { args, r, .. } = &n.e {
        if let Res::Decl(d) = r.get() {
            if d.is_var && d.idx.get() >= 0 && args.is_empty() {
                return Some(d.idx.get() as usize);
            }
        }
    }
    None
}

impl Comp {
    fn new(cache: bool, plan_id: u32) -> Comp {
        // anabasis: initialise `let_caches`
        Comp { nslots: 0, stack: vec![], budget: 20_000, unstable: false, shape: None, shape_ok: false, dshape: None, dshape_ok: false, cache, top: false, descend: false, cache_slots: vec![], top_slots: vec![], units: 0, unit_stats: vec![], plan_id, skel: None, skel_out: None, quick: vec![], quick_open: false, recs: Default::default(), reaches: Default::default(), fnpts: Default::default(), rec_seen: false, nfb: 0, held: vec![], let_caches: vec![] }
    }
    /// The compiled bounds of a quantifier and the scope of its body. None when a bound has no set.
    fn bounds(&mut self, bounds: &'static [Bound], sc: &Rc<Sc>) -> Option<(Bnds, Rc<Sc>)> {
        if bounds.iter().any(|b| b.set.is_none() || (b.names.is_none() && b.tuple.is_none())) {
            return None;
        }
        let mut sets = vec![];
        let mut flat: Vec<(FlatB, Vec<Name>)> = vec![];
        for (i, b) in bounds.iter().enumerate() {
            sets.push(self.expr(b.set.as_ref().unwrap(), sc));
            if let Some(t) = &b.tuple {
                let slots = t.iter().map(|_| self.slot()).collect();
                flat.push((FlatB { set: i, slots, tuple: true }, t.clone()));
            } else {
                for nm in b.names.as_ref().unwrap() {
                    let s = self.slot();
                    flat.push((FlatB { set: i, slots: vec![s], tuple: false }, vec![*nm]));
                }
            }
        }
        // the last name is the outermost loop, so it is bound first
        let mut inner = sc.clone();
        for (fb, names) in flat.iter().rev() {
            for (j, nm) in names.iter().enumerate() {
                inner = push(&inner, ScK::Slot { name: *nm, slot: fb.slots[j] });
            }
        }
        Some((Bnds { sets, flat: flat.into_iter().map(|x| x.0).collect() }, inner))
    }
    fn slot(&mut self) -> usize {
        self.nslots += 1;
        self.nslots - 1
    }
    fn fallback(&mut self, n: N, sc: &Rc<Sc>) -> CE {
        if level_of(n) >= 2 {
            self.unstable = true;
        }
        self.nfb += 1;
        fb(n, sc)
    }

    /// The scope and prologue for inlining a definition: its parameters bound by name to the arguments.
    /// `base` is the scope the body sees under its parameters. None when the call cannot be inlined.
    fn bind_args(&mut self, params: &'static [Param], args: &'static [Node], base: Rc<Sc>, sc: &Rc<Sc>) -> Option<(Rc<Sc>, Vec<PreOp>)> {
        if params.len() != args.len() || params.iter().any(|p| p.arity != 0) {
            return None;
        }
        let mut inner = base;
        let mut clear = vec![];
        for (p, a) in params.iter().zip(args.iter()) {
            if matches!(a.e, E::Lambda { .. }) {
                return None;
            }
            let bd = match &a.e {
                E::Num(v) => ArgBd::Const(Value::Int(*v)),
                E::Bool(b) => ArgBd::Const(Value::Bool(*b)),
                _ => {
                    let was = std::mem::replace(&mut self.unstable, false);
                    let was_rec = std::mem::replace(&mut self.rec_seen, false);
                    let ce = self.expr(a, sc);
                    let lazy = self.lazy_arg(a, sc);
                    let stable = !self.unstable;
                    self.unstable |= was;
                    let rec = self.rec_seen;
                    self.rec_seen |= was_rec;
                    // a value that cannot change during the call is kept in a slot after its first use
                    // (not worth it for a string or a name that is itself a slot or a constant)
                    let trivial = matches!(a.e, E::Str(..))
                        || matches!(&a.e, E::App { name, args, r, .. } if args.is_empty() && matches!(r.get(), Res::Local) && matches!(lookup(sc, *name), Found::Slot(_) | Found::Const(_)));
                    if matches!(a.e, E::Str(..)) {
                        clear.push(PreOp::Intern(a));
                    }
                    let cache = if stable && !trivial {
                        let s = self.slot();
                        self.cache_slots.push(s);
                        clear.push(PreOp::Clear(s));
                        Some(s)
                    } else {
                        None
                    };
                    ArgBd::ByName { ce: Rc::new(ce), lazy, cache, stable, rec }
                }
            };
            inner = push(&inner, ScK::Arg { name: p.name, node: a, sc: sc.clone(), bd });
        }
        Some((inner, clear))
    }

    /// What a use of a by-name binding evaluates. `whole`: the slot may hold a function that a use as
    /// `f[x]` left unevaluated (`lazy_arg`), which is not the value of any other use: the tree-walker
    /// evaluates it in full there (`unthunk`).
    fn by_name(ce: Rc<CE>, cache: Option<usize>, whole: bool) -> CE {
        match cache {
            None => Box::new(move |cx| ce(cx)),
            Some(slot) => Box::new(move |cx| {
                let v = cx.f.get(slot);
                if !matches!(v, Value::Undef) && !(whole && matches!(v, Value::LazyFcn(_))) {
                    return Ok(v);
                }
                let v = ce(cx)?;
                cx.f.set(slot, v.clone());
                Ok(v)
            }),
        }
    }

    /// What a use of a parameter of a recursive definition evaluates: the argument, in the caller's
    /// frame, the first time. `lazy`: the use is as the function of `f[x]`.
    fn param(idx: usize, slot: usize, lazy: bool) -> CE {
        Box::new(move |cx| {
            let v = cx.f.get(slot);
            // (a function that a use as `f[x]` left unevaluated is not the value of another use)
            if !matches!(v, Value::Undef) && (lazy || !matches!(v, Value::LazyFcn(_))) {
                return Ok(v);
            }
            let Some((call, up)) = cx.call else { return bail() };
            let a = &call.args[idx];
            let v = match &a.lazy {
                Some(l) if lazy => l(up)?,
                _ => (a.ce)(up)?,
            };
            cx.f.set(slot, v.clone());
            Ok(v)
        })
    }

    /// What the function `f` of `f[x]` evaluates to when the tree-walker would not evaluate it as an
    /// ordinary expression (`eval_fn_operand`): a function constructor stays unevaluated, a `LazyFcn`,
    /// and is applied at the one argument. None: `f` is not of the kinds handled here.
    fn lazy_operand(&mut self, f: N, sc: &Rc<Sc>) -> Option<CE> {
        let E::App { name, args, r, .. } = &f.e else { return None };
        if !args.is_empty() {
            return None;
        }
        match r.get() {
            Res::Local => match lookup(sc, *name) {
                Found::Param { idx, slot } => {
                    self.rec_seen = true;
                    Some(Comp::param(idx, slot, true))
                }
                // a parameter shares the value of its argument, whichever way it is used first
                Found::Arg(a) => match &a.k {
                    ScK::Arg { bd: ArgBd::ByName { lazy: Some(l), cache, stable, rec, .. }, .. } => {
                        if !*stable {
                            self.unstable = true;
                        }
                        self.rec_seen |= *rec;
                        Some(Comp::by_name(l.clone(), *cache, false))
                    }
                    _ => None,
                },
                _ => None,
            },
            Res::Def(d) => {
                // a definition that is a function constructor: `f[x \in S] == e`
                let d = d.resolved();
                let body = d.body.get()?;
                if d.builtin.get().is_some() || d.inst.is_some() || !d.params.is_empty() || !matches!(body.e, E::FnDef { .. }) {
                    return None;
                }
                let level = crate::modules::def_level(d);
                if level >= 2 {
                    // (what reads the next state is left to the tree-walker, see `fallback`)
                    return None;
                }
                if level == 0 {
                    // a constant: the tree-walker evaluates it once and keeps the value on the definition
                    return Some(Box::new(move |cx| {
                        if let Some(v) = d.cache.borrow().as_ref() {
                            return Ok(v.clone());
                        }
                        cx.fallbacks.set(cx.fallbacks.get() + 1);
                        cx.ev.eval_lazy(f, &None)
                    }));
                }
                self.fn_pt(body);
                let id = body as *const Node as usize;
                if !self.fnpts.borrow().get(&id).is_some_and(|p| p.memo.is_some()) {
                    return Some(Box::new(move |_| Ok(Value::LazyFcn(LazyFcn::new(body, None)))));
                }
                // one function for the run of the plan, whose state does not change (`FnMemo`), so that its
                // domain is evaluated once: not while the step cache records what is read, nor while the
                // initial states are built in a state that changes in place
                let last: RefCell<(u64, Option<Rc<LazyFcn>>)> = RefCell::new((0, None));
                Some(Box::new(move |cx| {
                    if cx.rec_on.get() || cx.ev.init_mode.get() {
                        return Ok(Value::LazyFcn(LazyFcn::new(body, None)));
                    }
                    let run = cx.ev.plan_run.get();
                    let mut l = last.borrow_mut();
                    match &l.1 {
                        Some(f) if l.0 == run => Ok(Value::LazyFcn(f.clone())),
                        _ => {
                            let f = LazyFcn::new(body, None);
                            *l = (run, Some(f.clone()));
                            Ok(Value::LazyFcn(f))
                        }
                    }
                }))
            }
            _ => None,
        }
    }
    /// The `lazy` of a by-name binding of `a`: set when a use as the function of `f[x]` evaluates
    /// something else than an ordinary use.
    fn lazy_arg(&mut self, a: N, sc: &Rc<Sc>) -> Option<Rc<CE>> {
        self.lazy_operand(a, sc).map(Rc::new)
    }

    /// Compiles the function constructor `fd` for application (`FnPt`), unless it is recursive.
    fn fn_pt(&mut self, fd: N) {
        let E::FnDef { bounds, body, is_rec, .. } = &fd.e else { return };
        let id = fd as *const Node as usize;
        if is_rec.get() || self.fnpts.borrow().contains_key(&id) || bounds.iter().any(|b| b.set.is_none() || (b.names.is_none() && b.tuple.is_none())) {
            return;
        }
        // (a value kept may be given again only where evaluating it again gives the same and does nothing,
        // and reads nothing of the next state, which changes while an action is evaluated)
        let memo = (crate::modules::level_of(fd) <= 1 && same_again(fd)).then(|| FnMemo { run: Cell::new(0), map: RefCell::new(Default::default()), dense: RefCell::default(), asked: Cell::new(0), found: Cell::new(0), off: Cell::new(false) });
        if memo.is_some() {
            FN_MEMOS.with(|m| m.set(m.get() + 1));
        }
        let pt = Rc::new(FnPt { sets: OnceCell::new(), pats: OnceCell::new(), body: OnceCell::new(), nslots: Cell::new(0), pool: RefCell::new(vec![]), memo });
        // (noted before its parts are compiled: they may apply the function again, through another one)
        self.fnpts.borrow_mut().insert(id, pt.clone());
        let saved = self.enter_fn();
        let root = Rc::new(Sc { k: ScK::Root(None), next: None });
        let sets: Vec<CE> = bounds.iter().map(|b| self.expr(b.set.as_ref().unwrap(), &root)).collect();
        let mut inner = root;
        let mut pats = vec![];
        for (i, b) in bounds.iter().enumerate() {
            let names = b.tuple.as_ref().or(b.names.as_ref()).unwrap();
            let slots: Vec<usize> = names.iter().map(|_| self.slot()).collect();
            for (nm, s) in names.iter().zip(&slots) {
                inner = push(&inner, ScK::Slot { name: *nm, slot: *s });
            }
            pats.push((i, if b.tuple.is_some() { Pat::Tuple(slots) } else { Pat::Names(slots) }));
        }
        let b = self.expr(body, &inner);
        pt.nslots.set(self.nslots);
        self.leave_fn(saved);
        let _ = (pt.sets.set(sets), pt.pats.set(pats), pt.body.set(b));
    }
    /// Starts compiling code that runs in a frame of its own; `leave_fn` goes back to the caller's.
    fn enter_fn(&mut self) -> (usize, Vec<usize>, Vec<usize>, bool) {
        (std::mem::replace(&mut self.nslots, 0), std::mem::take(&mut self.stack), std::mem::take(&mut self.cache_slots), std::mem::replace(&mut self.unstable, false))
    }
    fn leave_fn(&mut self, saved: (usize, Vec<usize>, Vec<usize>, bool)) {
        (self.nslots, self.stack, self.cache_slots, self.unstable) = saved;
    }

    /// The compiled body of a LET definition without parameters (compiled once, on first use).
    /// `n`, `sc`: the use being compiled.
    fn let_value(&mut self, n: N, sc: &Rc<Sc>, def_sc: &Rc<Sc>, head: &Rc<Sc>) -> Option<CE> {
        if let ScK::Let { d, cache, ce, .. } = &def_sc.k {
            if !d.params.is_empty() {
                return None;
            }
            if ce.borrow().is_none() {
                let id = *d as *const DefNode as usize;
                if self.stack.contains(&id) {
                    return None;
                }
                self.stack.push(id);
                let was = std::mem::replace(&mut self.unstable, false);
                let was_rec = std::mem::replace(&mut self.rec_seen, false);
                let body = self.expr(&d.body, head);
                let stable = !self.unstable;
                self.unstable |= was;
                let rec = self.rec_seen;
                self.rec_seen |= was_rec;
                self.stack.pop();
                let keys = if stable && !rec && !crate::modules::let_closed(d) { memo_keys(d, head) } else { None };
                let body = match keys {
                    Some(keys) => memo_let(body, keys),
                    None => body,
                };
                *ce.borrow_mut() = Some((Rc::new(body), stable, rec));
                // anabasis: clear after compilation so fallback closures capturing `head` do not form an Rc cycle
                self.let_caches.push(def_sc.clone());
            }
            let (c, stable, rec) = ce.borrow().as_ref().unwrap().clone();
            if !stable {
                self.unstable = true;
            }
            self.rec_seen |= rec;
            let by_name = Comp::by_name(c, if stable { Some(*cache) } else { None }, false);
            if !crate::modules::let_closed(d) {
                return Some(by_name);
            }
            // A closed constant: the tree-walker keeps its value on the definition after the first
            // evaluation, when it can (`force_let`). It is asked once, and the value taken from there.
            let d = *d;
            let first = fb(n, sc);
            let asked = Cell::new(false);
            return Some(Box::new(move |cx| {
                if let Some(v) = d.cval.borrow().as_ref() {
                    return Ok(v.clone());
                }
                if !asked.replace(true) {
                    return first(cx);
                }
                by_name(cx)
            }));
        }
        None
    }

    /// The scope of a LET body: one node per definition, as the tree-walker's `bind_let`.
    fn let_scope(&mut self, defs: &'static [LetDef], sc: &Rc<Sc>) -> Option<(Rc<Sc>, Vec<PreOp>)> {
        let mut inner = sc.clone();
        let mut clear = vec![];
        let n = defs.len();
        for (i, d) in defs.iter().enumerate() {
            let d = match d {
                LetDef::Def(d) => d,
                LetDef::Inst(_) => return None,
            };
            let cache = self.slot();
            self.cache_slots.push(cache);
            clear.push(PreOp::Clear(cache));
            inner = push(&inner, ScK::Let { d, defs, below: sc.clone(), head: i + 1 == n, cache, ce: RefCell::new(None), root: false });
        }
        if n == 0 {
            return None;
        }
        Some((inner, clear))
    }

    /// Can the function operand of `f[x]` / `DOMAIN f` be evaluated as an ordinary value? (The tree-walker
    /// keeps a function constructor unevaluated there.)
    fn operand_ok(&self, f: N, sc: &Rc<Sc>) -> bool {
        if tail_fn(f) {
            return false;
        }
        match &f.e {
            E::App { name, args, r, .. } if args.is_empty() => match r.get() {
                Res::Local => match lookup(sc, *name) {
                    Found::Slot(_) | Found::Const(_) => true,
                    Found::Arg(a) => match &a.k {
                        ScK::Arg { node, sc: asc, .. } => self.operand_ok(node, asc),
                        _ => false,
                    },
                    // a LET definition that cannot be a function constructor: the tree-walker evaluates it in full
                    Found::Let(d, _) => matches!(&d.k, ScK::Let { d, .. } if d.params.is_empty()),
                    _ => false,
                },
                Res::Decl(d) => d.subst.get().is_none(),
                Res::Def(_) => false,
                Res::None => false,
            },
            E::Dot { .. } | E::FnApp { .. } | E::Except { .. } | E::Rec(..) => true,
            E::Op(K::Tuple, _) => true,
            _ => false,
        }
    }

    fn expr(&mut self, n: N, sc: &Rc<Sc>) -> CE {
        self.shape = None;
        self.shape_ok = false;
        self.dshape = None;
        self.dshape_ok = false;
        let ce = self.expr0(n, sc);
        if !std::mem::replace(&mut self.shape_ok, false) {
            self.shape = None;
        }
        if !std::mem::replace(&mut self.dshape_ok, false) {
            self.dshape = None;
        }
        ce
    }
    /// Passes the shape of an inlined body on to the caller of the inlining: the slots of the call are
    /// reset before the element is computed.
    fn keep_shape(&mut self, clear: &[PreOp]) {
        if let Some(sh) = &mut self.shape {
            sh.clear.extend_from_slice(clear);
            self.shape_ok = true;
        }
        if let Some(d) = self.dshape.take() {
            let pre = clear.to_vec();
            let prog = d.prog.clone();
            self.dshape = Some(DShape {
                var: d.var,
                direct: d.direct && pre.is_empty(),
                prog: Rc::new(move |cx, ops| {
                    run_pre(&pre, cx);
                    prog(cx, ops)
                }),
            });
            self.dshape_ok = true;
        }
    }
    fn expr0(&mut self, n: N, sc: &Rc<Sc>) -> CE {
        self.budget -= 1;
        if self.budget < 0 {
            return self.fallback(n, sc);
        }
        match &n.e {
            E::Num(v) => {
                let v = *v;
                Box::new(move |_| Ok(Value::Int(v)))
            }
            E::Bool(b) => {
                let b = *b;
                Box::new(move |_| Ok(Value::Bool(b)))
            }
            E::Str(s, id) => Box::new(move |cx| Ok(Value::Str(cx.ev.str_node(s, id)))),
            E::At => match lookup_at(sc) {
                Some(slot) => Box::new(move |cx| Ok(cx.f.get(slot))),
                None => self.fallback(n, sc),
            },
            E::App { name, args, r, .. } => {
                match r.get() {
                    Res::Local => match lookup(sc, *name) {
                        Found::Slot(slot) if args.is_empty() => Box::new(move |cx| Ok(cx.f.get(slot))),
                        Found::Const(v) if args.is_empty() => Box::new(move |_| Ok(v.clone())),
                        Found::Arg(a) if args.is_empty() => match &a.k {
                            ScK::Arg { bd: ArgBd::Const(v), .. } => {
                                let v = v.clone();
                                Box::new(move |_| Ok(v.clone()))
                            }
                            ScK::Arg { bd: ArgBd::ByName { ce, lazy, cache, stable, rec }, .. } => {
                                if !*stable {
                                    self.unstable = true;
                                }
                                self.rec_seen |= *rec;
                                Comp::by_name(ce.clone(), *cache, lazy.is_some())
                            }
                            _ => self.fallback(n, sc),
                        },
                        Found::Param { idx, slot } if args.is_empty() => {
                            // (the argument is the caller's: it may call the definition again)
                            self.rec_seen = true;
                            Comp::param(idx, slot, false)
                        }
                        Found::Let(def_sc, head) => {
                            let d = match &def_sc.k {
                                ScK::Let { d, .. } => *d,
                                _ => unreachable!(),
                            };
                            if d.params.is_empty() {
                                if !args.is_empty() {
                                    return self.fallback(n, sc);
                                }
                                match self.let_value(n, sc, &def_sc, &head) {
                                    Some(ce) => ce,
                                    None => self.fallback(n, sc),
                                }
                            } else {
                                // a LET operator applied to arguments: its body, inlined
                                let id = d as *const DefNode as usize;
                                if self.stack.contains(&id) || self.stack.len() > 40 {
                                    return self.fallback(n, sc);
                                }
                                match self.bind_args(&d.params, args, head.clone(), sc) {
                                    Some((inner, clear)) => {
                                        self.stack.push(id);
                                        let body = self.expr(&d.body, &inner);
                                        self.stack.pop();
                                        with_clear(clear, body)
                                    }
                                    None => self.fallback(n, sc),
                                }
                            }
                        }
                        _ => self.fallback(n, sc),
                    },
                    Res::Decl(d) => {
                        if !args.is_empty() || d.subst.get().is_some() {
                            return self.fallback(n, sc);
                        }
                        if d.is_var {
                            let idx = d.idx.get();
                            if idx < 0 {
                                return self.fallback(n, sc);
                            }
                            let idx = idx as usize;
                            self.dshape = Some(DShape { var: idx, direct: true, prog: Rc::new(|_, _| Ok(true)) });
                            self.dshape_ok = true;
                            return Box::new(move |cx| {
                                let v = cx.cur.get(idx);
                                if matches!(v, Value::Undef) {
                                    return bail();
                                }
                                if cx.rec_on.get() {
                                    cx.rec.borrow_mut().reads.push((Loc::Whole(idx as u32), v.clone()));
                                }
                                Ok(v)
                            });
                        }
                        let v = d.value.borrow().clone();
                        match v {
                            Some(v) if plain(&v) => Box::new(move |_| Ok(v.clone())),
                            _ => self.fallback(n, sc),
                        }
                    }
                    Res::Def(d) => self.def_app(n, d, args, sc),
                    Res::None => self.fallback(n, sc),
                }
            }
            E::Op(k, a) => self.op(n, *k, a, sc),
            E::Case { arms, other } => {
                let arms: Vec<(CE, CE)> = arms.iter().map(|(c, e)| (self.expr(c, sc), self.expr(e, sc))).collect();
                let other = other.as_ref().map(|o| self.expr(o, sc));
                Box::new(move |cx| {
                    for (c, e) in &arms {
                        if truth(c(cx)?)? {
                            return e(cx);
                        }
                    }
                    match &other {
                        Some(o) => o(cx),
                        None => bail(),
                    }
                })
            }
            E::Let { defs, body } => match self.let_scope(defs, sc) {
                Some((inner, clear)) => {
                    let body = self.expr(body, &inner);
                    with_clear(clear, body)
                }
                None => self.fallback(n, sc),
            },
            E::Quant { forall, bounds, body } => {
                let (nm, set) = match simple_bound(bounds) {
                    Some(x) => x,
                    None => {
                        let (b, inner) = match self.bounds(bounds, sc) {
                            Some(x) => x,
                            None => return self.fallback(n, sc),
                        };
                        let body = self.expr(body, &inner);
                        let forall = *forall;
                        return Box::new(move |cx| {
                            let stopped = b.each(cx, true, &mut || Ok(truth(body(cx)?)? != forall))?;
                            Ok(Value::Bool(stopped != forall))
                        });
                    }
                };
                let set = self.expr(set, sc);
                let slot = self.slot();
                let inner = push(sc, ScK::Slot { name: nm, slot });
                let pre = if *forall { None } else { Pre::of(body, &inner, slot) };
                let body = self.expr(body, &inner);
                let forall = *forall;
                Box::new(move |cx| {
                    let s = as_set(set(cx)?)?;
                    if let SetK::Interval(lo, hi) = &s.k {
                        for i in *lo..=*hi {
                            cx.f.set(slot, Value::Int(i));
                            if truth(body(cx)?)? != forall {
                                return Ok(Value::Bool(!forall));
                            }
                        }
                        return Ok(Value::Bool(forall));
                    }
                    let es = match s.walk()? {
                        Elems::Kept(es) => es,
                        made => {
                            let stopped = made.until(&mut |x| {
                                cx.f.set(slot, x.clone());
                                Ok(truth(body(cx)?)? != forall)
                            })?;
                            return Ok(Value::Bool(stopped != forall));
                        }
                    };
                    for x in es {
                        crate::eval::cancel_point()?; // anabasis
                        if pre.as_ref().is_some_and(|p| p.fails(cx, x)) {
                            continue;
                        }
                        cx.f.set(slot, x.clone());
                        if truth(body(cx)?)? != forall {
                            return Ok(Value::Bool(!forall));
                        }
                    }
                    Ok(Value::Bool(forall))
                })
            }
            E::Choose { bound, body } => {
                let (nm, set) = match one_bound(bound) {
                    Some(x) => x,
                    None => return self.fallback(n, sc),
                };
                let set = self.expr(set, sc);
                let slot = self.slot();
                let always = matches!(body.e, E::Bool(true));
                let body = self.expr(body, &push(sc, ScK::Slot { name: nm, slot }));
                Box::new(move |cx| {
                    let s = as_set(set(cx)?)?;
                    let es = match s.walk()? {
                        Elems::Kept(es) => es,
                        made => {
                            let mut found = None;
                            made.until(&mut |x| {
                                if !always {
                                    cx.f.set(slot, x.clone());
                                    if !truth(body(cx)?)? {
                                        return Ok(false);
                                    }
                                }
                                found = Some(x.clone());
                                Ok(true)
                            })?;
                            return match found {
                                Some(x) => Ok(x),
                                None => bail(),
                            };
                        }
                    };
                    if always {
                        if let Some(x) = es.first() {
                            return Ok(x.clone());
                        }
                    }
                    for x in es {
                        crate::eval::cancel_point()?; // anabasis
                        cx.f.set(slot, x.clone());
                        if truth(body(cx)?)? {
                            return Ok(x.clone());
                        }
                    }
                    bail()
                })
            }
            E::SetFilter { bound, pred } => {
                let (nm, set) = match one_bound(bound) {
                    Some(x) => x,
                    None => return self.fallback(n, sc),
                };
                let set = self.expr(set, sc);
                let slot = self.slot();
                let inner = push(sc, ScK::Slot { name: nm, slot });
                let pre = Pre::of(pred, &inner, slot);
                let pred = self.expr(pred, &inner);
                // over a set that is not explicit the tree-walker builds a lazy set that keeps its context
                let lazy = self.fallback(n, sc);
                Box::new(move |cx| {
                    let s = as_set(set(cx)?)?;
                    if !s.reducible() {
                        return lazy(cx);
                    }
                    let mut out = Vec::new();
                    for x in s.elems()? {
                        crate::eval::cancel_point()?; // anabasis
                        if pre.as_ref().is_some_and(|p| p.fails(cx, x)) {
                            continue;
                        }
                        cx.f.set(slot, x.clone());
                        if truth(pred(cx)?)? {
                            out.push(x.clone());
                        }
                    }
                    Ok(SetV::of(out))
                })
            }
            E::SetMap { e, bounds } => {
                let (nm, set) = match simple_bound(bounds) {
                    Some(x) => x,
                    None => {
                        let (b, inner) = match self.bounds(bounds, sc) {
                            Some(x) => x,
                            None => return self.fallback(n, sc),
                        };
                        let e = self.expr(e, &inner);
                        return Box::new(move |cx| {
                            let mut out: Vec<Value> = Vec::new();
                            b.each(cx, false, &mut || {
                                out.push(e(cx)?);
                                Ok(false)
                            })?;
                            Ok(set_as_made(out))
                        });
                    }
                };
                let set = self.expr(set, sc);
                let slot = self.slot();
                let e = self.expr(e, &push(sc, ScK::Slot { name: nm, slot }));
                Box::new(move |cx| {
                    let s = as_set(set(cx)?)?;
                    let mut out: Vec<Value> = Vec::new();
                    if let SetK::Interval(lo, hi) = &s.k {
                        s.counted()?; // (2^31 integers or more: TLC's error for the interval)
                        for i in *lo..=*hi {
                            cx.f.set(slot, Value::Int(i));
                            out.push(e(cx)?);
                        }
                    } else {
                        for x in s.elems()? {
                            crate::eval::cancel_point()?; // anabasis
                            cx.f.set(slot, x.clone());
                            out.push(e(cx)?);
                        }
                    }
                    Ok(set_as_made(out))
                })
            }
            E::FnDef { bounds, body, is_rec, .. } => {
                let (nm, set) = match simple_bound(bounds) {
                    Some(x) if !is_rec.get() => x,
                    _ => return self.fallback(n, sc),
                };
                let set = self.expr(set, sc);
                let slot = self.slot();
                let body = self.expr(body, &push(sc, ScK::Slot { name: nm, slot }));
                let lazy = self.fallback(n, sc);
                Box::new(move |cx| {
                    let s = as_set(set(cx)?)?;
                    if !s.enumerable() || s.long_pass() {
                        return lazy(cx);
                    }
                    if let SetK::Interval(1, hi) = &s.k {
                        let mut vals = Vec::with_capacity((*hi).max(0) as usize);
                        for i in 1..=*hi {
                            cx.f.set(slot, Value::Int(i));
                            vals.push(body(cx).map_err(in_fcn)?); // (`eval_fn_def`)
                        }
                        return Ok(if vals.is_empty() { empty_tuple() } else { Value::Tuple(TupleV::rc(vals)) });
                    }
                    s.counted()?; // (as the tree-walker)
                    let dom = s.elems()?;
                    let mut vals = Vec::with_capacity(dom.len());
                    for d in dom {
                        cx.f.set(slot, d.clone());
                        vals.push(body(cx).map_err(in_fcn)?);
                    }
                    Ok(s.fcn_shape()?.make(vals))
                })
            }
            E::Rec(fields, shape) => {
                let ces: Vec<CE> = fields.iter().map(|(_, e)| self.expr(e, sc)).collect();
                Box::new(move |cx| {
                    let mut vals = Vec::with_capacity(ces.len());
                    for c in &ces {
                        vals.push(c(cx)?);
                    }
                    let sh = rec_shape(fields, shape);
                    let vals = match &sh.order {
                        None => vals,
                        Some(idx) => {
                            let mut slots: Vec<Option<Value>> = vals.into_iter().map(Some).collect();
                            idx.iter().map(|&i| slots[i].take().unwrap()).collect()
                        }
                    };
                    Ok(Value::Record(Rc::new(RecordV::new(sh.names.clone(), vals))))
                })
            }
            E::Except { base, updates } => {
                let base = self.expr(base, sc);
                let dbase = self.dshape.take();
                let at = self.slot();
                let inner = push(sc, ScK::At { slot: at });
                if let (Some(d), true, true) = (&dbase, updates.len() == 1, self.cache) {
                    if d.direct {
                        // [var EXCEPT !path = v]: for the step cache, a change of the variable at that path
                        let (path, val) = &updates[0];
                        let pces: Rc<Vec<CE>> = Rc::new(path.iter().map(|x| self.expr(x, sc)).collect());
                        let vce: Rc<CE> = Rc::new(self.expr(val, &inner));
                        let needs_old = path.len() > 1 || uses_at(val);
                        let var = d.var;
                        let (p2, v2) = (pces.clone(), vce.clone());
                        self.dshape = Some(DShape {
                            var,
                            direct: false,
                            prog: Rc::new(move |cx, ops| {
                                let mut keys = Vec::with_capacity(p2.len());
                                for x in p2.iter() {
                                    keys.push(x(cx)?);
                                }
                                let cur = cx.cur.get(var);
                                let mut newv = None;
                                cx.ev.except_with(
                                    cur.clone(),
                                    &keys,
                                    0,
                                    &mut |old| {
                                        cx.f.set(at, old);
                                        let v = v2(cx)?;
                                        newv = Some(v.clone());
                                        Ok(v)
                                    },
                                    n,
                                )?;
                                let v = match newv {
                                    Some(v) => v,
                                    None => return Ok(false),
                                };
                                if needs_old {
                                    match sc_::elem_at(&cur, &keys[0]) {
                                        Some(old) => cx.rec.borrow_mut().reads.push((Loc::Elem(var as u32, keys[0].clone()), old)),
                                        None => return Ok(false),
                                    }
                                }
                                ops.push(DOp::Exc { path: keys, v });
                                Ok(true)
                            }),
                        });
                        self.dshape_ok = true;
                        return Box::new(move |cx| {
                            let f = base(cx)?;
                            let mut short: [Value; 2] = [Value::Undef, Value::Undef];
                            let long: Vec<Value>;
                            let keys: &[Value] = if pces.len() <= 2 {
                                for (i, x) in pces.iter().enumerate() {
                                    short[i] = x(cx)?;
                                }
                                &short[..pces.len()]
                            } else {
                                let mut v = Vec::with_capacity(pces.len());
                                for x in pces.iter() {
                                    v.push(x(cx)?);
                                }
                                long = v;
                                &long
                            };
                            cx.ev.except_with(
                                f,
                                keys,
                                0,
                                &mut |old| {
                                    cx.f.set(at, old);
                                    vce(cx)
                                },
                                n,
                            )
                        });
                    }
                }
                let ups: Vec<(Vec<CE>, CE)> = updates.iter().map(|(path, val)| (path.iter().map(|x| self.expr(x, sc)).collect(), self.expr(val, &inner))).collect();
                Box::new(move |cx| {
                    let mut f = base(cx)?;
                    for (path, val) in &ups {
                        let mut short: [Value; 2] = [Value::Undef, Value::Undef];
                        let long: Vec<Value>;
                        let p: &[Value] = if path.len() <= 2 {
                            for (i, x) in path.iter().enumerate() {
                                short[i] = x(cx)?;
                            }
                            &short[..path.len()]
                        } else {
                            let mut v = Vec::with_capacity(path.len());
                            for x in path {
                                v.push(x(cx)?);
                            }
                            long = v;
                            &long
                        };
                        f = cx.ev.except_with(
                            f,
                            p,
                            0,
                            &mut |old| {
                                cx.f.set(at, old);
                                val(cx)
                            },
                            n,
                        )?;
                    }
                    Ok(f)
                })
            }
            E::FnApp { f, args } => {
                if let Some(fce) = self.lazy_operand(f, sc) {
                    let args: Vec<CE> = args.iter().map(|a| self.expr(a, sc)).collect();
                    let pts = self.fnpts.clone();
                    let last: RefCell<Option<(usize, Rc<FnPt>)>> = RefCell::new(None);
                    return Box::new(move |cx| {
                        let fv = fce(cx)?;
                        let arg = if args.len() == 1 {
                            args[0](cx)?
                        } else {
                            let mut t = Vec::with_capacity(args.len());
                            for a in &args {
                                t.push(a(cx)?);
                            }
                            Value::Tuple(TupleV::rc(t))
                        };
                        let v = match &fv {
                            Value::LazyFcn(lf) => apply_lazy(cx, lf, &arg, &pts, &last)?,
                            _ => cx.ev.apply_fcn(&fv, &arg, Some(n))?,
                        };
                        if let Value::LazyFcn(lf) = &v {
                            return lf.force(cx.ev);
                        }
                        Ok(v)
                    });
                }
                if !self.operand_ok(f, sc) {
                    return self.fallback(n, sc);
                }
                let fvar = var_of(f);
                let fce = self.expr(f, sc);
                // f[a, b] and f[<<a, b>>]: the components, so that a function over tuples of numbers is
                // searched without the tuple being made (`apply_ints`)
                let items: Option<&'static [Node]> = match &args[..] {
                    [a] => match &a.e {
                        E::Op(K::Tuple, it) if (2..=4).contains(&it.len()) => Some(it),
                        _ => None,
                    },
                    it if (2..=4).contains(&it.len()) => Some(it),
                    _ => None,
                };
                if let Some(items) = items {
                    let ices: Vec<CE> = items.iter().map(|a| self.expr(a, sc)).collect();
                    let cached = if self.cache { fvar } else { None };
                    return Box::new(move |cx| {
                        let fv = match cached {
                            Some(idx) => cx.cur.get(idx),
                            None => fce(cx)?,
                        };
                        let mut t = [Value::Undef, Value::Undef, Value::Undef, Value::Undef];
                        for (x, a) in t.iter_mut().zip(&ices) {
                            *x = a(cx)?;
                        }
                        let k = ices.len();
                        // (the step cache notes the argument of what it reads)
                        let fast = if cached.is_some() && cx.rec_on.get() { None } else { apply_ints(&fv, &t[..k]) };
                        let v = match fast {
                            Some(v) => v,
                            None => {
                                let arg = Value::Tuple(TupleV::rc(t.into_iter().take(k).collect()));
                                let v = cx.ev.apply_fcn(&fv, &arg, Some(n))?;
                                if let (Some(idx), true) = (cached, cx.rec_on.get()) {
                                    cx.rec.borrow_mut().reads.push((Loc::Elem(idx as u32, arg), v.clone()));
                                }
                                v
                            }
                        };
                        if let Value::LazyFcn(lf) = &v {
                            return lf.force(cx.ev);
                        }
                        Ok(v)
                    });
                }
                if let (E::FnApp { f: g, args: inner }, [b]) = (&f.e, &args[..]) {
                    // (not a variable with a substitution, which the tree-walker reads)
                    if let (Some(idx), [a], true) = (var_of(g), &inner[..], self.operand_ok(g, sc)) {
                        // var[a][b]: the element is read where the state has it, without a copy of
                        // var[a] to drop again (as `fce` makes, which is used when the step cache notes
                        // what is read, or when var[a] is not a plain function)
                        // (arguments at hand, as in `network[q][p]` with `p` and `q` constants of the
                        // action or bound variables, are looked at where they are: see `Hand`)
                        let hands = hand(a, sc).zip(hand(b, sc));
                        let (a, b) = (self.expr(a, sc), self.expr(b, sc));
                        let inner: N = f;
                        // (a plain function in the state, not a lazy one to force)
                        let plain = |v: &Value| matches!(v, Value::Tuple(_) | Value::Record(_) | Value::Fcn(_));
                        // (a variable without a value yet: the tree-walker, as for the variable alone)
                        let whole = move |cx: &Cx| match cx.cur.get(idx) {
                            Value::Undef => bail(),
                            v => Ok(v),
                        };
                        let general: CE = Box::new(move |cx| {
                            if cx.rec_on.get() {
                                let fv = fce(cx)?;
                                let v = cx.ev.apply_fcn(&fv, &b(cx)?, Some(n))?;
                                if let Value::LazyFcn(lf) = &v {
                                    return lf.force(cx.ev);
                                }
                                return Ok(v);
                            }
                            // var[a] is applied first, b evaluated after it, as `fce` would
                            let x = a(cx)?;
                            // (where var[a] is in var: the state does not change while `b` is evaluated)
                            let at = cx.cur.with(|vs| vs.get(idx).and_then(|fv| elem_pos(fv, &x).filter(|&i| elem_at(fv, i).is_some_and(plain))));
                            let fv = if at.is_some() {
                                None
                            } else {
                                let fv = cx.ev.apply_fcn(&whole(cx)?, &x, Some(inner))?;
                                Some(match &fv {
                                    Value::LazyFcn(lf) => lf.force(cx.ev)?,
                                    _ => fv,
                                })
                            };
                            let y = b(cx)?;
                            let v = match &fv {
                                Some(fv) => cx.ev.apply_fcn(fv, &y, Some(n)),
                                None => cx.cur.with(|vs| match vs.get(idx).and_then(|fv| elem_at(fv, at?)) {
                                    // (a sequence at a number, inline: most reads of a nested variable)
                                    Some(Value::Tuple(t)) if matches!(y, Value::Int(i) if i >= 1 && i as usize <= t.len()) => {
                                        let Value::Int(i) = y else { unreachable!() };
                                        Ok(t[i as usize - 1].clone())
                                    }
                                    Some(g) => cx.ev.apply_fcn(g, &y, Some(n)),
                                    None => cx.ev.apply_fcn(&cx.ev.apply_fcn(&whole(cx)?, &x, Some(inner))?, &y, Some(n)),
                                }),
                            }?;
                            if let Value::LazyFcn(lf) = &v {
                                return lf.force(cx.ev);
                            }
                            Ok(v)
                        });
                        let Some((ha, hb)) = hands else { return general };
                        // (the step cache notes what is read: the general way. So does a place that did
                        // not find its element once, `grid[p][q]` with tuples for arguments: it would
                        // look in vain every time)
                        let off = Cell::new(false);
                        return Box::new(move |cx| {
                            if !cx.rec_on.get() && !off.get() {
                                let v = cx.cur.with(|vs| {
                                    let g = ha.with(cx, |x| elem_of(vs.get(idx)?, x))?;
                                    hb.with(cx, |y| elem_of(g, y)).filter(|v| !matches!(v, Value::LazyFcn(_))).cloned()
                                });
                                if let Some(v) = v {
                                    return Ok(v);
                                }
                                off.set(true);
                            }
                            general(cx)
                        });
                    }
                }
                // (a constant only, and no tuple: `grid[p]` with `p` bound to a pair is common, and
                // would look here in vain before it goes the general way)
                let h = match &args[..] {
                    [a] => match hand(a, sc) {
                        Some(Hand::Const(v)) if !matches!(v, Value::Tuple(_)) => Some(v),
                        _ => None,
                    },
                    _ => None,
                };
                let args: Vec<CE> = args.iter().map(|a| self.expr(a, sc)).collect();
                if let (Some(idx), true) = (fvar, self.cache) {
                    // var[k]: for the step cache this reads one element of the variable
                    let general: CE = Box::new(move |cx| {
                        let arg = if args.len() == 1 {
                            args[0](cx)?
                        } else {
                            let mut t = Vec::with_capacity(args.len());
                            for a in &args {
                                t.push(a(cx)?);
                            }
                            Value::Tuple(TupleV::rc(t))
                        };
                        // (applied where the state has it: a function of the state is a plain value, which
                        // applying does not evaluate anything in)
                        let v = cx.cur.with(|vs| match vs.get(idx) {
                            // (a tuple of numbers, `grid[p]`: searched for as in `f[a, b]`)
                            Some(fv @ Value::Fcn(_)) => match &arg {
                                Value::Tuple(t) if (2..=4).contains(&t.len()) => match apply_ints(fv, t) {
                                    Some(v) => Ok(v),
                                    None => cx.ev.apply_fcn(fv, &arg, Some(n)),
                                },
                                _ => cx.ev.apply_fcn(fv, &arg, Some(n)),
                            },
                            Some(fv @ (Value::Tuple(_) | Value::Record(_))) => cx.ev.apply_fcn(fv, &arg, Some(n)),
                            _ => cx.ev.apply_fcn(&cx.cur.get(idx), &arg, Some(n)),
                        })?;
                        if cx.rec_on.get() {
                            cx.rec.borrow_mut().reads.push((Loc::Elem(idx as u32, arg), v.clone()));
                        }
                        if let Value::LazyFcn(lf) = &v {
                            return lf.force(cx.ev);
                        }
                        Ok(v)
                    });
                    // (with a constant `k`, as above for var[a][b])
                    let Some(h) = h else { return general };
                    return Box::new(move |cx| {
                        if !cx.rec_on.get() {
                            let v = cx.cur.with(|vs| elem_of(vs.get(idx)?, &h).filter(|v| !matches!(v, Value::LazyFcn(_))).cloned());
                            if let Some(v) = v {
                                return Ok(v);
                            }
                        }
                        general(cx)
                    });
                }
                Box::new(move |cx| {
                    let fv = fce(cx)?;
                    let arg = if args.len() == 1 {
                        args[0](cx)?
                    } else {
                        let mut t = Vec::with_capacity(args.len());
                        for a in &args {
                            t.push(a(cx)?);
                        }
                        Value::Tuple(TupleV::rc(t))
                    };
                    let v = match (&fv, &arg) {
                        // (a number in the domain of a tuple, `pc[i]`: as `apply_fcn` takes it, without the call)
                        (Value::Tuple(t), Value::Int(i)) if *i >= 1 && *i as usize <= t.len() => t[*i as usize - 1].clone(),
                        _ => cx.ev.apply_fcn(&fv, &arg, Some(n))?,
                    };
                    if let Value::LazyFcn(lf) = &v {
                        return lf.force(cx.ev);
                    }
                    Ok(v)
                })
            }
            E::Dot { e, field } => {
                let field = *field;
                let at = Cell::new(0usize);
                let get = move |rec: &RecordV| field_at(rec, field, &at).map(|v| v.clone());
                if let Some((slot, _)) = slot_field(n, sc) {
                    // `m.f` with `m` bound here (`\E m \in msgs : m.type = ...`): the field is read
                    // where the record is, without a copy of the record to drop again
                    return Box::new(move |cx| {
                        cx.f.with(|vs| match vs.get(slot) {
                            Some(Value::Record(rec)) => get(rec),
                            _ => bail(),
                        })
                    });
                }
                let e = self.expr(e, sc);
                Box::new(move |cx| match e(cx)? {
                    Value::Record(rec) => get(&rec),
                    _ => bail(),
                })
            }
            _ => self.fallback(n, sc),
        }
    }

    fn def_app(&mut self, n: N, d: &'static Def, args: &'static [Node], sc: &Rc<Sc>) -> CE {
        let d = d.over.get().unwrap_or(d);
        if args.is_empty() && self.held.contains(&(d as *const Def as usize)) {
            // an invariant that was found true in this state before this one is evaluated
            return Box::new(|_| Ok(Value::Bool(true)));
        }
        if let Some(bi) = d.builtin.get() {
            return self.builtin(n, d, bi, args, sc);
        }
        let body = match d.body.get() {
            Some(b) if d.inst.is_none() => b,
            _ => return self.fallback(n, sc),
        };
        let id = d as *const Def as usize;
        if let Some(ce) = self.rec_call(d, body, args, sc) {
            return ce;
        }
        if self.stack.contains(&id) || self.stack.len() > 40 {
            return self.fallback(n, sc);
        }
        if d.params.is_empty() && args.is_empty() && crate::modules::def_level(d) == 0 {
            // a constant definition: the tree-walker evaluates it once and keeps the value on the definition
            let cell: OnceCell<Value> = OnceCell::new();
            return Box::new(move |cx| {
                if let Some(v) = cell.get() {
                    return Ok(v.clone());
                }
                let v = cx.ev.eval(n, &None)?;
                if d.cache.borrow().is_some() && plain(&v) {
                    let _ = cell.set(v.clone());
                }
                Ok(v)
            });
        }
        let root = Rc::new(Sc { k: ScK::Root(None), next: None });
        match self.bind_args(&d.params, args, root, sc) {
            Some((inner, clear)) => {
                self.stack.push(id);
                let was_rec = std::mem::replace(&mut self.rec_seen, false);
                let b = self.expr(body, &inner);
                let rec = self.rec_seen;
                self.rec_seen |= was_rec;
                self.stack.pop();
                self.keep_shape(&clear);
                with_clear(clear, if rec && !d.params.is_empty() { counted(b) } else { b })
            }
            None => self.fallback(n, sc),
        }
    }

    /// The function for the recursive definition `d` (`RecFn`). None: `d` is not recursive, or is not
    /// one that can be compiled so.
    fn rec_fn(&mut self, d: &'static Def, body: N) -> Option<Rc<RecFn>> {
        let id = d as *const Def as usize;
        if let Some(f) = self.recs.get(&id) {
            return f.clone();
        }
        let reaches = |d| *self.reaches.borrow_mut().entry(id).or_insert_with(|| recursive(d));
        if d.params.is_empty() || d.params.iter().any(|p| p.arity != 0) || !reaches(d) || !primeless(body, &mut HashSet::new()) {
            self.recs.insert(id, None);
            return None;
        }
        let f = Rc::new(RecFn { body: OnceCell::new(), nslots: Cell::new(0), pool: RefCell::new(vec![]), fold: OnceCell::new() });
        // (noted before the body is compiled, for the calls inside it)
        self.recs.insert(id, Some(f.clone()));
        let saved = self.enter_fn();
        let mut inner = Rc::new(Sc { k: ScK::Root(None), next: None });
        let mut slots = vec![];
        for (idx, p) in d.params.iter().enumerate() {
            let (slot, thunk) = (self.slot(), self.slot());
            slots.push(slot);
            inner = push(&inner, ScK::Param { name: p.name, idx, slot, thunk });
        }
        let b = self.expr(body, &inner);
        if let Some(sh) = fold_shape(d, body) {
            let nfb = self.nfb;
            let x = self.slot();
            let base = self.expr(sh.base, &inner);
            let isc = push(&inner, ScK::Slot { name: sh.x, slot: x });
            let item = self.expr(sh.item, &isc);
            // `f[x]`, `f` a parameter
            let map = match &sh.item.e {
                E::FnApp { f: fnode, args } if args.len() == 1 && is_local(&args[0], sh.x) => match &fnode.e {
                    E::App { name, args: none, r, .. } if none.is_empty() && matches!(r.get(), Res::Local) && matches!(lookup(&isc, *name), Found::Param { .. }) => {
                        self.lazy_operand(fnode, &isc).map(|fce| FoldMap { f: fce, n: sh.item, pts: self.fnpts.clone(), last: RefCell::new(None) })
                    }
                    _ => None,
                },
                _ => None,
            };
            // (a part left to the tree-walker would be given the whole of `S` for the parameter)
            if self.nfb == nfb {
                let _ = f.fold.set(Fold { set: Comp::param(sh.set, slots[sh.set], false), x, base, item, op: sh.op, call_left: sh.call_left, map, spare: Cell::default() });
            }
        }
        f.nslots.set(self.nslots);
        self.leave_fn(saved);
        let _ = f.body.set(b);
        Some(f)
    }
    /// A call of a recursive definition (`RecFn`). None: `d` is not compiled as a function, or the
    /// arguments are not ones a call can take (the caller then inlines `d` once, as any definition).
    fn rec_call(&mut self, d: &'static Def, body: N, args: &'static [Node], sc: &Rc<Sc>) -> Option<CE> {
        if args.len() != d.params.len() || args.iter().any(|a| matches!(a.e, E::Lambda { .. })) {
            return None;
        }
        let f = self.rec_fn(d, body)?;
        let was = std::mem::replace(&mut self.unstable, false);
        let cargs: Vec<CallArg> = args.iter().map(|a| CallArg { node: a, ce: self.expr(a, sc), lazy: self.lazy_arg(a, sc) }).collect();
        // (an argument that depends on the next state has no one value to keep for the call)
        let stable = !self.unstable;
        self.unstable |= was;
        if !stable {
            return None;
        }
        self.rec_seen = true;
        // the tree-walker evaluates a string literal when it binds the parameter (see `PreOp::Intern`)
        let strs: Vec<N> = args.iter().filter(|a| matches!(a.e, E::Str(..))).collect();
        let call = Call { args: cargs, sc: sc.clone() };
        Some(Box::new(move |cx| {
            for a in &strs {
                if let E::Str(s, id) = &a.e {
                    cx.ev.str_node(s, id);
                }
            }
            let Some(body) = f.body.get() else { return bail() };
            let cd = enter_def(cx)?;
            let frame = f.frame();
            let inner = Cx { f: &frame, call: Some((&call, cx)), ..*cx };
            let r = match f.fold.get() {
                Some(fold) => fold.run(&inner, body, cd),
                None => body(&inner),
            };
            cx.ev.call_depth.set(cd - 1);
            if r.is_ok() {
                f.release(frame);
            }
            r
        }))
    }

    fn builtin(&mut self, n: N, d: &'static Def, bi: &'static Builtin, args: &'static [Node], sc: &Rc<Sc>) -> CE {
        if bi.lazy || bi.ops != 0 {
            return self.fallback(n, sc);
        }
        if let BFn::Const(v) = &bi.f {
            if args.is_empty() && plain(v) {
                return Box::new(move |_| Ok(v.clone()));
            }
        }
        let bags = name_str(d.module).as_ref() == "Bags";
        let opname = name_str(d.name);
        let mut ces: Vec<CE> = Vec::with_capacity(args.len());
        let mut last_shape = None;
        let mut first_d = None;
        for (i, a) in args.iter().enumerate() {
            ces.push(self.expr(a, sc));
            last_shape = self.shape.take();
            if i == 0 {
                first_d = self.dshape.take();
            }
        }
        if bags && args.len() == 2 && opname.as_ref() == "BagIn" && self.cache {
            if let Some(idx) = var_of(&args[1]) {
                // BagIn(x, var): for the step cache this reads whether one value is in the bag
                let x = ces.into_iter().next().unwrap();
                return Box::new(move |cx| {
                    let x = x(cx)?;
                    let b = cx.cur.get(idx);
                    let r = cx.ev.call_builtin(bi, &[x.clone(), b])?;
                    if cx.rec_on.get() {
                        cx.rec.borrow_mut().reads.push((Loc::Member(idx as u32, x), r.clone()));
                    }
                    Ok(r)
                });
            }
        }
        if bags && args.len() == 1 && opname.as_ref() == "SetToBag" {
            // SetToBag({e}): remembered for a consumer
            if let Some(sh) = last_shape.take() {
                if !sh.bag {
                    self.shape = Some(One { bag: true, ..sh });
                    self.shape_ok = true;
                }
            }
        }
        if bags && args.len() == 2 && matches!(opname.as_ref(), "\\oplus" | "\\ominus") {
            if let Some(sh) = last_shape.take() {
                if sh.bag {
                    // B (+) SetToBag({e}) / B (-) SetToBag({e}): one element in or out of the bag
                    let plus = opname.as_ref() == "\\oplus";
                    if let Some(d) = first_d {
                        let sh2 = sh.clone();
                        self.dshape = Some(DShape {
                            var: d.var,
                            direct: false,
                            prog: Rc::new(move |cx, ops| {
                                if !(d.prog)(cx, ops)? {
                                    return Ok(false);
                                }
                                ops.push(DOp::Bag { e: sh2.eval(cx)?, plus });
                                Ok(true)
                            }),
                        });
                        self.dshape_ok = true;
                    }
                    let mut it = ces.into_iter();
                    let (b, one) = (it.next().unwrap(), it.next().unwrap());
                    return Box::new(move |cx| {
                        let bv = b(cx)?;
                        let e = sh.eval(cx)?;
                        if let Some(v) = crate::stdlib::bag_one(&bv, &e, plus) {
                            return Ok(v);
                        }
                        // anything unusual: the operator itself, on the one-element bag
                        let y = one(cx)?;
                        cx.ev.call_builtin(bi, &[bv, y])
                    });
                }
            }
            if let (Some(d), true) = (first_d, opname.as_ref() == "\\oplus") {
                // B (+) C, C any bag: for the step cache, C's elements added to B one at a time (what
                // `bag_one` does), so that B is not read whole; C must be a small proper bag
                let mut it = ces.into_iter();
                let (b, c) = (it.next().unwrap(), Rc::new(it.next().unwrap()));
                let c2 = c.clone();
                self.dshape = Some(DShape {
                    var: d.var,
                    direct: false,
                    prog: Rc::new(move |cx, ops| {
                        if !(d.prog)(cx, ops)? {
                            return Ok(false);
                        }
                        let cv = c2(cx)?;
                        if !crate::value::is_fcn(&cv) {
                            return Ok(false);
                        }
                        let (es, ns) = (crate::value::domain_elems(&cv)?, crate::value::fcn_values(&cv)?);
                        let mut total = 0;
                        for (e, k) in es.iter().zip(ns) {
                            let Value::Int(k) = k else { return Ok(false) };
                            total += *k;
                            if *k < 1 || total > BAG_DELTA_MAX {
                                return Ok(false);
                            }
                            for _ in 0..*k {
                                ops.push(DOp::Bag { e: e.clone(), plus: true });
                            }
                        }
                        Ok(true)
                    }),
                });
                self.dshape_ok = true;
                return Box::new(move |cx| {
                    let bv = b(cx)?;
                    let cv = c(cx)?;
                    cx.ev.call_builtin(bi, &[bv, cv])
                });
            }
        }
        if bi.arith != 0 && ces.len() == 2 {
            let mut it = ces.into_iter();
            let (x, y) = (it.next().unwrap(), it.next().unwrap());
            let arith = bi.arith;
            return Box::new(move |cx| {
                let x = x(cx)?;
                let y = y(cx)?;
                if let (Value::Int(a), Value::Int(b)) = (&x, &y) {
                    let (a, b) = (*a, *b);
                    std::mem::forget(x); // two integers: nothing to drop
                    std::mem::forget(y);
                    match arith {
                        1 | 2 => {
                            let r = if arith == 1 { a.checked_add(b) } else { a.checked_sub(b) };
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
                    // out of range: the operator itself reports it
                    return cx.ev.call_builtin(bi, &[Value::Int(a), Value::Int(b)]);
                }
                cx.ev.call_builtin(bi, &[x, y])
            });
        }
        match ces.len() {
            1 => {
                let a = ces.into_iter().next().unwrap();
                // Head and Len of a sequence without the call (`m == Head(network[q][p])`); anything else, an
                // empty sequence too, the operator itself
                match (name_str(d.module).as_ref() == "Sequences", opname.as_ref()) {
                    (true, "Head") => Box::new(move |cx| {
                        let s = a(cx)?;
                        if let Value::Tuple(t) = &s {
                            if let Some(h) = t.first() {
                                return Ok(h.clone());
                            }
                        }
                        cx.ev.call_builtin(bi, &[s])
                    }),
                    (true, "Len") => Box::new(move |cx| {
                        let s = a(cx)?;
                        if let Value::Tuple(t) = &s {
                            return Ok(Value::Int(t.len() as i64));
                        }
                        cx.ev.call_builtin(bi, &[s])
                    }),
                    _ => Box::new(move |cx| cx.ev.call_builtin(bi, &[a(cx)?])),
                }
            }
            2 => {
                let mut it = ces.into_iter();
                let (a, b) = (it.next().unwrap(), it.next().unwrap());
                Box::new(move |cx| {
                    let x = a(cx)?;
                    let y = b(cx)?;
                    cx.ev.call_builtin(bi, &[x, y])
                })
            }
            _ => Box::new(move |cx| {
                let mut v = Vec::with_capacity(ces.len());
                for c in &ces {
                    v.push(c(cx)?);
                }
                cx.ev.call_builtin(bi, &v)
            }),
        }
    }

    /// anabasis: static boolean value of `n` when it is a literal or known constant binding
    /// (zero runtime evaluation or error is possible). `allow_or` is false in action context,
    /// where `TRUE \/ action` must still enumerate both disjuncts.
    fn const_bool(&self, n: N, sc: &Rc<Sc>, depth: u32, allow_or: bool) -> Option<bool> {
        if depth > 8 {
            return None;
        }
        match &n.e {
            E::Bool(b) => Some(*b),
            E::App { name, args, r, .. } if args.is_empty() => match r.get() {
                Res::Decl(d) if !d.is_var && d.subst.get().is_none() => match d.value.borrow().as_ref() {
                    Some(Value::Bool(b)) => Some(*b),
                    _ => None,
                },
                Res::Local => match lookup(sc, *name) {
                    Found::Const(Value::Bool(b)) => Some(b),
                    Found::Arg(a) => match &a.k {
                        ScK::Arg { bd: ArgBd::Const(Value::Bool(b)), .. } => Some(*b),
                        ScK::Arg { node, sc: asc, bd: ArgBd::ByName { .. }, .. } => self.const_bool(node, asc, depth + 1, allow_or),
                        _ => None,
                    },
                    Found::Let(def_sc, head) => match &def_sc.k {
                        ScK::Let { d, .. } if d.params.is_empty() => self.const_bool(&d.body, &head, depth + 1, allow_or),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            },
            E::Op(K::Not, a) => self.const_bool(&a[0], sc, depth + 1, allow_or).map(|b| !b),
            E::Op(K::And, a) => {
                for x in a {
                    if !self.const_bool(x, sc, depth + 1, allow_or)? {
                        return Some(false);
                    }
                }
                Some(true)
            }
            E::Op(K::Or, a) if allow_or => {
                for x in a {
                    if self.const_bool(x, sc, depth + 1, true)? {
                        return Some(true);
                    }
                }
                Some(false)
            }
            _ => None,
        }
    }

    fn op(&mut self, n: N, k: K, a: &'static [Node], sc: &Rc<Sc>) -> CE {
        match k {
            K::And | K::Or => {
                let stop = k == K::Or;
                // anabasis: fold constant-boolean prefixes without compiling unreachable tail
                let mut ces = Vec::with_capacity(a.len());
                let mut prefix = true;
                for x in a {
                    if prefix {
                        match self.const_bool(x, sc, 0, true) {
                            Some(b) if b == stop => return Box::new(move |_| Ok(Value::Bool(stop))),
                            Some(_) => continue,
                            None => prefix = false,
                        }
                    }
                    ces.push(self.expr(x, sc));
                }
                if ces.is_empty() {
                    return Box::new(move |_| Ok(Value::Bool(!stop)));
                }
                Box::new(move |cx| {
                    for c in &ces {
                        if truth(c(cx)?)? == stop {
                            return Ok(Value::Bool(stop));
                        }
                    }
                    Ok(Value::Bool(!stop))
                })
            }
            K::Not => {
                let x = self.expr(&a[0], sc);
                Box::new(move |cx| Ok(Value::Bool(!truth(x(cx)?)?)))
            }
            K::Imp => {
                let (x, y) = (self.expr(&a[0], sc), self.expr(&a[1], sc));
                Box::new(move |cx| Ok(Value::Bool(!truth(x(cx)?)? || truth(y(cx)?)?)))
            }
            K::Eqv => {
                let (x, y) = (self.expr(&a[0], sc), self.expr(&a[1], sc));
                Box::new(move |cx| Ok(Value::Bool(truth(x(cx)?)? == truth(y(cx)?)?)))
            }
            K::Eq | K::Ne => {
                let want = k == K::Eq;
                let x = self.expr(&a[0], sc);
                if matches!(&a[1].e, E::Op(K::SetEnum, e) if e.is_empty()) {
                    return Box::new(move |cx| {
                        let x = x(cx)?;
                        let eq = match &x {
                            Value::Set(s) if matches!(s.k, SetK::Enum(_)) => match &s.k {
                                SetK::Enum(el) => el.is_empty(),
                                _ => unreachable!(),
                            },
                            _ => val_eq(&x, &Value::Set(empty_set()))?,
                        };
                        Ok(Value::Bool(eq == want))
                    });
                }
                if let E::Str(ys, yid) = &a[1].e {
                    // x = "s": the string is compared by its id, without a value for the literal
                    if let Some((slot, field)) = slot_field(&a[0], sc) {
                        // `m.f = "s"` with `m` bound here: the field is compared where the record is
                        let at = Cell::new(0usize);
                        return Box::new(move |cx| {
                            let eq = cx.f.with(|vs| match vs.get(slot) {
                                Some(Value::Record(rec)) => {
                                    let v = field_at(rec, field, &at)?;
                                    let y = cx.ev.str_node(ys, yid);
                                    match v {
                                        Value::Str(x) => Ok(*x == y),
                                        v => val_eq(v, &Value::Str(y)),
                                    }
                                }
                                _ => bail(),
                            })?;
                            Ok(Value::Bool(eq == want))
                        });
                    }
                    return Box::new(move |cx| {
                        let x = x(cx)?;
                        let y = cx.ev.str_node(ys, yid);
                        let eq = match &x {
                            Value::Str(x) => *x == y,
                            x => val_eq(x, &Value::Str(y))?,
                        };
                        Ok(Value::Bool(eq == want))
                    });
                }
                if matches!(&a[1].e, E::Op(K::Tuple, e) if e.is_empty()) {
                    // x = <<>>: a sequence is empty or not, without an empty one made to compare it with
                    return Box::new(move |cx| {
                        let x = x(cx)?;
                        let eq = match &x {
                            Value::Tuple(t) => t.is_empty(),
                            _ => val_eq(&x, &empty_tuple())?,
                        };
                        Ok(Value::Bool(eq == want))
                    });
                }
                let y = self.expr(&a[1], sc);
                Box::new(move |cx| {
                    let (x, y) = (x(cx)?, y(cx)?);
                    let eq = match scalar_cmp(&x, &y) {
                        Some(c) => c == std::cmp::Ordering::Equal,
                        None => val_eq(&x, &y)?,
                    };
                    Ok(Value::Bool(eq == want))
                })
            }
            K::If => {
                // anabasis: fold constant-boolean IF (e.g. mutant switches) so dead branches spend no
                // compiler budget and the live branch preserves `shape`/`dshape` for the step cache.
                if let Some(b) = self.const_bool(&a[0], sc, 0, true) {
                    let live = self.expr(if b { &a[1] } else { &a[2] }, sc);
                    self.shape_ok = self.shape.is_some();
                    self.dshape_ok = self.dshape.is_some();
                    return live;
                }
                let c: Rc<CE> = Rc::new(self.expr(&a[0], sc));
                let t = self.expr(&a[1], sc);
                let dt = self.dshape.take();
                let e = self.expr(&a[2], sc);
                let de = self.dshape.take();
                if let (Some(dt), Some(de)) = (dt, de) {
                    if dt.var == de.var {
                        let c2 = c.clone();
                        self.dshape = Some(DShape { var: dt.var, direct: false, prog: Rc::new(move |cx, ops| if truth(c2(cx)?)? { (dt.prog)(cx, ops) } else { (de.prog)(cx, ops) }) });
                        self.dshape_ok = true;
                    }
                }
                Box::new(move |cx| if truth(c(cx)?)? { t(cx) } else { e(cx) })
            }
            K::In | K::NotIn => {
                let want = k == K::In;
                let x = self.expr(&a[0], sc);
                if let E::Op(K::SetEnum, e) = &a[1].e {
                    // x \in {e1, ..., en}: the set is not built (as the tree-walker)
                    let ces: Vec<CE> = e.iter().map(|y| self.expr(y, sc)).collect();
                    if e.iter().all(|y| matches!(y.e, E::Str(..) | E::Num(_) | E::Bool(_))) {
                        // literals only (pc[i] \in {"a", "b"}): their values are the same at every
                        // evaluation, so they are kept from the first, which made them in the order the
                        // tree-walker does
                        let kept: OnceCell<Vec<Value>> = OnceCell::new();
                        return Box::new(move |cx| {
                            let x = x(cx)?;
                            let es = match kept.get() {
                                Some(es) => es,
                                None => {
                                    let mut es = Vec::with_capacity(ces.len());
                                    for c in &ces {
                                        es.push(c(cx)?);
                                    }
                                    kept.get_or_init(|| es)
                                }
                            };
                            Ok(Value::Bool(in_as_made(es, &x)? == want))
                        });
                    }
                    return Box::new(move |cx| {
                        let x = x(cx)?;
                        let mut es = Vec::with_capacity(ces.len());
                        for c in &ces {
                            es.push(c(cx)?);
                        }
                        Ok(Value::Bool(in_as_made(&es, &x)? == want))
                    });
                }
                let s = self.expr(&a[1], sc);
                // A closed constant: the set the tree-walker keeps on the node (`Evaluator::member_set`,
                // which makes it the first time), not built again at every evaluation. One it does not
                // keep is built by the plan as before. (A plan is never inside an instance: `root_scope`.)
                let s: CE = match crate::modules::closed(&a[1]).then_some(&a[1]) {
                    Some(n) => Box::new(move |cx| match n.kept.get() {
                        Some(k) => Ok(Value::Set(k.clone())),
                        None if n.closed.get() == 1 => Ok(Value::Set(cx.ev.member_set(n, &None)?)),
                        None => s(cx),
                    }),
                    None => s,
                };
                // [f |-> e, ...] \in S: the record is looked for without being made (`RecIn`). (Boxed:
                // held inline it made every \in closure larger, and Queue, which has none, ran 0.45% more
                // instructions in the allocator.)
                let rec = match &a[0].e {
                    E::Rec(fields, shape) if fields.len() <= RecIn::MAX => Some(Box::new(RecIn { fields, shape, ces: fields.iter().map(|(_, e)| self.expr(e, sc)).collect() })),
                    _ => None,
                };
                if let (Some(idx), true) = (var_of(&a[1]), self.cache) {
                    // x \in var: for the step cache this reads whether one value is in the variable
                    return Box::new(move |cx| {
                        let x = match &rec {
                            Some(rec) if !cx.rec_on.get() => {
                                let (mut vals, names) = rec.vals(cx)?;
                                let r = cx.cur.with(|vs| match vs.get(idx) {
                                    Some(Value::Set(s)) => rec.find(s, names, &vals),
                                    _ => None,
                                });
                                if let Some(r) = r {
                                    return Ok(Value::Bool(r == want));
                                }
                                rec.make(names, &mut vals)
                            }
                            _ => x(cx)?,
                        };
                        // (an explicit set is searched where the state has it)
                        let r = cx.cur.with(|vs| match vs.get(idx) {
                            Some(Value::Set(s)) if matches!(s.k, SetK::Enum(_)) => s.contains(&x),
                            _ => as_set(cx.cur.get(idx))?.contains(&x),
                        })?;
                        if cx.rec_on.get() {
                            cx.rec.borrow_mut().reads.push((Loc::Member(idx as u32, x), Value::Bool(r)));
                        }
                        Ok(Value::Bool(r == want))
                    });
                }
                Box::new(move |cx| {
                    let x = match &rec {
                        Some(rec) => {
                            let (mut vals, names) = rec.vals(cx)?;
                            let s = as_set(s(cx)?)?;
                            if let Some(r) = rec.find(&s, names, &vals) {
                                return Ok(Value::Bool(r == want));
                            }
                            let x = rec.make(names, &mut vals);
                            return Ok(Value::Bool(s.contains(&x)? == want));
                        }
                        None => x(cx)?,
                    };
                    Ok(Value::Bool(as_set(s(cx)?)?.contains(&x)? == want))
                })
            }
            K::Cup => {
                let x = self.expr(&a[0], sc);
                let dx = self.dshape.take();
                let y = self.expr(&a[1], sc);
                if let Some(sh) = self.shape.take().filter(|sh| !sh.bag) {
                    if let Some(d) = dx {
                        let sh2 = sh.clone();
                        self.dshape = Some(DShape {
                            var: d.var,
                            direct: false,
                            prog: Rc::new(move |cx, ops| {
                                if !(d.prog)(cx, ops)? {
                                    return Ok(false);
                                }
                                ops.push(DOp::Set { e: sh2.eval(cx)?, add: true });
                                Ok(true)
                            }),
                        });
                        self.dshape_ok = true;
                    }
                    // S \cup {e}
                    return Box::new(move |cx| {
                        let xs = as_set(x(cx)?)?;
                        let e = sh.eval(cx)?;
                        if let Some(v) = set_one(&xs, &e, true) {
                            return Ok(v);
                        }
                        let ys = as_set(y(cx)?)?;
                        cx.ev.set_union(xs, ys)
                    });
                }
                Box::new(move |cx| {
                    let x = as_set(x(cx)?)?;
                    let y = as_set(y(cx)?)?;
                    cx.ev.set_union(x, y)
                })
            }
            K::Diff | K::Cap => {
                let x = self.expr(&a[0], sc);
                let dx = self.dshape.take();
                let y = self.expr(&a[1], sc);
                let diff = k == K::Diff;
                let one = self.shape.take().filter(|sh| !sh.bag && diff);
                if let (Some(d), Some(sh2)) = (dx, one.clone()) {
                    self.dshape = Some(DShape {
                        var: d.var,
                        direct: false,
                        prog: Rc::new(move |cx, ops| {
                            if !(d.prog)(cx, ops)? {
                                return Ok(false);
                            }
                            ops.push(DOp::Set { e: sh2.eval(cx)?, add: false });
                            Ok(true)
                        }),
                    });
                    self.dshape_ok = true;
                }
                Box::new(move |cx| {
                    if let Some(sh) = &one {
                        // S \ {e}
                        let xs = as_set(x(cx)?)?;
                        let e = sh.eval(cx)?;
                        if let Some(v) = set_one(&xs, &e, false) {
                            return Ok(v);
                        }
                    }
                    let x = as_set(x(cx)?)?;
                    let y = as_set(y(cx)?)?;
                    if let Some(r) = op_as_made(if diff { 2 } else { 1 }, &x, &y) {
                        return r;
                    }
                    if x.reducible() && (diff || y.reducible()) {
                        let mut out = Vec::new();
                        for e in x.elems()? {
                            if y.contains(e)? != diff {
                                out.push(e.clone());
                            }
                        }
                        return Ok(SetV::of(out));
                    }
                    Ok(Value::Set(Rc::new(SetV::new(if diff { SetK::Diff(x, y) } else { SetK::Cap(x, y) }))))
                })
            }
            K::SetEnum if a.len() == 1 => {
                let e: Rc<CE> = Rc::new(self.expr(&a[0], sc));
                self.shape = Some(One { bag: false, elem: e.clone(), clear: vec![] });
                self.shape_ok = true;
                Box::new(move |cx| Ok(SetV::of(vec![e(cx)?])))
            }
            K::SetEnum => {
                let ces: Vec<CE> = a.iter().map(|x| self.expr(x, sc)).collect();
                Box::new(move |cx| {
                    let mut out = Vec::with_capacity(ces.len());
                    for c in &ces {
                        out.push(c(cx)?);
                    }
                    Ok(set_as_made(out))
                })
            }
            K::Tuple => {
                let ces: Vec<CE> = a.iter().map(|x| self.expr(x, sc)).collect();
                Box::new(move |cx| {
                    let mut out = Vec::with_capacity(ces.len());
                    for c in &ces {
                        out.push(c(cx)?);
                    }
                    Ok(Value::Tuple(TupleV::rc(out)))
                })
            }
            K::Cross => {
                let nfb = self.nfb;
                let ces: Vec<CE> = a.iter().map(|x| self.expr(x, sc)).collect();
                if self.nfb > nfb + 1 {
                    // (several parts for the tree-walker: the product is, in one piece, so that a plan is
                    // not judged on more fallbacks than it would otherwise have, see `Usage`)
                    return self.fallback(n, sc);
                }
                Box::new(move |cx| {
                    let mut sets = Vec::with_capacity(ces.len());
                    for c in &ces {
                        sets.push(as_set(c(cx)?)?);
                    }
                    Ok(Value::Set(Rc::new(SetV::new(SetK::Cross(sets)))))
                })
            }
            // [S -> T] and SUBSET S stay symbolic, as in the tree-walker (`x \in [S -> T]` in a TypeOK
            // asks membership of them without building them)
            K::FnSet => {
                let (s, t) = (self.expr(&a[0], sc), self.expr(&a[1], sc));
                Box::new(move |cx| {
                    let s = as_set(s(cx)?)?;
                    Ok(Value::Set(Rc::new(SetV::new(SetK::FcnSet(s, as_set(t(cx)?)?)))))
                })
            }
            K::Powerset => {
                let s = self.expr(&a[0], sc);
                Box::new(move |cx| Ok(Value::Set(Rc::new(SetV::new(SetK::Subset(as_set(s(cx)?)?))))))
            }
            K::Domain => {
                if !self.operand_ok(&a[0], sc) {
                    return self.fallback(n, sc);
                }
                let f = self.expr(&a[0], sc);
                Box::new(move |cx| {
                    let f = f(cx)?;
                    if let Value::LazyFcn(lf) = &f {
                        return Ok(Value::Set(lf.domain(cx.ev)?));
                    }
                    match domain_of(&f) {
                        Some(d) => Ok(Value::Set(d)),
                        None => bail(),
                    }
                })
            }
            _ => self.fallback(n, sc),
        }
    }

    // ---------- actions ----------
    /// The variables of `UNCHANGED e` when `e` is a variable, a tuple of such, or a name for one.
    fn unchanged_vars(&self, e: N, out: &mut Vec<u32>, depth: u32) -> bool {
        if depth > 16 {
            return false;
        }
        if let Some(i) = var_of(e) {
            out.push(i as u32);
            return true;
        }
        match &e.e {
            E::Op(K::Tuple, items) => items.iter().all(|x| self.unchanged_vars(x, out, depth + 1)),
            E::App { args, r, .. } if args.is_empty() => match r.get() {
                Res::Def(d) => {
                    let d = d.over.get().unwrap_or(d);
                    match d.body.get() {
                        Some(b) if d.builtin.get().is_none() && d.inst.is_none() && d.params.is_empty() && matches!(b.e, E::Op(K::Tuple, _)) => self.unchanged_vars(b, out, depth + 1),
                        _ => false,
                    }
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn act(&mut self, n: N, sc: &Rc<Sc>) -> AE {
        let inner = self.act_inner(n, sc);
        // once every variable is assigned the tree-walker treats what follows as a plain predicate
        let sc = sc.clone();
        Box::new(move |cx, k| {
            if cx.ev.n_assigned.get() == cx.nv {
                if eval_debug() {
                    eprintln!("fallback all-assigned at line {} col {}", n.loc[0], n.loc[1]);
                }
                cx.fallbacks.set(cx.fallbacks.get() + 1);
                let ctx = build(&sc, cx, false)?;
                return cx.ev.enumerate(n, &ctx, k);
            }
            inner(cx, k)
        })
    }

    fn guard(&mut self, n: N, sc: &Rc<Sc>) -> AE {
        let ce = self.expr(n, sc);
        Box::new(move |cx, k| if truth(ce(cx)?)? { k() } else { Ok(()) })
    }

    /// With the step cache on: above the units the action is only disjunctions, existential quantifiers,
    /// LETs and inlined definitions; whatever else is met there is a unit.
    fn act_inner(&mut self, n: N, sc: &Rc<Sc>) -> AE {
        let top = std::mem::replace(&mut self.top, false);
        if !top || !self.cache {
            let r = self.act_inner0(n, sc);
            self.skel = None;
            return r;
        }
        let structural = match &n.e {
            E::Op(K::Or, _) | E::Let { .. } | E::Quant { forall: false, .. } => true,
            // anabasis: descend through constant-boolean IF so the live branch keeps its skeleton
            E::Op(K::If, a) if self.const_bool(&a[0], sc, 0, true).is_some() => true,
            E::App { r, .. } => matches!(r.get(), Res::Def(d) if d.over.get().unwrap_or(d).builtin.get().is_none()),
            _ => false,
        };
        if structural {
            self.descend = true;
            let r = self.act_inner0(n, sc);
            self.descend = false;
            return r;
        }
        self.unit(n, sc)
    }
    fn unit(&mut self, n: N, sc: &Rc<Sc>) -> AE {
        let inner = self.act_inner0(n, sc);
        // what the unit depends on besides the state: the variables bound by the quantifiers above it
        // (whether or not its own scope names them: an inlined definition sees them through its arguments)
        let bound = self.top_slots.clone();
        // values kept for by-name bindings may have been computed before the unit: they are computed
        // again inside it when it is recorded, so that what they read is noted
        let clear = self.cache_slots.clone();
        let id = (self.plan_id as u64) << 32 | self.units as u64;
        self.units += 1;
        let stat = Rc::new(UnitStat { loc: n.loc, lookups: Cell::new(0), hits: Cell::new(0), off: Cell::new(false), skip: Cell::new(0), penalty: Cell::new(0), phase: Cell::new(PH_WARM), count: Cell::new(0), acc: Default::default(), seen: Cell::new(0), arm: Cell::new(false), last: Cell::new((0.0, 0.0)), trials: Cell::new(0), again: Cell::new(1 << 20), held: Cell::new(false), mark: Cell::new(0), mark_l: Cell::new(0), stored: Cell::new(0), mark_s: Cell::new(0), mark_k: Cell::new(0) });
        self.unit_stats.push(stat.clone());
        let node = Rc::new(UnitNode { id, bound, clear, inner, stat, n });
        self.skel = Some(Skel::Unit(node.clone()));
        Box::new(move |cx, k| unit_run(cx, k, &node))
    }
    /// Compiles `n` above the units (`desc`), leaving its skeleton in `self.skel` when it has one.
    fn act_inner0(&mut self, n: N, sc: &Rc<Sc>) -> AE {
        let desc = self.descend;
        self.skel_out = None;
        let r = self.act_inner1(n, sc);
        let out = self.skel_out.take();
        self.skel = if desc { out } else { None };
        r
    }
    fn act_inner1(&mut self, n: N, sc: &Rc<Sc>) -> AE {
        let desc = std::mem::replace(&mut self.descend, false);
        // (`quick`: whether what is compiled after `n` still follows the conditions noted depends on `n`)
        let quick = std::mem::replace(&mut self.quick_open, false);
        self.budget -= 1;
        if self.budget < 0 {
            return fb_act(n, sc);
        }
        if quick {
            if let Some(t) = qtest(n, sc) {
                self.quick.push(t);
                self.quick_open = true;
            }
        }
        match &n.e {
            E::Op(k, a) => match k {
                K::And => {
                    self.quick_open = quick;
                    // (the first conjunct starts with the same assignments as the conjunction itself)
                    // anabasis: fold constant-boolean prefixes (e.g. `Faults /\ ...` when Faults=FALSE)
                    let mut items = Vec::with_capacity(a.len());
                    let mut prefix = true;
                    for x in a {
                        if prefix {
                            // Never fold `\/` inside an action: `TRUE \/ act` must enumerate both disjuncts.
                            match self.const_bool(x, sc, 0, false) {
                                Some(true) => continue,
                                Some(false) => {
                                    self.quick_open = false;
                                    return Box::new(|_, _| Ok(()));
                                }
                                None => prefix = false,
                            }
                        }
                        items.push(if items.is_empty() { self.act_inner(x, sc) } else { self.act(x, sc) });
                    }
                    if items.is_empty() {
                        return Box::new(|_, k| k());
                    }
                    fn conj(items: &[AE], i: usize, cx: &Cx, k: &mut dyn FnMut() -> R<()>) -> R<()> {
                        if i + 1 == items.len() {
                            return items[i](cx, k);
                        }
                        items[i](cx, &mut || conj(items, i + 1, cx, &mut *k))
                    }
                    Box::new(move |cx, k| conj(&items, 0, cx, k))
                }
                K::Or => {
                    let mut sks = Some(vec![]);
                    let items: Vec<AE> = a
                        .iter()
                        .map(|x| {
                            self.top = desc;
                            let it = self.act_inner(x, sc);
                            match (self.skel.take(), &mut sks) {
                                (Some(s), Some(v)) => v.push(s),
                                _ => sks = None,
                            }
                            it
                        })
                        .collect();
                    self.skel_out = sks.map(Skel::Or);
                    Box::new(move |cx, k| {
                        for it in &items {
                            it(cx, k)?;
                        }
                        Ok(())
                    })
                }
                K::If => {
                    // anabasis: fold constant-boolean IF in actions (e.g. mutant switches) so dead
                    // branches spend no compiler budget and `quick_open` / `skel` stay intact.
                    if let Some(b) = self.const_bool(&a[0], sc, 0, true) {
                        self.quick_open = quick;
                        self.top = desc;
                        let it = self.act_inner(if b { &a[1] } else { &a[2] }, sc);
                        self.skel_out = self.skel.take();
                        return it;
                    }
                    let c = self.expr(&a[0], sc);
                    let (t, e) = (self.act_inner(&a[1], sc), self.act_inner(&a[2], sc));
                    Box::new(move |cx, k| if truth(c(cx)?)? { t(cx, k) } else { e(cx, k) })
                }
                K::Eq | K::In => {
                    // x' = e / x' \in S with x' a variable named directly
                    let tgt = match &a[0].e {
                        E::Op(K::Prime, p) => var_of(&p[0]),
                        _ => None,
                    };
                    match tgt {
                        Some(idx) => {
                            let rhs = self.expr(&a[1], sc);
                            let dprog = self.dshape.take().filter(|d| d.var == idx && self.cache && *k == K::Eq).map(|d| d.prog);
                            let assigned = fb_act(n, sc);
                            let is_eq = *k == K::Eq;
                            Box::new(move |cx, k| {
                                if !cx.nxt.is_undef(idx) {
                                    // already assigned: a condition on the next state
                                    return assigned(cx, k);
                                }
                                let ev = cx.ev;
                                if let (Some(prog), true) = (&dprog, cx.rec_on.get()) {
                                    // recording for the step cache: the new value as changes to the old one
                                    let mut ops = vec![];
                                    if prog(cx, &mut ops)? {
                                        if let Some(v) = apply_ops(cx, &cx.cur.get(idx), &ops, n) {
                                            cx.nxt.set(idx, v);
                                            cx.rec.borrow_mut().delta[idx] = Some(ops);
                                            ev.n_assigned.set(ev.n_assigned.get() + 1);
                                            let r = k();
                                            cx.nxt.clear(idx);
                                            cx.rec.borrow_mut().delta[idx] = None;
                                            ev.n_assigned.set(ev.n_assigned.get() - 1);
                                            return r;
                                        }
                                    }
                                }
                                if is_eq {
                                    let v = ev.settle(rhs(cx)?)?;
                                    cx.nxt.set(idx, v);
                                    ev.n_assigned.set(ev.n_assigned.get() + 1);
                                    let r = k();
                                    cx.nxt.clear(idx);
                                    ev.n_assigned.set(ev.n_assigned.get() - 1);
                                    return r;
                                }
                                let s = as_set(rhs(cx)?)?;
                                let es = s.walk()?;
                                ev.n_assigned.set(ev.n_assigned.get() + 1);
                                let mut r = Ok(());
                                match es {
                                    Elems::Kept(es) => {
                                        for x in es {
                                            cx.nxt.set(idx, ev.settle(x.clone())?);
                                            r = crate::eval::cancel_point().and_then(|_| k()); // anabasis
                                            if r.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    made => {
                                        r = made
                                            .until(&mut |x| {
                                                cx.nxt.set(idx, ev.settle(x.clone())?);
                                                k()?;
                                                Ok(false)
                                            })
                                            .map(|_| ())
                                    }
                                }
                                cx.nxt.clear(idx);
                                ev.n_assigned.set(ev.n_assigned.get() - 1);
                                r
                            })
                        }
                        None => match &a[0].e {
                            // the left side may still denote a primed variable (a parameter, a definition)
                            E::Op(K::Prime, _) | E::Let { .. } => fb_act(n, sc),
                            E::App { name, args, r, .. } if args.is_empty() => match r.get() {
                                Res::Local if matches!(lookup(sc, *name), Found::Slot(_) | Found::Const(_)) => self.guard(n, sc),
                                Res::Decl(d) if d.subst.get().is_none() => self.guard(n, sc),
                                _ => fb_act(n, sc),
                            },
                            _ => self.guard(n, sc),
                        },
                    }
                }
                K::Unchanged => {
                    let mut idxs = vec![];
                    // anabasis: support arbitrarily many variables and variable indices >= 64
                    if !self.unchanged_vars(&a[0], &mut idxs, 0) {
                        return fb_act(n, sc);
                    }
                    let max_idx = idxs.iter().copied().max().unwrap_or(0) as usize;
                    let mut seen = vec![0u64; (max_idx / 64) + 1];
                    let distinct = idxs.iter().all(|&i| {
                        let w = (i as usize) / 64;
                        let bit = 1u64 << ((i as usize) % 64);
                        let fresh = seen[w] & bit == 0;
                        seen[w] |= bit;
                        fresh
                    });
                    Box::new(move |cx, k| {
                        let ev = cx.ev;
                        if distinct && cx.nxt.can_fill(cx.cur, &idxs) {
                            cx.nxt.fill(cx.cur, &idxs);
                            ev.n_assigned.set(ev.n_assigned.get() + idxs.len() as i64);
                            if cx.rec_on.get() {
                                let mut rec = cx.rec.borrow_mut();
                                for &i in &idxs {
                                    rec.delta[i as usize] = Some(vec![]);
                                }
                            }
                            let r = k();
                            if cx.rec_on.get() {
                                let mut rec = cx.rec.borrow_mut();
                                for &i in &idxs {
                                    rec.delta[i as usize] = None;
                                }
                            }
                            for &i in idxs.iter().rev() {
                                cx.nxt.clear(i as usize);
                            }
                            ev.n_assigned.set(ev.n_assigned.get() - idxs.len() as i64);
                            return r;
                        }
                        if cx.rec_on.get() {
                            // (a comparison with the next state: not something an entry describes)
                            cx.rec.borrow_mut().bad = true;
                        }
                        let mut set: Vec<u32> = Vec::new();
                        let mut r: R<()> = Ok(());
                        let mut go_on = true;
                        for &i in &idxs {
                            let idx = i as usize;
                            if cx.nxt.is_undef(idx) {
                                let v = cx.cur.get(idx);
                                if matches!(v, Value::Undef) {
                                    r = bail();
                                    go_on = false;
                                    break;
                                }
                                cx.nxt.set(idx, v);
                                ev.n_assigned.set(ev.n_assigned.get() + 1);
                                set.push(i);
                            } else {
                                match val_eq(&cx.nxt.get(idx), &cx.cur.get(idx)) {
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
                        if go_on {
                            r = k();
                        }
                        for &i in set.iter().rev() {
                            cx.nxt.clear(i as usize);
                        }
                        ev.n_assigned.set(ev.n_assigned.get() - set.len() as i64);
                        r
                    })
                }
                // the enumerator has its own rules for these
                K::Imp | K::Subseteq | K::BoxAct | K::AngleAct | K::Cdot => fb_act(n, sc),
                _ => self.guard(n, sc),
            },
            E::Quant { forall: false, bounds, body } => {
                let (nm, set) = match simple_bound(bounds) {
                    Some(x) => x,
                    None => {
                        let (b, inner) = match self.bounds(bounds, sc) {
                            Some(x) => x,
                            None => return fb_act(n, sc),
                        };
                        self.top = desc;
                        let mark = self.top_slots.len();
                        if desc {
                            for fb in &b.flat {
                                self.top_slots.extend_from_slice(&fb.slots);
                            }
                        }
                        let body = self.act_inner(body, &inner);
                        self.top_slots.truncate(mark);
                        return Box::new(move |cx, k| {
                            b.each(cx, true, &mut || {
                                body(cx, &mut *k)?;
                                Ok(false)
                            })?;
                            Ok(())
                        });
                    }
                };
                let set_n = set;
                let set: Rc<CE> = Rc::new(self.expr(set, sc));
                let slot = self.slot();
                self.top = desc;
                if desc {
                    self.top_slots.push(slot);
                }
                let inner = push(sc, ScK::Slot { name: nm, slot });
                let pre = Pre::of(body, &inner, slot);
                let body = self.act_inner(body, &inner);
                let body_skel = self.skel.take();
                if desc {
                    self.top_slots.pop();
                }
                let set2 = set.clone();
                let run: Rc<AE> = Rc::new(Box::new(move |cx, k| {
                    let s = as_set(set(cx)?)?;
                    if let SetK::Interval(lo, hi) = &s.k {
                        for i in *lo..=*hi {
                            cx.f.set(slot, Value::Int(i));
                            body(cx, k)?;
                        }
                        return Ok(());
                    }
                    let es = match s.walk()? {
                        Elems::Kept(es) => es,
                        made => {
                            made.until(&mut |x| {
                                cx.f.set(slot, x.clone());
                                body(cx, &mut *k)?;
                                Ok(false)
                            })?;
                            return Ok(());
                        }
                    };
                    for x in es {
                        crate::eval::cancel_point()?; // anabasis
                        if pre.as_ref().is_some_and(|p| p.fails(cx, x)) {
                            continue;
                        }
                        cx.f.set(slot, x.clone());
                        body(cx, k)?;
                    }
                    Ok(())
                }));
                if let (true, Some(b)) = (desc, body_skel) {
                    let dom = match &set_n.e {
                        E::Op(K::Domain, a) if a.len() == 1 && var_of(&a[0]).is_some() => Some(Dom::Domain(var_of(&a[0]).unwrap())),
                        _ if closed_const(set_n) => Some(Dom::Const { set: set2, ids: OnceCell::new() }),
                        _ => None,
                    };
                    self.skel_out = dom.map(|dom| Skel::Exists { slot, dom, body: Box::new(b), run: run.clone() });
                }
                Box::new(move |cx, k| run(cx, k))
            }
            E::Quant { forall: true, bounds, body } if primeless(n, &mut HashSet::new()) => {
                let (b, inner) = match self.bounds(bounds, sc) {
                    Some(x) => x,
                    None => return fb_act(n, sc),
                };
                let body = self.act(body, &inner);
                Box::new(move |cx, k| {
                    // The enumerator takes \A as the conjunction of its body over the bindings, so the
                    // rest of the action follows once for every way of satisfying them all (a disjunction
                    // or \E in the body can be satisfied in several). A body that cannot assign leaves the
                    // state as it was in each of them: count the ways, then go on that many times.
                    let mut ways: u64 = 1;
                    b.each(cx, true, &mut || {
                        let mut m: u64 = 0;
                        body(cx, &mut || {
                            m += 1;
                            Ok(())
                        })?;
                        ways = match ways.checked_mul(m) {
                            Some(w) => w,
                            None => return bail(),
                        };
                        Ok(ways == 0)
                    })?;
                    for _ in 0..ways {
                        k()?;
                    }
                    Ok(())
                })
            }
            E::Quant { .. } => fb_act(n, sc),
            E::Case { arms, other } => {
                let arms: Vec<(CE, AE)> = arms.iter().map(|(c, e)| (self.expr(c, sc), self.act_inner(e, sc))).collect();
                let other = other.as_ref().map(|o| self.act_inner(o, sc));
                Box::new(move |cx, k| {
                    for (c, e) in &arms {
                        if truth(c(cx)?)? {
                            return e(cx, k);
                        }
                    }
                    match &other {
                        Some(o) => o(cx, k),
                        None => bail(),
                    }
                })
            }
            E::Let { defs, body } => match self.let_scope(defs, sc) {
                Some((inner, clear)) => {
                    self.top = desc;
                    self.quick_open = quick;
                    let body = self.act_inner(body, &inner);
                    if let (true, Some(b)) = (desc, self.skel.take()) {
                        self.skel_out = Some(Skel::Pre { ops: clear.clone(), body: Box::new(b) });
                    }
                    Box::new(move |cx, k| {
                        run_pre(&clear, cx);
                        body(cx, k)
                    })
                }
                None => fb_act(n, sc),
            },
            E::App { name, args, r, .. } => {
                match r.get() {
                    Res::Def(d) => {
                        let d = d.over.get().unwrap_or(d);
                        if d.builtin.get().is_some() {
                            return self.guard(n, sc);
                        }
                        let body = match d.body.get() {
                            Some(b) if d.inst.is_none() => b,
                            _ => return fb_act(n, sc),
                        };
                        let id = d as *const Def as usize;
                        if self.stack.contains(&id) || self.stack.len() > 40 {
                            return fb_act(n, sc);
                        }
                        let root = Rc::new(Sc { k: ScK::Root(None), next: None });
                        match self.bind_args(&d.params, args, root, sc) {
                            Some((inner, clear)) => {
                                self.stack.push(id);
                                self.top = desc;
                                // (binding the arguments evaluates nothing: the conditions of the body follow)
                                self.quick_open = quick;
                                let b = self.act_inner(body, &inner);
                                self.stack.pop();
                                if let (true, Some(s)) = (desc, self.skel.take()) {
                                    self.skel_out = Some(Skel::Pre { ops: clear.clone(), body: Box::new(s) });
                                }
                                Box::new(move |cx, k| {
                                    run_pre(&clear, cx);
                                    b(cx, k)
                                })
                            }
                            None => fb_act(n, sc),
                        }
                    }
                    Res::Decl(d) => {
                        if d.subst.get().is_some() {
                            fb_act(n, sc)
                        } else {
                            self.guard(n, sc)
                        }
                    }
                    Res::Local => match lookup(sc, *name) {
                        // a bound variable or a constant: a plain condition
                        Found::Slot(_) | Found::Const(_) if args.is_empty() => self.guard(n, sc),
                        // a LET definition: its body, inlined, as the enumerator enters it
                        Found::Let(def_sc, head) => {
                            let d = match &def_sc.k {
                                ScK::Let { d, .. } => *d,
                                _ => unreachable!(),
                            };
                            let id = d as *const DefNode as usize;
                            if self.stack.contains(&id) || self.stack.len() > 40 {
                                return fb_act(n, sc);
                            }
                            match self.bind_args(&d.params, args, head.clone(), sc) {
                                Some((inner, clear)) => {
                                    self.stack.push(id);
                                    self.quick_open = quick;
                                    let b = self.act_inner(&d.body, &inner);
                                    self.stack.pop();
                                    Box::new(move |cx, k| {
                                        run_pre(&clear, cx);
                                        b(cx, k)
                                    })
                                }
                                None => fb_act(n, sc),
                            }
                        }
                        // a parameter: the enumerator enters the expression it stands for
                        _ => fb_act(n, sc),
                    },
                    Res::None => fb_act(n, sc),
                }
            }
            // the enumerator enters the body of a lazily evaluated function; a state variable is not one
            E::FnApp { f, .. } if var_of(f).is_some() => self.guard(n, sc),
            E::FnApp { .. } => fb_act(n, sc),
            _ => self.guard(n, sc),
        }
    }
}

/// A unit with the step cache on: the stored successors when an entry matches the state, else an
/// evaluation that is recorded and stored.
fn unit_run(cx: &Cx, k: &mut dyn FnMut() -> R<()>, u: &UnitNode) -> R<()> {
    let table = match cx.cache {
        Some(t) if !cx.rec_on.get() && cx.ev.n_assigned.get() == 0 => t,
        _ => return (u.inner)(cx, k),
    };
    if !use_cache(cx, &u.stat) {
        return (u.inner)(cx, k);
    }
    let nv = cx.nv as usize;
    if cx.cur_ids.len() < nv {
        return (u.inner)(cx, k);
    }
    let mut bids: SmallIds = SmallIds::new();
    let all = cx.f.with(|fv| u.bound.iter().all(|&s| matches!(fv.get(s).and_then(crate::hashcons::id), Some(x) if bids.push(x))));
    if !all {
        return (u.inner)(cx, k);
    }
    unit_cached(cx, k, table, u, bids.as_slice(), &|| {})
}
/// Whether this evaluation of the unit goes through the cache (and the bookkeeping of that decision).
#[inline(always)]
fn use_cache(cx: &Cx, stat: &Rc<UnitStat>) -> bool {
    // (the common case: a unit that has the cache, between two looks at how it does)
    let c = stat.count.get() + 1;
    if stat.phase.get() == PH_ON && c % 4096 != 0 && !cx.cache_always {
        stat.count.set(c);
        return true;
    }
    // (and a unit that does not pay, until it is tried again)
    if stat.phase.get() == PH_OFF && c < stat.skip.get() && !cx.cache_always {
        stat.count.set(c);
        return false;
    }
    use_cache_slow(cx, stat)
}
#[inline(never)]
fn use_cache_slow(cx: &Cx, stat: &Rc<UnitStat>) -> bool {
    // Whether the cache pays is measured, not assumed, and measured on the whole work per state rather
    // than on the unit alone (a successor built from an entry shares its new values with its parent and
    // with the other successors built from that entry, which saves time after the unit, in fingerprinting
    // and in memory). After a warm-up the unit goes on trial: each state expanded is taken with or without
    // the cache, by a hash of its number, and the time from that expansion to the next is added to the one
    // or the other mean of every unit on trial evaluated in it (`UnitStat::sample`). The choice is the same
    // for all units on trial, so units that are tried together are judged together, on their joint effect
    // (the effect of one unit alone is often too small to tell from noise in a reasonable time, while
    // twenty such effects add up). A unit gets the cache when the mean with it is lower by 2.5 standard
    // errors (looked at every 256 states from 512 per side on), or by one standard error after 4096
    // states per side; the trial ends without the cache when the mean with it is higher by as much, or
    // higher at all past 1024 states per side (a trial costs time too). A unit that has the cache goes on
    // trial again after a million evaluations (or 16 times the length of its last trial, if that is more),
    // or when 4096 evaluations missed more than one time in five, and keeps it unless that trial goes
    // against it; a unit that does not pay is evaluated without the cache for as long, longer when it
    // fails again (up to 4 million evaluations; at once 4 million when it is far from paying).
    // Time is not all a trial costs. A state taken with the cache is interned, and so are the values of
    // its successors, and the table keeps them (`hashcons`). Where nothing else would (`Meas::spare`),
    // a warm-up and trial that have made the table keep more than the cache's own budget end without
    // the cache: with large states that share little this comes before the times can tell, and then
    // how much memory a run takes does not depend on how its trials happen to go.
    if cx.cache_always {
        // EVERYSTATE_STEP_CACHE=always (for testing): every unit uses the cache, whether or not it pays
        return true;
    }
    let c = stat.count.get() + 1;
    stat.count.set(c);
    match stat.phase.get() {
        PH_OFF => {
            if c >= stat.skip.get() {
                stat.enter(PH_WARM);
            }
            false
        }
        PH_WARM => {
            if c == 1 {
                stat.mark.set(stat.hits.get());
                stat.mark_l.set(stat.lookups.get());
                stat.mark_s.set(stat.stored.get());
                stat.mark_k.set(crate::hashcons::kept());
            }
            if cx.meas.kept_too_much(stat) {
                stat.turn_off(true);
                return false;
            }
            if c == 32 && stat.hits.get() == stat.mark.get() && stat.stored.get() == stat.mark_s.get() {
                // nothing could be stored in 32 evaluations (the tree-walker was needed, or the key is too
                // large): no entry will ever be found
                stat.turn_off(true);
            } else if c == 256 {
                // a table that is still mostly missing after 256 lookups is not going to pay
                if (stat.hits.get() - stat.mark.get()) * 2 < 256 {
                    stat.turn_off(true);
                } else {
                    stat.begin_trial(cx.meas);
                }
            }
            true
        }
        PH_TRIAL => {
            if !stat.held.get() && cx.meas.kept_too_much(stat) {
                cx.meas.active.set(cx.meas.active.get() - 1);
                stat.turn_off(true);
                return false;
            }
            let e = cx.meas.exp.get();
            if stat.seen.get() != e {
                stat.seen.set(e);
                stat.arm.set((sc_::mix(e, 0x7A11) >> 17) & 1 == 1);
                cx.meas.touched.borrow_mut().push(stat.clone());
            }
            stat.arm.get()
        }
        _ => {
            if c % 4096 == 0 {
                let (looked, hit) = (stat.lookups.get() - stat.mark_l.get(), stat.hits.get() - stat.mark.get());
                if c >= stat.again.get() || hit * 5 < looked * 4 {
                    stat.begin_trial(cx.meas);
                } else {
                    stat.mark.set(stat.hits.get());
                    stat.mark_l.set(stat.lookups.get());
                }
            }
            true
        }
    }
}
const PH_WARM: u8 = 0;
const PH_TRIAL: u8 = 1;
const PH_ON: u8 = 3;
const PH_OFF: u8 = 4;
/// Nanoseconds from some fixed moment. (No clock in WebAssembly; the step cache is off there.)
#[cfg(not(target_arch = "wasm32"))]
fn now_ns() -> u64 {
    use std::sync::OnceLock;
    static T0: OnceLock<std::time::Instant> = OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64 + 1
}
#[cfg(target_arch = "wasm32")]
fn now_ns() -> u64 {
    0
}
/// The measurement shared by the units of one `Plans`: the number of the state being expanded, when its
/// expansion began, and the units on trial that were evaluated in it.
pub struct Meas {
    /// units on trial
    active: Cell<u32>,
    t0: Cell<u64>,
    exp: Cell<u64>,
    touched: RefCell<Vec<Rc<UnitStat>>>,
    /// the values this thread interns are kept by the table only (`Plans::spare`), and how many bytes
    /// of them a unit may add before it has the cache
    spare: Cell<bool>,
    room: usize,
}
impl Meas {
    fn new() -> Meas {
        Meas { active: Cell::new(0), t0: Cell::new(0), exp: Cell::new(1), touched: RefCell::new(Vec::new()), spare: Cell::new(false), room: cache_budget() }
    }
    /// The table of values has grown by more than `room` since the warm-up of `stat` began, on a
    /// thread where that is memory the cache costs.
    fn kept_too_much(&self, stat: &UnitStat) -> bool {
        self.spare.get() && crate::hashcons::kept().saturating_sub(stat.mark_k.get()) > self.room
    }
    /// A state is about to be expanded: the time since the last such moment goes to the units on trial
    /// that were evaluated in between. (No clock is read while no unit is on trial.)
    #[inline]
    fn tick(&self) {
        if self.active.get() == 0 && self.t0.get() == 0 {
            return;
        }
        let now = now_ns();
        let t0 = self.t0.replace(if self.active.get() == 0 { 0 } else { now });
        self.exp.set(self.exp.get() + 1);
        let mut t = self.touched.borrow_mut();
        if t0 != 0 {
            for u in t.iter() {
                u.sample((now - t0) as f64, self);
            }
        }
        t.clear();
    }
}
#[derive(Default)]
struct Acc {
    sum: Cell<f64>,
    sq: Cell<f64>,
    n: Cell<u64>,
}
impl Acc {
    fn add(&self, x: f64) {
        self.sum.set(self.sum.get() + x);
        self.sq.set(self.sq.get() + x * x);
        self.n.set(self.n.get() + 1);
    }
    fn reset(&self) {
        self.sum.set(0.0);
        self.sq.set(0.0);
        self.n.set(0);
    }
    fn mean(&self) -> f64 {
        self.sum.get() / self.n.get().max(1) as f64
    }
    /// the variance of the mean
    fn var_mean(&self) -> f64 {
        let n = self.n.get().max(2) as f64;
        let m = self.sum.get() / n;
        ((self.sq.get() / n - m * m).max(0.0)) / (n - 1.0)
    }
}
impl UnitStat {
    fn enter(&self, phase: u8) {
        self.phase.set(phase);
        self.count.set(0);
    }
    fn begin_trial(&self, meas: &Meas) {
        self.held.set(self.phase.get() == PH_ON);
        self.acc[0].reset();
        self.acc[1].reset();
        meas.active.set(meas.active.get() + 1);
        self.enter(PH_TRIAL);
    }
    /// One state expanded with this unit on trial took `dt` ns (to the next expansion).
    fn sample(&self, dt: f64, meas: &Meas) {
        if self.phase.get() != PH_TRIAL {
            return;
        }
        let (a, b) = (&self.acc[0], &self.acc[1]);
        let total = a.n.get() + b.n.get();
        // (one descheduled sample, or one that grew the fingerprint set, must not decide)
        let x = if total >= 32 { dt.min(8.0 * (a.sum.get() + b.sum.get()) / total as f64) } else { dt };
        self.acc[self.arm.get() as usize].add(x);
        let least = a.n.get().min(b.n.get());
        if least < 512 || (total + 1) % 256 != 0 {
            return;
        }
        let (plain, cached) = (a.mean(), b.mean());
        let se = (a.var_mean() + b.var_mean()).sqrt();
        let d = cached - plain;
        self.last.set((plain, cached));
        self.trials.set(total + 1);
        let done = least >= 4096;
        // (a trial of n evaluations is followed by at least 16 n evaluations without one)
        self.again.set((self.count.get() * 16).max(1 << 20));
        // (a unit that had the cache keeps it unless the trial goes against it)
        let held = self.held.get();
        if d < -2.5 * se || (done && d < if held { se } else { -se }) {
            meas.active.set(meas.active.get() - 1);
            self.penalty.set(0);
            self.off.set(false);
            self.mark.set(self.hits.get());
            self.mark_l.set(self.lookups.get());
            self.enter(PH_ON);
        } else if d > 2.5 * se || done || (!held && least >= 1024 && d > 0.0) {
            // (a trial costs time too: past 1024 states per side it goes on only while the cache is ahead)
            meas.active.set(meas.active.get() - 1);
            self.turn_off(d > 3.0 * se && d > 0.05 * plain);
        }
    }
    /// The cache does not pay for this unit; `far`: not worth trying again soon.
    fn turn_off(&self, far: bool) {
        let p = if far { 1 << 22 } else { (self.penalty.get() * 2).clamp(1 << 18, 1 << 22) };
        self.penalty.set(p);
        self.skip.set(p.max(self.again.get()));
        self.off.set(true);
        self.enter(PH_OFF);
    }
}
/// A unit through the cache, with these bound values: the stored successors when an entry matches the
/// state, else an evaluation that is recorded and stored. `before` is called before anything is evaluated
/// on values (the skeleton builds them then).
#[inline(always)]
fn unit_cached(cx: &Cx, k: &mut dyn FnMut() -> R<()>, table: &RefCell<Table>, u: &UnitNode, bids: &[crate::hashcons::Id], before: &dyn Fn()) -> R<()> {
    let stat = &u.stat;
    stat.lookups.set(stat.lookups.get() + 1);
    // 1. an entry whose unit, bound values and located values all match this state (successors collected
    // as ids: the rows go straight there)
    if let Some(out) = cx.out {
        let t = table.borrow();
        let mut o = out.borrow_mut();
        let mark = o.mark();
        let o = &mut *o;
        if cached_rows(&t, cx, u.id, bids, u.n, &mut o.ids, Some(&mut o.meta)).is_some() {
            // (the table's counts of lookups and hits are those of its units: see `Plans::report`)
            stat.hits.set(stat.hits.get() + 1);
            return Ok(());
        }
        o.truncate(mark);
    }
    unit_cached_values(cx, k, table, u, bids, before)
}
/// `unit_cached` past an entry for the ids: successors as values, or a miss.
#[inline(never)]
fn unit_cached_values(cx: &Cx, k: &mut dyn FnMut() -> R<()>, table: &RefCell<Table>, u: &UnitNode, bids: &[crate::hashcons::Id], before: &dyn Fn()) -> R<()> {
    let nv = cx.nv as usize;
    let stat = &u.stat;
    let ev = cx.ev;
    if cx.out.is_none() {
        let mut rows = vec![];
        let hit = cached_rows(&table.borrow(), cx, u.id, bids, u.n, &mut rows, None);
        if hit.is_some() {
            stat.hits.set(stat.hits.get() + 1);
            return emit_values(cx, k, ev, &rows, nv);
        }
    }
    // 2. evaluate, noting what is read and how each variable gets its value
    before();
    for &s in &u.clear {
        cx.f.clear(s);
    }
    {
        let mut rec = cx.rec.borrow_mut();
        rec.reads.clear();
        rec.bad = false;
        rec.succs.clear();
        rec.delta.clear();
        rec.delta.resize(nv, None);
    }
    let f0 = cx.fallbacks.get();
    cx.rec_on.set(true);
    let r = (u.inner)(cx, &mut || {
        cx.nxt.with(|nx| {
            let mut rec = cx.rec.borrow_mut();
            let mut ws = Vec::with_capacity(nv);
            for i in 0..nv {
                match rec.delta[i].clone() {
                    Some(ops) => ws.push(Write::Delta(ops)),
                    None => {
                        if i >= nx.len() || matches!(nx[i], Value::Undef) {
                            rec.bad = true;
                        } else {
                            ws.push(Write::Val(nx[i].clone()));
                        }
                    }
                }
            }
            rec.succs.push(ws);
        });
        k()
    });
    cx.rec_on.set(false);
    let mut t = table.borrow_mut();
    let rec = cx.rec.borrow();
    let stored = r.is_ok() && !rec.bad && cx.fallbacks.get() == f0 && sc_::store(&mut t, cx.cur_ids, sc_::Recorded { unit: u.id, bound: bids, reads: &rec.reads, succs: &rec.succs });
    if !stored {
        t.n.uncacheable += 1;
    } else {
        stat.stored.set(stat.stored.get() + 1);
    }
    r
}

/// Up to 24 ids on the stack (the bound values of a unit, or the located values of a template).
struct SmallIds {
    n: usize,
    /// (the first `n` are set; one of these is made per action and state, and not cleared)
    a: [std::mem::MaybeUninit<crate::hashcons::Id>; 24],
}
impl SmallIds {
    #[inline]
    fn new() -> SmallIds {
        SmallIds { n: 0, a: [std::mem::MaybeUninit::uninit(); 24] }
    }
    /// False when full.
    #[inline]
    fn push(&mut self, x: crate::hashcons::Id) -> bool {
        if self.n == self.a.len() {
            return false;
        }
        self.a[self.n].write(x);
        self.n += 1;
        true
    }
    #[inline]
    fn as_slice(&self) -> &[crate::hashcons::Id] {
        // SAFETY: the first `n` ids were written by `push`
        unsafe { std::slice::from_raw_parts(self.a.as_ptr() as *const crate::hashcons::Id, self.n) }
    }
}

/// The successors an entry gives for this state; how many. Without `meta` they are appended to `ids` as
/// rows of `nv` ids. With it each is noted there; with `cx.fpx` too, a successor whose fingerprint can
/// be told from the changes is noted as a recipe, to be built only if it is a new state (most are
/// not), and the rest as rows with their fingerprints. None: no entry matches, or a change cannot be
/// applied (part of a row may then have been added).
fn cached_rows(t: &Table, cx: &Cx, unit: u64, bids: &[crate::hashcons::Id], n: N, ids: &mut Vec<crate::hashcons::Id>, mut meta: Option<&mut sc_::RowMeta>) -> Option<usize> {
    let cur = cx.cur_ids;
    let tm = t.template(sc_::template_hash(unit, bids), unit, bids)?;
    let mut key = SmallIds::new();
    let mut h = sc_::leaf_hash_start(tm.version);
    for &loc in tm.locs.iter() {
        let x = t.locate(cur, loc)?;
        key.push(x);
        h = sc_::mix(h, x as u64);
    }
    let (slot, leaf) = t.leaf_slot(h, tm.version, key.as_slice())?;
    let nv = cx.nv as usize;
    for (si, s) in leaf.succs.iter().enumerate() {
        if let (Some(m), Some(fx)) = (&mut meta, cx.fpx) {
            if let Some(fp) = delta_fingerprint(t, fx, cur, s) {
                if fx.verify {
                    verify_delta(t, cx, fx, cur, s, n, fp);
                }
                // (the search looks it up in the seen set soon: the load starts now)
                fx.seen.prefetch(fp);
                m.recipe(fp, sc_::Recipe { slot: slot.clone(), succ: si as u32, n });
                continue;
            }
        }
        let base = ids.len();
        ids.extend_from_slice(&cur[..nv]);
        build_puts(t, cx, cur, s, n, &mut ids[base..base + nv])?;
        let Some(m) = &mut meta else {
            continue;
        };
        let Some(fx) = cx.fpx else {
            m.added(0);
            continue;
        };
        // the parent's fingerprint with the terms of the changed variables replaced
        let mut sum = fx.sum;
        for (var, _) in s.iter() {
            let i = *var as usize;
            let x = ids[base + i];
            if x != cur[i] {
                sum = sum.wrapping_sub(fx.terms[i]).wrapping_add(crate::checker::var_term(i, fx.ids.word(x)));
            }
        }
        m.added(crate::checker::fp_finish(sum));
    }
    Some(leaf.succs.len())
}
/// `row` (a copy of the parent's, `cur`) with the changes `s` made. None when a change cannot be applied.
#[inline]
fn build_puts(t: &Table, cx: &Cx, cur: &[crate::hashcons::Id], s: &[(u32, sc_::Put)], n: N, row: &mut [crate::hashcons::Id]) -> Option<()> {
    for (var, put) in s.iter() {
        let i = *var as usize;
        row[i] = match put {
            sc_::Put::Id { id, .. } => *id,
            sc_::Put::Delta { id, ops, .. } => t.applied(cur[i], *id, |parent| apply_ops(cx, parent, ops, n))?,
        };
    }
    Some(())
}
/// Checks that the successor the changes `s` give has the fingerprint `fp`, and that they apply.
#[cold]
fn verify_delta(t: &Table, cx: &Cx, fx: &FpCtx, cur: &[crate::hashcons::Id], s: &[(u32, sc_::Put)], n: N, fp: u64) {
    let nv = cx.nv as usize;
    let mut row = cur[..nv].to_vec();
    build_puts(t, cx, cur, s, n, &mut row).expect("changes whose fingerprint is known apply");
    let mut sum = fx.sum;
    for k in 0..nv {
        if row[k] != cur[k] {
            sum = sum.wrapping_sub(fx.terms[k]).wrapping_add(crate::checker::var_term(k, crate::value::value_word(&crate::hashcons::value(row[k])).unwrap()));
        }
    }
    assert_eq!(crate::checker::fp_finish(sum), fp, "the fingerprint of a successor from its changes");
}
/// EVERYSTATE_VERIFY_DELTAS=1: every fingerprint computed from changes is checked against the one of the
/// successor built (for testing).
pub fn verify_deltas() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var_os("EVERYSTATE_VERIFY_DELTAS").is_some())
}
/// The fingerprint of the successor of the state with ids `cur` that the changes `s` give, from the
/// parent's terms, without building it. None when a change has to be applied to tell.
#[inline]
fn delta_fingerprint(t: &Table, fx: &FpCtx, cur: &[crate::hashcons::Id], s: &[(u32, sc_::Put)]) -> Option<u64> {
    let mut sum = fx.sum;
    for (var, put) in s.iter() {
        let i = *var as usize;
        let w = match put {
            sc_::Put::Id { id, .. } if *id == cur[i] => continue,
            sc_::Put::Id { word, .. } => *word,
            sc_::Put::Delta { shift: Some(d), .. } => fx.words[i].wrapping_add(*d),
            sc_::Put::Delta { iops: Some(ops), id, .. } => t.delta_word(fx.ids, cur[i], *id, ops)?,
            sc_::Put::Delta { iops: None, .. } => return None,
        };
        sum = sum.wrapping_sub(fx.terms[i]).wrapping_add(crate::checker::var_term(i, w));
    }
    Some(crate::checker::fp_finish(sum))
}

/// Hands on the successors of a hit, given as rows of ids, as values in the next state, one successor at
/// a time.
fn emit_values(cx: &Cx, k: &mut dyn FnMut() -> R<()>, ev: &Evaluator, rows: &[crate::hashcons::Id], nv: usize) -> R<()> {
    for row in rows.chunks_exact(nv) {
        cx.cur.with(|cv| {
            for i in 0..nv {
                cx.nxt.set(i, if row[i] == cx.cur_ids[i] { cv[i].clone() } else { crate::hashcons::value(row[i]) });
            }
        });
        ev.n_assigned.set(nv as i64);
        let r = k();
        for i in 0..nv {
            cx.nxt.clear(i);
        }
        ev.n_assigned.set(0);
        r?;
    }
    Ok(())
}
fn with_clear(clear: Vec<PreOp>, body: CE) -> CE {
    if clear.is_empty() {
        return body;
    }
    Box::new(move |cx| {
        run_pre(&clear, cx);
        body(cx)
    })
}

/// Enters an application of a definition with parameters, as the tree-walker counts them (`apply_def`):
/// the depth now. Fails at `DEPTH_MAX`, and when the stack is nearly used up.
#[inline]
fn enter_def(cx: &Cx) -> R<u32> {
    let cd = cx.ev.call_depth.get() + 1;
    if cd > DEPTH_MAX {
        return bail();
    }
    if cd & 63 == 0 {
        check_stack()?;
    }
    cx.ev.call_depth.set(cd);
    Ok(cd)
}
/// The body of an inlined definition from which a recursive definition may be called.
fn counted(body: CE) -> CE {
    Box::new(move |cx| {
        let cd = enter_def(cx)?;
        let r = body(cx);
        cx.ev.call_depth.set(cd - 1);
        r
    })
}
/// Can evaluating the body of `d` apply `d` again?
fn recursive(d: &'static Def) -> bool {
    fn reach(n: N, target: usize, seen: &mut HashSet<usize>) -> bool {
        if let E::App { r, .. } = &n.e {
            let x = match r.get() {
                Res::Def(x) => Some(x),
                Res::Decl(dc) => dc.subst.get(),
                _ => None,
            };
            if let Some(x) = x {
                let x = x.resolved();
                let id = x as *const Def as usize;
                if id == target {
                    return true;
                }
                if seen.insert(id) && x.builtin.get().is_none() {
                    if let Some(b) = x.body.get() {
                        if reach(b, target, seen) {
                            return true;
                        }
                    }
                }
            }
        }
        let mut r = false;
        for_children(n, &mut |c| {
            if !r && reach(c, target, seen) {
                r = true;
            }
        });
        r
    }
    match d.body.get() {
        Some(b) => reach(b, d as *const Def as usize, &mut HashSet::new()),
        None => false,
    }
}
/// `lf[arg]` for a function that is not evaluated: by its compiled constructor (`FnPt`) when it has one
/// and is `bare`, else by the tree-walker. `last`: the constructor this place applied last.
fn apply_lazy(cx: &Cx, lf: &Rc<LazyFcn>, arg: &Value, pts: &FnPts, last: &RefCell<Option<(usize, Rc<FnPt>)>>) -> R<Value> {
    let id = lf.node as *const Node as usize;
    let mut pt = None;
    if lf.bare() {
        let mut l = last.borrow_mut();
        if !matches!(&*l, Some((i, _)) if *i == id) {
            *l = pts.borrow().get(&id).map(|p| (id, p.clone()));
        }
        pt = l.as_ref().map(|x| x.1.clone());
    }
    let parts = pt.as_ref().and_then(|p| Some((p.sets.get()?, p.pats.get()?, p.body.get()?)));
    let (Some(pt), Some((sets, pats, body))) = (&pt, parts) else {
        cx.fallbacks.set(cx.fallbacks.get() + 1);
        return lf.apply(cx.ev, arg, false);
    };
    // (not while the step cache records what is read, which a value found would not read; nor while
    // the initial states are built in a state that changes in place)
    let memo = match &pt.memo {
        Some(m) if !m.off.get() && !cx.rec_on.get() && !cx.ev.init_mode.get() => Some(m),
        _ => None,
    };
    // the argument's place in the dense table, or its word
    let (mut place, mut word) = (None, None);
    let run = cx.ev.plan_run.get();
    if let Some(m) = memo {
        if m.run.get() != run {
            m.run.set(run);
            m.map.borrow_mut().clear();
            m.dense.borrow_mut().reset();
        }
        place = m.dense.borrow().place(arg);
        if place.is_none() && memo_arg(arg) {
            word = value_word(arg).ok();
        }
        if place.is_some() || word.is_some() {
            let asked = m.asked.get() + 1;
            m.asked.set(asked);
            let hit = match (place, word) {
                (Some(i), _) => Some(m.dense.borrow().vals[i].clone()).filter(|v| !matches!(v, Value::Undef)),
                (_, Some(w)) => m.map.borrow().get(&w).filter(|(a, _)| same_arg(a, arg)).map(|(_, v)| v.clone()),
                _ => None,
            };
            if let Some(v) = hit {
                m.found.set(m.found.get() + 1);
                return Ok(v);
            }
            if asked == LetMemo::WINDOW && m.found.get() < LetMemo::WINDOW / 2 {
                m.off.set(true);
                m.map.borrow_mut().clear();
                m.dense.borrow_mut().reset();
            }
        }
    }
    check_stack()?;
    let frame = pt.pool.borrow_mut().pop().unwrap_or_else(|| StateData::blank(pt.nslots.get().max(1)));
    let cx2 = Cx { f: &frame, call: None, ..*cx };
    let doms = lf.doms_with(|| sets.iter().map(|s| as_set(s(&cx2)?)).collect())?;
    if let Some(m) = memo.filter(|m| !m.off.get()) {
        let mut d = m.dense.borrow_mut();
        if d.k == 0 && (place.is_some() || word.is_some()) {
            d.learn(&doms, pats);
            place = d.place(arg);
        }
    }
    // (an argument with a place is in the domain)
    let known = place.is_some();
    let bind = |pat: &Pat, v: &Value| -> R<()> {
        match (pat, v) {
            (Pat::Names(slots), _) => frame.set(slots[0], v.clone()),
            (Pat::Tuple(slots), Value::Tuple(t)) if t.len() == slots.len() => {
                for (s, x) in slots.iter().zip(t.iter()) {
                    frame.set(*s, x.clone());
                }
            }
            _ => return bail(),
        }
        Ok(())
    };
    match &pats[..] {
        // one name or one tuple pattern: the argument is the element of the domain
        [(_, pat)] if matches!(pat, Pat::Tuple(_)) || matches!(pat, Pat::Names(s) if s.len() == 1) => {
            if !known && !doms[0].contains(arg)? {
                return bail();
            }
            bind(pat, arg)?;
        }
        // several: a tuple with one component per name or pattern
        _ => {
            let Value::Tuple(t) = arg else { return bail() };
            let mut i = 0;
            for (si, pat) in pats {
                let names = match pat {
                    Pat::Names(slots) => slots.len(),
                    Pat::Tuple(_) => 1,
                };
                for j in 0..names {
                    let Some(a) = t.get(i) else { return bail() };
                    i += 1;
                    if !known && !doms[*si].contains(a)? {
                        return bail();
                    }
                    match pat {
                        Pat::Names(slots) => frame.set(slots[j], a.clone()),
                        Pat::Tuple(_) => bind(pat, a)?,
                    }
                }
            }
            if i != t.len() {
                return bail();
            }
        }
    }
    let v = body(&cx2)?;
    for i in 0..pt.nslots.get() {
        frame.clear(i);
    }
    pt.pool.borrow_mut().push(frame);
    if let Some(m) = memo.filter(|m| !m.off.get() && memo_value(&v, 0)) {
        match (place, word) {
            // (not when a run in another state applied it meanwhile: the table may have another shape)
            (Some(i), _) if m.run.get() == run => m.dense.borrow_mut().put(i, v.clone()),
            (Some(_), _) => {}
            (_, Some(w)) if m.map.borrow().len() < LetMemo::ROOM => {
                m.map.borrow_mut().entry(w).or_insert_with(|| (arg.clone(), v.clone()));
            }
            _ => {}
        }
    }
    Ok(v)
}

/// The scope for the context a top-level action or invariant starts from: plain values and LET
/// definitions (an action that was split out of a LET). None when the context holds anything else, or a
/// LET definition that may reach an operator with an effect. Also the slots to clear at each evaluation.
fn root_scope(ctx: &C, c: &mut Comp, seen: &mut HashSet<usize>) -> Option<(Rc<Sc>, Vec<PreOp>)> {
    let mut nodes: Vec<&Rc<Ctx>> = vec![];
    let mut cur = ctx.as_ref();
    while let Some(node) = cur {
        if node.env || node.base.is_some() {
            return None;
        }
        nodes.push(node);
        cur = node.next.as_ref();
    }
    let mut sc = Rc::new(Sc { k: ScK::Root(ctx.clone()), next: None });
    let mut clear = vec![];
    for node in nodes.iter().rev() {
        let k = match &node.val {
            Bind::Val(v) if plain(v) => ScK::RootVal { name: node.name, v: v.clone() },
            Bind::LetLazy { d, .. } | Bind::LetOp(d) => {
                if impure(&d.body, seen) {
                    return None;
                }
                let cache = c.slot();
                c.cache_slots.push(cache);
                clear.push(PreOp::Clear(cache));
                ScK::Let { d, defs: &[], below: sc.clone(), head: node.let_head, cache, ce: RefCell::new(None), root: true }
            }
            _ => return None,
        };
        sc = push(&sc, k);
    }
    Some((sc, clear))
}

pub struct ActPlan {
    run: AE,
    frame: StateRef,
    use_: Usage,
    /// the top of the action on ids, when it has one (`Plans::run_skel`)
    skel: Option<Skel>,
    /// the conditions it starts with, when they can be tested without running it (`Plans::disabled`)
    quick: Option<Quick>,
    quick_use: QuickUse,
}
/// How often the conditions an action starts with were false of late. Where they mostly hold (an
/// action that is enabled in most states) the test is paid on top of the plan, so it is left out for
/// a while: counted in evaluations, not in time, and the successors are the same either way.
#[derive(Default)]
struct QuickUse {
    tried: Cell<u32>,
    disabled: Cell<u32>,
    /// evaluations still to go without the test
    skip: Cell<u32>,
}
const QUICK_WINDOW: u32 = 1024;
impl QuickUse {
    #[inline]
    fn note(&self, disabled: bool) {
        let t = self.tried.get() + 1;
        let d = self.disabled.get() + disabled as u32;
        if t < QUICK_WINDOW {
            self.tried.set(t);
            self.disabled.set(d);
        } else {
            // (a test costs about a tenth of a plan that stops at its first conjunct)
            if d * 4 < QUICK_WINDOW {
                self.skip.set(16 * QUICK_WINDOW);
            }
            self.tried.set(0);
            self.disabled.set(0);
        }
    }
}
pub struct PredPlan {
    run: CE,
    frame: StateRef,
    use_: Usage,
}
/// Compiled code that mostly hands over to the tree-walker costs more than the tree-walker alone (a
/// context is rebuilt for every fallback). Such a plan is switched off after a trial; the result is the
/// same either way.
#[derive(Default)]
struct Usage {
    runs: Cell<u32>,
    fallbacks: Cell<u64>,
    off: Cell<bool>,
}
impl Usage {
    #[inline]
    fn note(&self, fallbacks: u64) {
        let r = self.runs.get();
        if r < 512 {
            self.runs.set(r + 1);
            self.fallbacks.set(self.fallbacks.get() + fallbacks);
            if r + 1 == 512 && self.fallbacks.get() > 4 * 512 {
                self.off.set(true);
            }
        }
    }
}
#[derive(Default)]
pub struct Counters {
    /// actions / invariants evaluated by compiled code, by the tree-walker because they are not compiled,
    /// and by the tree-walker after the compiled attempt failed
    pub compiled: Cell<u64>,
    pub uncompiled: Cell<u64>,
    pub redone: Cell<u64>,
    /// fallback expressions evaluated inside compiled code
    pub fallbacks: Cell<u64>,
}
pub struct Plans {
    pub actions: Vec<Option<ActPlan>>,
    pub invariants: Vec<Option<PredPlan>>,
    /// the state constraints (CONSTRAINT), compiled as the invariants are
    pub constraints: Vec<Option<PredPlan>>,
    /// some function of the state keeps its values for a run of a plan (`FnMemo`): only then does a run
    /// take a number of its own (`Evaluator::plan_scope`), which costs a search of many short runs 1%
    fn_memo: bool,
    /// parts of the initial predicate
    pub inits: Rc<InitPlans>,
    pub n: Counters,
    blank: StateRef,
    /// the step cache, when it is on
    cache: Option<RefCell<Table>>,
    rec_on: Cell<bool>,
    rec: RefCell<Rec>,
    units: Vec<Rc<UnitStat>>,
    cache_always: bool,
    meas: Meas,
}

/// The plans of parts of the initial predicate, by node (`run_init`). They are kept apart, with what
/// running them needs, so that the enumeration can hold them while the checker it calls changes
/// (`Checker::compute_init`); behind an `Rc` in the checker, `Plans` would cost the search a load.
pub struct InitPlans {
    fn_memo: bool,
    list: Vec<(usize, PredPlan)>,
    pub n: Counters,
    blank: StateRef,
    rec_on: Cell<bool>,
    rec: RefCell<Rec>,
    meas: Meas,
}

/// The step cache is on with the compiled evaluator; EVERYSTATE_STEP_CACHE=off turns it off. (`on` and
/// `always` ask for it even with EVERYSTATE_EVAL=tree; `always` gives it to every unit, for testing.)
/// In WebAssembly it is off: there is no clock to measure whether it pays, so no unit would ever keep it.
pub fn cache_enabled() -> bool {
    if cfg!(target_arch = "wasm32") {
        return false;
    }
    match std::env::var("EVERYSTATE_STEP_CACHE").as_deref() {
        Ok("off") => false,
        Ok("on") | Ok("always") => true,
        _ => !matches!(std::env::var("EVERYSTATE_EVAL").as_deref(), Ok("tree")),
    }
}
fn cache_budget() -> usize {
    let mb: f64 = std::env::var("EVERYSTATE_STEP_CACHE_MB").ok().and_then(|v| v.parse().ok()).unwrap_or(32.0);
    (mb.max(0.001) * 1024.0 * 1024.0) as usize
}

/// The definition without parameters that the predicate is the name of, when it is nothing more and
/// stands in no context (under the substitution of an instance the same definition means something else).
fn named_def(p: &crate::model::Pred) -> Option<usize> {
    match &p.e.e {
        E::App { args, r, .. } if args.is_empty() && p.ctx.is_none() => match r.get() {
            Res::Def(d) => {
                let d = d.over.get().unwrap_or(d);
                d.params.is_empty().then_some(d as *const Def as usize)
            }
            _ => None,
        },
        _ => None,
    }
}

/// The body that `Evaluator::expand_app` gives a definition without parameters in no context, when it
/// is in no context either: one that is not built in and not instantiated.
pub(crate) fn init_body(r: Res) -> Option<N> {
    match r {
        Res::Def(d) => {
            let d = d.over.get().unwrap_or(d);
            if d.builtin.get().is_some() || d.inst.is_some() || !d.params.is_empty() {
                return None;
            }
            d.body.get()
        }
        _ => None,
    }
}

/// The compiled evaluator is the default; EVERYSTATE_EVAL=tree selects the tree-walker alone.
pub fn enabled() -> bool {
    !matches!(std::env::var("EVERYSTATE_EVAL").as_deref(), Ok("tree")) || cache_enabled()
}

/// `cache`: with the step cache, unless the environment turns it off (`cache_enabled`).
pub fn compile(model: &crate::model::Model, cache: bool) -> Plans {
    let cache_on = cache && cache_enabled();
    let memos0 = FN_MEMOS.with(|m| m.get());
    let mut plan_id: u32 = 0;
    let mut units = vec![];
    let mut actions = vec![];
    let reaches: Rc<RefCell<std::collections::HashMap<usize, bool>>> = Default::default();
    for a in &model.actions {
        let mut seen = HashSet::new();
        let mut c = Comp::new(cache_on, plan_id);
        c.reaches = reaches.clone();
        plan_id += 1;
        let root = if impure(a.e, &mut seen) { None } else { root_scope(&a.ctx, &mut c, &mut seen) };
        let (root, clear) = match root {
            Some(x) => x,
            None => {
                if eval_debug() {
                    eprintln!("action {}{} is not compiled (an operator with an effect, or a context that is not plain values and LET definitions)", a.name, a.params);
                }
                actions.push(None);
                continue;
            }
        };
        c.top = true;
        // (with no variable the tree-walker takes the whole action as a predicate: `Comp::act`)
        c.quick_open = !model.vars.is_empty();
        let body = c.act(a.e, &root);
        let steps = std::mem::take(&mut c.quick);
        let quick = (!steps.is_empty()).then_some(Quick { steps });
        units.append(&mut c.unit_stats);
        let skel = c.skel.take().filter(|_| model.vars.len() > 0).map(|sk| if clear.is_empty() { sk } else { Skel::Pre { ops: clear.clone(), body: Box::new(sk) } }).filter(|sk| sk.depth() <= PATH_MAX);
        if eval_debug() {
            eprintln!("action {}: {}{}", a.name, if skel.is_some() { "runs on ids" } else { "runs on values" }, quick.as_ref().map(|q| format!(", {} conditions tested first", q.steps.len())).unwrap_or_default());
        }
        let run: AE = if clear.is_empty() {
            body
        } else {
            Box::new(move |cx, k| {
                run_pre(&clear, cx);
                body(cx, k)
            })
        };
        actions.push(Some(ActPlan { run, frame: StateData::blank(c.nslots.max(1)), use_: Usage::default(), skel, quick, quick_use: QuickUse::default() }));
    }
    let with_cache = cache_on;
    // (invariants and constraints are not cached)
    let mut pred = |p: &crate::model::Pred, held: &[usize]| {
        let mut seen = HashSet::new();
        let mut c = Comp::new(false, plan_id);
        c.held = held.to_vec();
        c.reaches = reaches.clone();
        plan_id += 1;
        let root = if impure(p.e, &mut seen) || level_of(p.e) > 1 { None } else { root_scope(&p.ctx, &mut c, &mut seen) };
        let (root, clear) = root?;
        let run = with_clear(clear, c.expr(p.e, &root));
        Some(PredPlan { run, frame: StateData::blank(c.nslots.max(1)), use_: Usage::default() })
    };
    // An invariant is evaluated in a state only when those before it hold there
    // (`Checker::broken_invariant`). So where a later one refers to an earlier one, as
    // `Inv == TypeOK /\ ...` does after TypeOK, its plan takes that one for true instead of evaluating
    // it again. (A plan has no operator with an effect, and the tree-walker evaluates everything.)
    let mut held = vec![];
    let mut invariants = vec![];
    for p in &model.invariants {
        invariants.push(pred(p, &held));
        held.extend(named_def(p));
    }
    // (a constraint is evaluated in every generated state: no invariant is known to hold there)
    let constraints = model.constraints.iter().map(|p| pred(p, &[])).collect();
    // The parts of the initial predicate that the enumeration may meet once every variable has a value
    // and evaluates then as a predicate (`Checker::each_init`): the predicates, the conjuncts of a
    // conjunction and the bodies of definitions without parameters, in no context.
    let mut inits: Vec<(usize, PredPlan)> = vec![];
    fn parts(e: N, out: &mut Vec<N>) {
        if out.len() > 64 || out.iter().any(|x| std::ptr::eq(*x, e)) {
            return;
        }
        out.push(e);
        match &e.e {
            E::Op(K::And, a) => a.iter().for_each(|x| parts(x, out)),
            E::App { args, r, .. } if args.is_empty() => {
                if let Some(b) = init_body(r.get()) {
                    parts(b, out);
                }
            }
            _ => {}
        }
    }
    let mut nodes = vec![];
    for p in model.inits.iter().filter(|p| p.ctx.is_none()) {
        parts(p.e, &mut nodes);
    }
    for e in nodes {
        if let Some(plan) = pred(&crate::model::Pred { name: String::new(), e, ctx: None }, &[]) {
            inits.push((e as *const Node as usize, plan));
        }
    }
    // (every plan is compiled by now: a `FnMemo` is made only while compiling)
    let fn_memo = FN_MEMOS.with(|m| m.get()) != memos0;
    Plans {
        actions,
        invariants,
        constraints,
        fn_memo,
        inits: Rc::new(InitPlans { fn_memo, list: inits, n: Counters::default(), blank: StateData::blank(model.vars.len()), rec_on: Cell::new(false), rec: RefCell::new(Rec::default()), meas: Meas::new() }),
        n: Counters::default(),
        blank: StateData::blank(model.vars.len()),
        cache: if with_cache { Some(RefCell::new(Table::new(cache_budget()))) } else { None },
        rec_on: Cell::new(false),
        rec: RefCell::new(Rec::default()),
        units,
        cache_always: matches!(std::env::var("EVERYSTATE_STEP_CACHE").as_deref(), Ok("always")),
        meas: Meas::new(),
    }
}

/// The value of predicate plan `p` run in `cx`, counted in `n`; None for the tree-walker to decide.
fn pred_value(p: &PredPlan, cx: &Cx, n: &Counters) -> Option<bool> {
    let f0 = n.fallbacks.get();
    let r = (p.run)(cx);
    p.use_.note(n.fallbacks.get() - f0);
    match r {
        Ok(Value::Bool(b)) => {
            n.compiled.set(n.compiled.get() + 1);
            Some(b)
        }
        _ => {
            n.redone.set(n.redone.get() + 1);
            None
        }
    }
}

impl InitPlans {
    /// The value of `e`, a part of the initial predicate in no context, in the complete state `s`; None
    /// for the tree-walker to decide (no plan for it, or the plan failed).
    pub fn run_init(&self, ev: &Evaluator, e: N, s: &StateData, nv: usize) -> Option<bool> {
        let key = e as *const Node as usize;
        let p = &self.list.iter().find(|(k, _)| *k == key)?.1;
        if p.use_.off.get() {
            return None;
        }
        let _run = self.fn_memo.then(|| ev.plan_scope());
        let cx = Cx { ev, f: &p.frame, cur: s, nxt: &self.blank, nv: nv as i64, fallbacks: &self.n.fallbacks, cache: None, rec_on: &self.rec_on, rec: &self.rec, cache_always: false, meas: &self.meas, cur_ids: &[], out: None, vals: None, fpx: None, call: None };
        pred_value(p, &cx, &self.n)
    }
    /// Whether some part of the initial predicate has a plan.
    pub fn has_inits(&self) -> bool {
        !self.list.is_empty()
    }
}

impl Plans {
    /// Runs the compiled form of action `ai` (the evaluator's current and next state are set as for
    /// `enumerate`). None: the action is not compiled. Some(Err): the attempt failed and must be redone
    /// by the tree-walker after discarding what it produced.
    #[allow(clippy::too_many_arguments)]
    pub fn run_action(&self, ev: &Evaluator, ai: usize, cur: &StateData, cur_ids: &[crate::hashcons::Id], nxt: &StateData, nv: usize, out: Option<&RefCell<sc_::Rows>>, fpx: Option<&FpCtx>, k: &mut dyn FnMut() -> R<()>) -> Option<R<()>> {
        let p = match &self.actions[ai] {
            Some(p) if !p.use_.off.get() => p,
            _ => {
                self.n.uncompiled.set(self.n.uncompiled.get() + 1);
                return None;
            }
        };
        let cx = Cx { ev, f: &p.frame, cur, nxt, nv: nv as i64, fallbacks: &self.n.fallbacks, cache: self.cache.as_ref(), rec_on: &self.rec_on, rec: &self.rec, cache_always: self.cache_always, meas: &self.meas, cur_ids, out, vals: None, fpx, call: None };
        let f0 = self.n.fallbacks.get();
        let r = (p.run)(&cx, k);
        self.rec_on.set(false);
        p.use_.note(self.n.fallbacks.get() - f0);
        if r.is_err() {
            self.n.redone.set(self.n.redone.get() + 1);
        } else {
            self.n.compiled.set(self.n.compiled.get() + 1);
        }
        Some(r)
    }
    /// The row of a successor noted as a recipe (`cached_rows`): the parent's, `cur`, with its changes
    /// made; `verify` (EVERYSTATE_VERIFY_DELTAS) checks that it has the fingerprint `fp` it was noted
    /// with. False when a change cannot be applied after all (the caller then expands the parent again
    /// without recipes).
    pub fn build_recipe(&self, ev: &Evaluator, r: &sc_::Recipe, cur: &[crate::hashcons::Id], nv: usize, row: &mut Vec<crate::hashcons::Id>) -> bool {
        let Some(t) = &self.cache else { return false };
        let t = t.borrow();
        let _run = self.fn_memo.then(|| ev.plan_scope());
        let cx = Cx { ev, f: &self.blank, cur: &self.blank, nxt: &self.blank, nv: nv as i64, fallbacks: &self.n.fallbacks, cache: None, rec_on: &self.rec_on, rec: &self.rec, cache_always: self.cache_always, meas: &self.meas, cur_ids: cur, out: None, vals: None, fpx: None, call: None };
        row.clear();
        row.extend_from_slice(&cur[..nv]);
        build_puts(&t, &cx, cur, r.puts(), r.n, row).is_some()
    }
    /// Action `ai` gives no successor in the state `cur`, which has its values: one of the conditions
    /// it starts with (`Quick`) is false there. It then counts as evaluated by its plan, which would
    /// have found the same and nothing else. False: the plan is to be run.
    #[inline]
    pub fn disabled(&self, ev: &Evaluator, ai: usize, cur: &StateData) -> bool {
        let Some(p) = &self.actions[ai] else { return false };
        let Some(q) = p.quick.as_ref().filter(|_| !p.use_.off.get()) else { return false };
        let skip = p.quick_use.skip.get();
        if skip > 0 {
            p.quick_use.skip.set(skip - 1);
            return false;
        }
        let off = cur.with(|vs| q.disabled(ev, vs));
        p.quick_use.note(off);
        if off {
            self.n.compiled.set(self.n.compiled.get() + 1);
        }
        off
    }
    /// Whether action `ai` can run on ids (`run_skel`).
    pub fn has_skel(&self, ai: usize) -> bool {
        self.cache.is_some() && matches!(&self.actions[ai], Some(p) if p.skel.is_some() && !p.use_.off.get())
    }
    /// Runs action `ai` on the ids of the current state (its skeleton, RFD0002): successors go to `out`.
    /// `cur` gets the state's values only when `vals` is called, which happens when something has to be
    /// evaluated on values. None: the action has no skeleton. Some(Err): as for `run_action`.
    #[allow(clippy::too_many_arguments)]
    pub fn run_skel(&self, ev: &Evaluator, ai: usize, cur: &StateData, cur_ids: &[crate::hashcons::Id], nxt: &StateData, nv: usize, out: &RefCell<sc_::Rows>, fpx: Option<&FpCtx>, vals: &dyn Fn(), k: &mut dyn FnMut() -> R<()>) -> Option<R<()>> {
        let p = match &self.actions[ai] {
            Some(p) if !p.use_.off.get() => p,
            _ => return None,
        };
        let sk = p.skel.as_ref()?;
        if self.cache.is_none() || cur_ids.len() < nv {
            return None;
        }
        let cx = Cx { ev, f: &p.frame, cur, nxt, nv: nv as i64, fallbacks: &self.n.fallbacks, cache: self.cache.as_ref(), rec_on: &self.rec_on, rec: &self.rec, cache_always: self.cache_always, meas: &self.meas, cur_ids, out: Some(out), vals: Some(vals), fpx, call: None };
        let f0 = self.n.fallbacks.get();
        let mut path = Path::new();
        let mut bids = SmallIds::new();
        let r = skel_run(sk, &cx, &mut path, &mut bids, k);
        self.rec_on.set(false);
        p.use_.note(self.n.fallbacks.get() - f0);
        if r.is_err() {
            self.n.redone.set(self.n.redone.get() + 1);
        } else {
            self.n.compiled.set(self.n.compiled.get() + 1);
        }
        Some(r)
    }
    /// The value of invariant `i` in `s` (the evaluator's current state), or None for the tree-walker to decide.
    pub fn run_invariant(&self, ev: &Evaluator, i: usize, s: &StateData, nv: usize) -> Option<bool> {
        self.run_pred(&self.invariants[i], ev, s, nv)
    }
    /// The same for constraint `i`.
    pub fn run_constraint(&self, ev: &Evaluator, i: usize, s: &StateData, nv: usize) -> Option<bool> {
        self.run_pred(&self.constraints[i], ev, s, nv)
    }
    fn run_pred(&self, p: &Option<PredPlan>, ev: &Evaluator, s: &StateData, nv: usize) -> Option<bool> {
        let p = match p {
            Some(p) if !p.use_.off.get() => p,
            _ => {
                self.n.uncompiled.set(self.n.uncompiled.get() + 1);
                return None;
            }
        };
        self.run_pred_on(p, ev, s, nv)
    }
    fn run_pred_on(&self, p: &PredPlan, ev: &Evaluator, s: &StateData, nv: usize) -> Option<bool> {
        if self.fn_memo {
            return self.run_pred_scoped(p, ev, s, nv);
        }
        self.run_pred_in(p, ev, s, nv)
    }
    #[cold]
    #[inline(never)]
    fn run_pred_scoped(&self, p: &PredPlan, ev: &Evaluator, s: &StateData, nv: usize) -> Option<bool> {
        let _run = ev.plan_scope();
        self.run_pred_in(p, ev, s, nv)
    }
    #[inline(always)]
    fn run_pred_in(&self, p: &PredPlan, ev: &Evaluator, s: &StateData, nv: usize) -> Option<bool> {
        let cx = Cx { ev, f: &p.frame, cur: s, nxt: &self.blank, nv: nv as i64, fallbacks: &self.n.fallbacks, cache: None, rec_on: &self.rec_on, rec: &self.rec, cache_always: self.cache_always, meas: &self.meas, cur_ids: &[], out: None, vals: None, fpx: None, call: None };
        pred_value(p, &cx, &self.n)
    }
    /// Some function of the state keeps its values for a run (`FnMemo`): a caller that runs actions
    /// (`run_action`, `run_skel`) gives each state they run in a number of its own (`Evaluator::plan_scope`).
    #[inline]
    pub fn fn_memo(&self) -> bool {
        self.fn_memo
    }
    /// Whether the step cache is on (it needs the ids of the current state).
    #[inline]
    pub fn caching(&self) -> bool {
        self.cache.is_some()
    }
    /// The step cache is on and some unit uses it at the moment (the others were measured as not paying).
    pub fn caching_now(&self) -> bool {
        self.cache.is_some() && self.units.iter().any(|u| !u.off.get())
    }
    /// What the measurements of the units concluded so far, for `adopt` by the plans of another thread.
    pub fn verdicts(&self) -> Vec<Verdict> {
        self.units
            .iter()
            .map(|u| Verdict {
                loc: u.loc,
                kind: match u.phase.get() {
                    PH_ON => VerdictKind::Pays,
                    PH_OFF => VerdictKind::DoesNotPay { penalty: u.penalty.get(), skip: u.skip.get() },
                    _ => VerdictKind::Unknown,
                },
            })
            .collect()
    }
    /// Takes the verdicts of the plans of the same model on another thread (`verdicts`) for the units
    /// that are still warming up here: a worker of the parallel search need not measure again what the
    /// sequential search measured before it. (They decide how fast, not what: an entry gives the
    /// successors the evaluation would.)
    pub fn adopt(&self, vs: &[Verdict]) {
        if vs.len() != self.units.len() {
            return;
        }
        for (u, v) in self.units.iter().zip(vs) {
            if u.phase.get() != PH_WARM || v.loc != u.loc {
                continue;
            }
            match v.kind {
                VerdictKind::Pays => {
                    u.mark.set(u.hits.get());
                    u.mark_l.set(u.lookups.get());
                    u.off.set(false);
                    u.enter(PH_ON);
                }
                VerdictKind::DoesNotPay { penalty, skip } => {
                    u.penalty.set(penalty);
                    u.skip.set(skip);
                    u.off.set(true);
                    u.enter(PH_OFF);
                }
                VerdictKind::Unknown => {}
            }
        }
    }
    /// Whether the values this thread interns are of use to the step cache only: the search runs on
    /// values and lets its states go, so a state that is interned is kept by the table of `hashcons`
    /// and by nothing else. A trial then counts that memory (`use_cache_slow`).
    pub fn spare(&self, on: bool) {
        self.meas.spare.set(on);
    }
    /// To be called before each state is expanded (the step cache measures the time between such calls).
    #[inline]
    pub fn tick(&self) {
        self.meas.tick();
    }
    pub fn report(&self) -> String {
        let (c, i) = (&self.n, &self.inits.n);
        let mut cache = String::new();
        if let Some(t) = &self.cache {
            let t = t.borrow();
            let off = self.units.iter().filter(|u| u.off.get()).count();
            let m: [u64; 4] = std::array::from_fn(|i| t.memo[i].get());
            cache = format!(
                "step cache: budget {:.1} MB, in use {:.1} MB (peak {:.1} MB); {} units, {} measured as not paying; {} lookups, {} hits ({:.2}%), {} stored, {} replaced, {} not stored for size, {} evaluations not cacheable; changes applied {} times, {} computed; locations looked up {} times, {} computed\n",
                t.budget as f64 / 1048576.0,
                t.used as f64 / 1048576.0,
                t.peak as f64 / 1048576.0,
                self.units.len(),
                off,
                self.units.iter().map(|u| u.lookups.get()).sum::<u64>(),
                self.units.iter().map(|u| u.hits.get()).sum::<u64>(),
                100.0 * self.units.iter().map(|u| u.hits.get()).sum::<u64>() as f64 / self.units.iter().map(|u| u.lookups.get()).sum::<u64>().max(1) as f64,
                t.n.stored,
                t.n.replaced,
                t.n.too_big,
                t.n.uncacheable,
                m[0],
                m[1],
                m[2],
                m[3]
            );
            if eval_debug() {
                for u in &self.units {
                    cache += &format!(
                        "  unit at line {} col {}: {} lookups, {} hits{}; last verdict on {:.0} ns per state without against {:.0} ns with the cache ({} states)\n",
                        u.loc[0],
                        u.loc[1],
                        u.lookups.get(),
                        u.hits.get(),
                        if u.off.get() { " (does not pay)" } else { "" },
                        u.last.get().0,
                        u.last.get().1,
                        u.trials.get()
                    );
                }
            }
        }
        cache + &format!(
            "compiled evaluator: {} of {} actions and {} of {} invariants compiled; evaluations: {} compiled, {} by the tree-walker (not compiled), {} redone by the tree-walker after a failed attempt; {} fallback expressions evaluated inside compiled code\n",
            self.actions.iter().filter(|a| a.is_some()).count(),
            self.actions.len(),
            self.invariants.iter().filter(|a| a.is_some()).count(),
            self.invariants.len(),
            c.compiled.get() + i.compiled.get(),
            c.uncompiled.get(),
            c.redone.get() + i.redone.get(),
            c.fallbacks.get() + i.fallbacks.get()
        )
    }
}
