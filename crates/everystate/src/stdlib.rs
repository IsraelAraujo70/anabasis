//! Native implementations of the TLA+ standard modules (port of stdlib.ts) and of the hot operators
//! of the bundled community modules (subset of community.ts).
use crate::ast::Param;
use crate::eval::{Evaluator, RegKey};
use crate::intern::*;
use crate::modules::*;
use crate::pprint::{pfmt, ppr};
use crate::value::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::rc::Rc;

const ORD: [&str; 5] = ["first", "second", "third", "fourth", "fifth"];
fn fail<T>(msg: String) -> R<T> {
    // (TLC's report of a Java method that failed in another way is a general error)
    if msg.starts_with("Attempted to apply the operator overridden by the Java method") { eval_err(msg) } else { module_err(msg) }
}
fn int(v: &Value, op: &str, i: usize) -> R<i64> {
    match v {
        Value::Int(x) => Ok(*x),
        // (TLC's methods for these take integers: another value fails to be one before the method is
        // entered, which is a general error and not the module's)
        _ if matches!(op, "+" | "-" | "*" | "^" | ".." | "\\div" | "%" | "-.") => eval_err(format!("The {} argument of {} should be an integer, but instead it is:\n{}", ORD[i], op, pfmt(v))),
        _ => fail(format!("The {} argument of {} should be an integer, but instead it is:\n{}", ORD[i], op, pfmt(v))),
    }
}
fn seq<'a>(v: &'a Value, op: &str, i: usize) -> R<&'a Rc<TupleV>> {
    match v {
        Value::Tuple(t) => Ok(t),
        _ => fail(format!("The {} argument of {} should be a sequence, but instead it is:\n{}", ORD[i], op, pfmt(v))),
    }
}
fn set<'a>(v: &'a Value, op: &str, i: usize) -> R<&'a Rc<SetV>> {
    match v {
        Value::Set(s) => Ok(s),
        _ => fail(format!("The {} argument of {} should be a set, but instead it is:\n{}", ORD[i], op, pfmt(v))),
    }
}
fn check_int(n: i64, what: impl FnOnce() -> String) -> R<Value> {
    if n > 2147483647 || n < -2147483648 {
        return fail(format!("Overflow when computing {}", what()));
    }
    Ok(Value::Int(n))
}
fn arg_err<T>(i: usize, op: &str, what: &str, v: &Value) -> R<T> {
    fail(format!("The {} argument of {} should be a {}, but instead it is:\n{}", ORD[i], op, what, pfmt(v)))
}
fn one_arg_err<T>(op: &str, what: &str, v: &Value) -> R<T> {
    fail(format!("The argument of {} should be a {}, but instead it is:\n{}", op, what, pfmt(v)))
}
fn tuple_of(v: Vec<Value>) -> Value {
    if v.is_empty() { empty_tuple() } else { Value::Tuple(TupleV::rc(v)) }
}
fn string(id: StrId) -> Rc<str> {
    str_of(id)
}
fn mk_str(s: &str) -> Value {
    Value::Str(str_id(s))
}
fn unlazy(ev: &Evaluator, v: &Value) -> R<Value> {
    match v {
        Value::LazyFcn(f) => f.force(ev),
        v => Ok(v.clone()),
    }
}

struct MB {
    info: ModuleInfo,
    name: Name,
}
impl MB {
    fn new(nm: &str, exts: &[&Rc<ModuleInfo>]) -> MB {
        let name = name(nm);
        let mut info = ModuleInfo { name: Some(name), ..Default::default() };
        for e in exts {
            for (k, v) in &e.exports.items {
                info.syms.set(*k, *v);
                info.exports.set(*k, *v);
            }
        }
        MB { info, name }
    }
    fn add(&mut self, n: &str, arity: usize, bi: Builtin) {
        let mut bi = bi;
        if arity == 2 && matches!(&*self.name.to_string(), "Naturals" | "Integers" | "Reals") {
            bi.arith = match n {
                "+" => 1,
                "-" => 2,
                "<" => 3,
                ">" => 4,
                "<=" => 5,
                ">=" => 6,
                _ => 0,
            };
        }
        let params: Vec<Param> = (0..arity).map(|i| Param { name: name(&format!("p{}", i)), arity: if bi.ops & (1 << i) != 0 { 1 } else { 0 } }).collect();
        let def = Def::new(name(n), params, None, self.name, [0; 4]);
        def.builtin.set(Some(leak(bi)));
        let def = leak(def);
        self.info.syms.set(def.name, Sym::Def(def));
        self.info.exports.set(def.name, Sym::Def(def));
        self.info.own_defs.push(def);
    }
    fn op(&mut self, n: &str, arity: usize, f: NativeFn) {
        self.add(n, arity, Builtin { f: BFn::Native(f), ops: 0, lazy: false, raw: false, arith: 0 });
    }
    fn op_ops(&mut self, n: &str, arity: usize, ops: u32, f: NativeFn) {
        self.add(n, arity, Builtin { f: BFn::Native(f), ops, lazy: false, raw: false, arith: 0 });
    }
    fn op_lazy(&mut self, n: &str, arity: usize, f: NativeFn) {
        self.add(n, arity, Builtin { f: BFn::Native(f), ops: 0, lazy: true, raw: false, arith: 0 });
    }
    fn op_raw(&mut self, n: &str, arity: usize, f: NativeFn) {
        self.add(n, arity, Builtin { f: BFn::Native(f), ops: 0, lazy: true, raw: true, arith: 0 });
    }
    fn val(&mut self, n: &str, v: Value) {
        self.add(n, 0, Builtin { f: BFn::Const(v), ops: 0, lazy: false, raw: false, arith: 0 });
    }
    fn done(self) -> Rc<ModuleInfo> {
        Rc::new(self.info)
    }
}

fn inf(k: Inf) -> Value {
    Value::Set(Rc::new(SetV::new(SetK::Inf(k))))
}

pub fn global_defs() -> OrdMap {
    let mut g = MB::new("<builtin>", &[]);
    g.val("BOOLEAN", SetV::of(vec![Value::Bool(false), Value::Bool(true)]));
    g.val("STRING", inf(Inf::String));
    g.info.syms
}

fn print(s: &str) {
    crate::intern::note_effect();
    crate::eval::ev().host.borrow().print(&format!("{}\n", s));
}
/// Interns record field names in the order V8's insertion sort first compares them inside makeRecord
/// (second name, first name, then the rest), so that fresh names get the same relative string order.
pub fn js_names(names: &[&str]) -> Vec<StrId> {
    if names.len() > 1 {
        str_id(names[1]);
    }
    names.iter().map(|n| str_id(n)).collect()
}

/// TLC's CounterExample value: the graph with these states, each <<position, state>>, and these steps,
/// each <<state, action, state>>. (TLC meets the name `state` before `action`, in a module it always
/// loads, so the fields are in that order unless the specification names them the other way round.)
pub fn counterexample(states: Vec<Value>, actions: Vec<Value>) -> R<Value> {
    let names = [str_id("state"), str_id("action")];
    Ok(make_record(&names, vec![mk_set(states)?, mk_set(actions)?]))
}

fn bag_pairs<'a>(b: &'a Value, op: &str) -> R<(std::borrow::Cow<'a, [Value]>, &'a [Value])> {
    if !is_fcn(b) {
        return fail(format!("Attempted to apply {} to the non-bag value:\n{}", op, pfmt(b)));
    }
    Ok((domain_elems(b)?, fcn_values(b)?))
}
fn bag_n(v: &Value) -> i64 {
    match v {
        Value::Int(i) => *i,
        _ => 0,
    }
}
/// The count of an element where TLC reads it as an integer; `bag_n` is the lenient read `(-)` keeps.
fn bag_count(v: &Value) -> Option<i64> {
    match v {
        Value::Int(i) => Some(*i),
        _ => None,
    }
}
/// TLC casts the two counts it adds to integers (Bags.BagUnion, BagOfAll): another value ends its Java
/// method with a ClassCastException, which is a general error. The last line is ours.
fn bag_sum(x: &Value, y: &Value, method: &str) -> R<Value> {
    match (bag_count(x), bag_count(y)) {
        (Some(a), Some(b)) => Ok(Value::Int(bag_add(a, b)?)),
        (a, _) => fail(format!(
            "Attempted to apply the operator overridden by the Java method\npublic static tlc2.value.impl.Value tlc2.module.Bags.{},\nbut it produced the following error:\nThe number of copies of an element is not an integer:\n{}",
            method,
            pfmt(if a.is_none() { x } else { y })
        )),
    }
}
fn possible_counts(ev: &Evaluator) -> Value {
    worker_impure("the _POSSIBLE counters");
    ev.registers.borrow().get(&RegKey::Str(str_id("s:_possible"))).cloned().unwrap_or_else(empty_tuple)
}
fn bag_add(x: i64, y: i64) -> R<i64> {
    let r = x + y;
    if r > 2147483647 || r < -2147483648 {
        return fail(format!("Overflow when computing {}+{}", x, y));
    }
    Ok(r)
}
/// The error of a value's method that TLC raises with Assert.fail (`count_msg`), as the Java method of
/// a module's operator that met it reports it (MethodValue.apply); any other error as it is.
fn java_wrapped<T>(r: R<T>, method: &str) -> R<T> {
    r.or_else(|e| match count_msg(&e) {
        Some(m) => fail(format!("Attempted to apply the operator overridden by the Java method\n{},\nbut it produced the following error:\n{}", method, m)),
        None => Err(e),
    })
}
/// A set known to be empty without enumerating it (components are asked in order, like TLC).
fn known_empty(x: &SetV) -> R<bool> {
    Ok(match &x.k {
        SetK::Cross(ss) | SetK::RecSet(_, ss) => {
            for s in ss {
                if known_empty(s)? {
                    return Ok(true);
                }
            }
            false
        }
        SetK::FcnSet(d, r) => known_empty(r)? && !known_empty(d)?,
        SetK::Interval(lo, hi) => hi < lo,
        SetK::Enum(e) => e.is_empty(),
        SetK::Inf(_) => false,
        _ => x.enumerable() && x.size()? == 0,
    })
}
/// A uniformly drawn element of a non-empty finite set, without enumerating products and function sets.
fn random_elem(ev: &Evaluator, x: &SetV) -> R<Value> {
    let rnd = |n: i64| -> i64 { ((ev.random() * n as f64) as i64).min(n - 1) };
    Ok(match &x.k {
        SetK::Interval(lo, hi) => Value::Int(lo + rnd(hi - lo + 1)),
        SetK::Cross(ss) => {
            let mut t = vec![];
            for c in ss {
                t.push(random_elem(ev, c)?);
            }
            Value::Tuple(TupleV::rc(t))
        }
        SetK::RecSet(names, ss) => {
            let mut t = vec![];
            for c in ss {
                t.push(random_elem(ev, c)?);
            }
            Value::Record(Rc::new(RecordV::new(names.clone(), t)))
        }
        SetK::FcnSet(d, r) => {
            let de = d.elems()?;
            let mut t = vec![];
            for _ in de {
                t.push(random_elem(ev, r)?);
            }
            make_fcn(de, t)
        }
        _ => {
            let e = x.elems()?;
            e[rnd(e.len() as i64) as usize].clone()
        }
    })
}
fn finite_set<'a>(v: &'a Value, op: &str, i: usize, what: &str) -> R<&'a Rc<SetV>> {
    if let Value::Set(s) = v {
        if known_empty(s)? || s.enumerable() {
            return Ok(s);
        }
    }
    fail(format!("The {} argument of {} should be a {}, but instead it is:\n{}", ORD[i], op, what, pfmt(v)))
}
fn card_of(x: &SetV) -> R<i64> {
    if known_empty(x)? { Ok(0) } else { x.size() }
}
fn random_subset(ev: &Evaluator, k: i64, x: &SetV) -> R<Value> {
    let n = card_of(x)?;
    if n == 0 {
        return mk_set(vec![]);
    }
    if k >= n {
        return mk_set(x.elems()?.to_vec());
    }
    if n <= 4 * k || n <= 64 {
        let mut e = x.elems()?.to_vec();
        for i in (1..e.len()).rev() {
            let j = ((ev.random() * (i + 1) as f64) as usize).min(i);
            e.swap(i, j);
        }
        e.truncate(k as usize);
        return mk_set(e);
    }
    let mut out: Vec<Value> = vec![];
    while (out.len() as i64) < k {
        for _ in out.len() as i64..k {
            out.push(random_elem(ev, x)?);
        }
        out = sort_dedup(out)?;
    }
    Ok(SetV::of(out))
}
fn random_set_of_subsets(ev: &Evaluator, picks: i64, p: f64, x: &SetV) -> R<Value> {
    let e = x.elems()?;
    let mut out = vec![];
    for _ in 0..picks {
        out.push(SetV::of(e.iter().filter(|_| ev.random() < p).cloned().collect()));
    }
    mk_set(out)
}
fn too_many_picks(picks: i64, n: i64, op: &str) -> R<()> {
    let bits = 64 - (picks.max(0) as u64).leading_zeros() as i64;
    if bits > n && (n >= 62 || picks > (1i64 << n)) {
        return fail(format!("The first argument of {} should be a nonnegative integer that is smaller than the subset's size of 2^{}, but instead it is:\n{}", op, n, picks));
    }
    Ok(())
}
/// `a (+) b` (plus) or `a (-) b` by one merge of the two sorted domains. None when a comparison or an
/// addition fails: the caller then takes the general path, which reports the error as it always did.
fn bag_merge(d0: &[Value], v0: &[Value], d1: &[Value], v1: &[Value], plus: bool) -> Option<Value> {
    let mut dom: Vec<Value> = Vec::with_capacity(d0.len() + if plus { d1.len() } else { 0 });
    let mut vals: Vec<Value> = Vec::with_capacity(dom.capacity());
    let (mut i, mut j) = (0, 0);
    if (d1.len() <= 2 || d1.len() * 4 <= d0.len()) && !d0.is_empty() && v0.iter().all(|v| matches!(v, Value::Int(n) if *n > 0)) {
        // A few elements against a proper bag (the usual `net (+) one` / `net (-) one`): find each by
        // binary search and copy the stretches between them as they are.
        for j in 0..d1.len() {
            let (mut lo, mut hi) = (i, d0.len());
            let mut found = false;
            while lo < hi {
                let mid = (lo + hi) / 2;
                let c = match scalar_cmp(&d0[mid], &d1[j]) {
                    Some(c) => c,
                    None => compare_composite(&d0[mid], &d1[j]).ok()?,
                };
                match c {
                    Ordering::Less => lo = mid + 1,
                    Ordering::Greater => hi = mid,
                    Ordering::Equal => {
                        lo = mid;
                        found = true;
                        break;
                    }
                }
            }
            dom.extend_from_slice(&d0[i..lo]);
            vals.extend_from_slice(&v0[i..lo]);
            i = lo;
            let n1 = bag_n(&v1[j]);
            let n = if found {
                i += 1;
                if plus {
                    bag_add(bag_n(&v0[lo]), n1).ok()?
                } else {
                    bag_n(&v0[lo]) - n1
                }
            } else if plus {
                n1
            } else {
                0
            };
            if n > 0 {
                dom.push(if found { d0[lo].clone() } else { d1[j].clone() });
                vals.push(Value::Int(n));
            }
        }
        dom.extend_from_slice(&d0[i..]);
        vals.extend_from_slice(&v0[i..]);
        return Some(make_fcn_owned(dom, vals));
    }
    let mut put = |d: &Value, n: i64, same: Option<&Value>| {
        if n > 0 {
            dom.push(d.clone());
            vals.push(match same {
                Some(v) => v.clone(),
                None => Value::Int(n),
            });
        }
    };
    while i < d0.len() && j < d1.len() {
        let c = match scalar_cmp(&d0[i], &d1[j]) {
            Some(c) => c,
            None => compare_composite(&d0[i], &d1[j]).ok()?,
        };
        match c {
            Ordering::Less => {
                put(&d0[i], bag_n(&v0[i]), Some(&v0[i]));
                i += 1;
            }
            Ordering::Greater => {
                if plus {
                    put(&d1[j], bag_n(&v1[j]), Some(&v1[j]));
                }
                j += 1;
            }
            Ordering::Equal => {
                let n = if plus { bag_add(bag_n(&v0[i]), bag_n(&v1[j])).ok()? } else { bag_n(&v0[i]) - bag_n(&v1[j]) };
                put(&d0[i], n, None);
                i += 1;
                j += 1;
            }
        }
    }
    while i < d0.len() {
        put(&d0[i], bag_n(&v0[i]), Some(&v0[i]));
        i += 1;
    }
    while plus && j < d1.len() {
        put(&d1[j], bag_n(&v1[j]), Some(&v1[j]));
        j += 1;
    }
    Some(make_fcn_owned(dom, vals))
}
/// `b (+) SetToBag({e})` (plus) or `b (-) SetToBag({e})` for a proper bag `b`; None for the general code
/// to decide (not a bag of positive counts, a failing comparison, an overflow).
pub(crate) fn bag_one(b: &Value, e: &Value, plus: bool) -> Option<Value> {
    if !is_fcn(b) {
        return None;
    }
    let d0 = domain_elems(b).ok()?;
    let v0 = fcn_values(b).ok()?;
    if !v0.iter().all(|v| matches!(v, Value::Int(n) if *n > 0)) {
        return None;
    }
    let (mut lo, mut hi) = (0, d0.len());
    let mut found = false;
    while lo < hi {
        let mid = (lo + hi) / 2;
        let c = match scalar_cmp(&d0[mid], e) {
            Some(c) => c,
            None => compare_composite(&d0[mid], e).ok()?,
        };
        match c {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => {
                lo = mid;
                found = true;
                break;
            }
        }
    }
    if !found {
        if !plus {
            return Some(b.clone());
        }
        let mut dom = Vec::with_capacity(d0.len() + 1);
        let mut vals = Vec::with_capacity(d0.len() + 1);
        dom.extend_from_slice(&d0[..lo]);
        dom.push(e.clone());
        dom.extend_from_slice(&d0[lo..]);
        vals.extend_from_slice(&v0[..lo]);
        vals.push(Value::Int(1));
        vals.extend_from_slice(&v0[lo..]);
        return Some(make_fcn_owned(dom, vals));
    }
    let n = if plus { bag_add(bag_n(&v0[lo]), 1).ok()? } else { bag_n(&v0[lo]) - 1 };
    if n > 0 {
        if let Value::Fcn(f) = b {
            // the same elements with another count: the domain is shared
            let mut vals = f.vals.clone();
            vals[lo] = Value::Int(n);
            return Some(Value::Fcn(Rc::new(FcnV::new(f.dom.clone(), vals))));
        }
        let mut vals = v0.to_vec();
        vals[lo] = Value::Int(n);
        return Some(make_fcn_owned(d0.into_owned(), vals));
    }
    let mut dom = Vec::with_capacity(d0.len() - 1);
    let mut vals = Vec::with_capacity(d0.len() - 1);
    dom.extend_from_slice(&d0[..lo]);
    dom.extend_from_slice(&d0[lo + 1..]);
    vals.extend_from_slice(&v0[..lo]);
    vals.extend_from_slice(&v0[lo + 1..]);
    Some(make_fcn_owned(dom, vals))
}
fn mk_bag(m: Vec<(Value, i64)>) -> R<Value> {
    make_fcn_from_pairs(m.into_iter().filter(|p| p.1 > 0).map(|(d, n)| (d, Value::Int(n))).collect())
}

fn reg_key(v: &Value, op: &str) -> R<RegKey> {
    Ok(RegKey::Int(int(v, op, 0)?))
}

pub fn build_stdlib() -> HashMap<Name, Rc<ModuleInfo>> {
    let mut m = MB::new("Naturals", &[]);
    m.op("+", 2, |_, a| {
        if let (Value::Int(x), Value::Int(y)) = (&a[0], &a[1]) {
            let r = x + y;
            if r <= 2147483647 && r >= -2147483648 {
                return Ok(Value::Int(r));
            }
        }
        check_int(int(&a[0], "+", 0)? + int(&a[1], "+", 1)?, || format!("{}+{}", fmt(&a[0]), fmt(&a[1])))
    });
    m.op("-", 2, |_, a| {
        if let (Value::Int(x), Value::Int(y)) = (&a[0], &a[1]) {
            let r = x - y;
            if r <= 2147483647 && r >= -2147483648 {
                return Ok(Value::Int(r));
            }
        }
        check_int(int(&a[0], "-", 0)? - int(&a[1], "-", 1)?, || format!("{}-{}", fmt(&a[0]), fmt(&a[1])))
    });
    m.op("*", 2, |_, a| check_int(int(&a[0], "*", 0)?.saturating_mul(int(&a[1], "*", 1)?), || format!("{}*{}", fmt(&a[0]), fmt(&a[1]))));
    m.op("^", 2, |_, a| {
        let (b, e) = (int(&a[0], "^", 0)?, int(&a[1], "^", 1)?);
        if e < 0 {
            return fail(format!("The second argument of ^ should be a natural number, but instead it is:\n{}", e));
        }
        if b == 0 && e == 0 {
            return fail("0^0 is undefined.".into());
        }
        let r = b.checked_pow(e.min(u32::MAX as i64) as u32).unwrap_or(i64::MAX);
        check_int(r, || format!("{}^{}", b, e))
    });
    m.op("<", 2, |_, a| Ok(Value::Bool(int(&a[0], "<", 0)? < int(&a[1], "<", 1)?)));
    m.op(">", 2, |_, a| Ok(Value::Bool(int(&a[0], ">", 0)? > int(&a[1], ">", 1)?)));
    m.op("<=", 2, |_, a| Ok(Value::Bool(int(&a[0], "<=", 0)? <= int(&a[1], "<=", 1)?)));
    m.op(">=", 2, |_, a| Ok(Value::Bool(int(&a[0], ">=", 0)? >= int(&a[1], ">=", 1)?)));
    m.op("..", 2, |_, a| Ok(Value::Set(Rc::new(SetV::new(SetK::Interval(int(&a[0], "..", 0)?, int(&a[1], "..", 1)?))))));
    m.op("\\div", 2, |_, a| {
        let (x, y) = (int(&a[0], "\\div", 0)?, int(&a[1], "\\div", 1)?);
        if y == 0 {
            return fail("The second argument of \\div is 0.".into());
        }
        let q = x / y;
        check_int(if x % y != 0 && ((x < 0) != (y < 0)) { q - 1 } else { q }, || format!("{} \\div {}", x, y))
    });
    m.op("%", 2, |_, a| {
        let (x, y) = (int(&a[0], "%", 0)?, int(&a[1], "%", 1)?);
        if y <= 0 {
            return fail(format!("The second argument of % should be a positive number, but instead it is:\n{}", y));
        }
        let r = x % y;
        Ok(Value::Int(if r < 0 { r + y } else { r }))
    });
    m.val("Nat", inf(Inf::Nat));
    let naturals = m.done();

    let mut m = MB::new("Integers", &[&naturals]);
    m.val("Int", inf(Inf::Int));
    m.op("-.", 1, |_, a| check_int(-int(&a[0], "-.", 0)?, || format!("-{}", fmt(&a[0]))));
    let integers = m.done();

    let mut m = MB::new("Reals", &[&integers]);
    m.val("Real", inf(Inf::Real));
    m.op("/", 2, |_, a| {
        let (x, y) = (int(&a[0], "/", 0)?, int(&a[1], "/", 1)?);
        if y == 0 {
            return fail("The second argument of / is 0.".into());
        }
        if x % y != 0 {
            return fail("TLC cannot handle real numbers that are not integers.".into());
        }
        Ok(Value::Int(x / y))
    });
    m.op("Infinity", 0, |_, _| fail("TLC cannot evaluate Infinity.".into()));
    let reals = m.done();

    let mut m = MB::new("Sequences", &[]);
    m.op("Seq", 1, |_, a| Ok(Value::Set(Rc::new(SetV::new(SetK::Seq(set(&a[0], "Seq", 0)?.clone()))))));
    m.op("Len", 1, |_, a| match &a[0] {
        Value::Str(s) => Ok(Value::Int(string(*s).encode_utf16().count() as i64)),
        v => Ok(Value::Int(seq(v, "Len", 0)?.len() as i64)),
    });
    m.op("\\o", 2, |_, a| {
        if let (Value::Str(x), Value::Str(y)) = (&a[0], &a[1]) {
            return Ok(mk_str(&format!("{}{}", string(*x), string(*y))));
        }
        let (x, y) = (seq(&a[0], "\\o", 0)?, seq(&a[1], "\\o", 1)?);
        if x.is_empty() {
            return Ok(a[1].clone());
        }
        if y.is_empty() {
            return Ok(a[0].clone());
        }
        let mut v = Vec::with_capacity(x.len() + y.len());
        v.extend_from_slice(x);
        v.extend_from_slice(y);
        Ok(Value::Tuple(TupleV::rc(v)))
    });
    m.op("Append", 2, |_, a| {
        let s = seq(&a[0], "Append", 0)?;
        let mut v = Vec::with_capacity(s.len() + 1);
        v.extend_from_slice(s);
        v.push(a[1].clone());
        Ok(Value::Tuple(TupleV::rc(v)))
    });
    m.op("Head", 1, |_, a| {
        let s = seq(&a[0], "Head", 0)?;
        if s.is_empty() {
            return fail("Attempted to apply Head to the empty sequence.".into());
        }
        Ok(s[0].clone())
    });
    m.op("Tail", 1, |_, a| {
        // (a string is a sequence of characters for Tail and SubSeq, as in TLC)
        if let Value::Str(s) = &a[0] {
            let st = string(*s);
            let mut rest = st.chars();
            if rest.next().is_none() {
                return fail("Attempted to apply Tail to the empty sequence.".into());
            }
            return Ok(mk_str(rest.as_str()));
        }
        let s = seq(&a[0], "Tail", 0)?;
        if s.is_empty() {
            return fail("Attempted to apply Tail to the empty sequence.".into());
        }
        Ok(Value::Tuple(TupleV::rc(s[1..].to_vec())))
    });
    m.op("SubSeq", 3, |_, a| {
        let chars: Option<Vec<char>> = match &a[0] {
            Value::Str(s) => Some(string(*s).chars().collect()),
            _ => None,
        };
        let len = match &chars {
            Some(c) => c.len(),
            None => seq(&a[0], "SubSeq", 0)?.len(),
        } as i64;
        let (m, n) = (int(&a[1], "SubSeq", 1)?, int(&a[2], "SubSeq", 2)?);
        if m > n {
            return Ok(if chars.is_some() { mk_str("") } else { empty_tuple() });
        }
        // TLC asks the second argument first, then the third: each must be a position of the sequence
        for (i, k) in [(1, m), (2, n)] {
            if k < 1 || k > len {
                return fail(format!("The {} argument of SubSeq must be in the domain of its first argument:\n{}\n, but instead it is\n{}", ORD[i], pfmt(&a[0]), k));
            }
        }
        let (lo, hi) = ((m - 1) as usize, n as usize);
        Ok(match &chars {
            Some(c) => mk_str(&c[lo..hi].iter().collect::<String>()),
            None => Value::Tuple(TupleV::rc(seq(&a[0], "SubSeq", 0)?[lo..hi].to_vec())),
        })
    });
    m.op_ops("SelectSeq", 2, 0b10, |ev, a| {
        let s = seq(&a[0], "SelectSeq", 0)?;
        let mut out = Vec::new();
        for x in s.iter() {
            match ev.apply_op(&a[1], std::slice::from_ref(x))? {
                Value::Bool(true) => out.push(x.clone()),
                Value::Bool(false) => {}
                r => return fail(format!("The second argument of SelectSeq must return a boolean, but it returned:\n{}", pfmt(&r))),
            }
        }
        Ok(Value::Tuple(TupleV::rc(out)))
    });
    let sequences = m.done();

    let mut m = MB::new("FiniteSets", &[]);
    m.op("IsFiniteSet", 1, |_, a| {
        let s = general(set(&a[0], "IsFiniteSet", 0))?;
        Ok(Value::Bool(java_wrapped(s.tlc_finite(), "public static tlc2.value.IBoolValue tlc2.module.FiniteSets.IsFiniteSet(tlc2.value.impl.Value)")?))
    });
    m.op("Cardinality", 1, |_, a| {
        let s = set(&a[0], "Cardinality", 0)?;
        // (TLC counts every set but an overridden value, which its Java method refuses itself)
        if s.overridden() {
            return fail(format!("Attempted to compute cardinality of the value\n{}", ppr(&fmt_set(s))));
        }
        // What TLC cannot count, or cannot keep to count it, is the error of its Java method, in the
        // words of the set that refuses (`SetV::counted`)
        let java = "public static tlc2.value.impl.IntValue tlc2.module.FiniteSets.Cardinality(tlc2.value.impl.Value)";
        let n = java_wrapped(s.counted(), java)?;
        if n > 2147483647 {
            return java_wrapped(count_err(format!("Overflow when computing the number of elements in:\n{}", fmt_set(s))), java);
        }
        Ok(Value::Int(n))
    });
    let finite_sets = m.done();

    let mut m = MB::new("TLC", &[]);
    m.op("Print", 2, |_, a| {
        let java = "public static tlc2.value.impl.Value tlc2.module.TLC.Print(tlc2.value.impl.Value,tlc2.value.impl.Value)";
        print(&format!("{}  {}", ppr(&java_wrapped(fmt_checked(&a[0]), java)?), ppr(&java_wrapped(fmt_checked(&a[1]), java)?)));
        Ok(a[1].clone())
    });
    m.op("PrintT", 1, |_, a| {
        print(&ppr(&java_wrapped(fmt_checked(&a[0]), "public static tlc2.value.impl.Value tlc2.module.TLC.PrintT(tlc2.value.impl.Value)")?));
        Ok(Value::Bool(true))
    });
    m.op("Assert", 2, |_, a| match &a[0] {
        Value::Bool(true) => Ok(Value::Bool(true)),
        Value::Bool(false) => err("assert", format!("The first argument of Assert evaluated to FALSE; the second argument was:\n{}", pfmt(&a[1]))),
        v => fail(format!("The first argument of Assert should be a boolean, but instead it is:\n{}", pfmt(v))),
    });
    m.op("JavaTime", 0, |ev, _| {
        let s = (ev.host.borrow().now_ms() / 1000.0).floor() as i64;
        Ok(Value::Int(s & 0x7fffffff))
    });
    m.op("TLCGet", 1, |ev, a| {
        ev.st_touch.set(ev.st_touch.get() + 1); // never a constant: definitions using it must not be cached
        if let Value::Str(k) = &a[0] {
            let key = string(*k);
            // the registers and the search statistics depend on the order of exploration
            if !(matches!(&*key, "level" | "revision" | "spec") || key.starts_with("-D")) {
                worker_impure("TLCGet");
            }
            // A specification that asks for the configuration (the number of workers, as a rule to
            // assert that there is one) is searched with one worker, which is then what it is told.
            if &*key == "config" {
                crate::intern::set_workers(1);
            }
            if key.starts_with("s:") {
                return match ev.registers.borrow().get(&RegKey::Str(*k)) {
                    Some(v) => Ok(v.clone()),
                    None => eval_err(format!("TLCGet({}) was undefined.", key)),
                };
            }
            if &*key == "all" || &*key == "all:named" {
                let mut pairs = vec![];
                for (k, v) in ev.registers.borrow().iter() {
                    match k {
                        RegKey::Str(s) if &*key == "all:named" => pairs.push((Value::Str(*s), Value::Tuple(TupleV::rc(vec![v.clone()])))),
                        RegKey::Int(i) if &*key == "all" => pairs.push((Value::Int(*i), Value::Tuple(TupleV::rc(vec![v.clone()])))),
                        _ => {}
                    }
                }
                return make_fcn_from_pairs(pairs);
            }
            return match tlc_get(ev, &key) {
                Some(v) => Ok(v),
                None => eval_err(format!("TLCGet({}) is not supported.", fmt(&a[0]))),
            };
        }
        worker_impure("TLCGet");
        match ev.registers.borrow().get(&general(reg_key(&a[0], "TLCGet"))?) {
            Some(v) => Ok(v.clone()),
            None => eval_err(format!("TLCGet({}) was undefined.", fmt(&a[0]))),
        }
    });
    m.op("TLCSet", 2, |ev, a| {
        if worker_impure("TLCSet") {
            return impure_err();
        }
        if let Value::Str(k) = &a[0] {
            let key = string(*k);
            if key.starts_with("s:") {
                ev.registers.borrow_mut().insert(RegKey::Str(*k), a[1].clone());
            } else if &*key == "exit" && matches!(a[1], Value::Bool(true)) && ev.stats.active.get() {
                ev.stats.stop_requested.set(true);
            }
            return Ok(Value::Bool(true));
        }
        ev.registers.borrow_mut().insert(reg_key(&a[0], "TLCSet")?, a[1].clone());
        Ok(Value::Bool(true))
    });
    m.op(":>", 2, |_, a| Ok(make_fcn(std::slice::from_ref(&a[0]), vec![a[1].clone()])));
    m.op("@@", 2, |_, a| {
        if !is_fcn(&a[0]) {
            return fail(format!("The first argument of @@ should be a function, but instead it is:\n{}", pfmt(&a[0])));
        }
        if !is_fcn(&a[1]) {
            return fail(format!("The second argument of @@ should be a function, but instead it is:\n{}", pfmt(&a[1])));
        }
        let (d0, v0, d1, v1) = (domain_elems(&a[0])?, fcn_values(&a[0])?, domain_elems(&a[1])?, fcn_values(&a[1])?);
        if d1.is_empty() {
            return Ok(a[0].clone());
        }
        if d0.is_empty() {
            return Ok(a[1].clone());
        }
        // (the usual `(k :> v) @@ f` over numbers or strings needs no sort: both domains are in order)
        if let Some(f) = make_fcn_merged(&d0, v0, &d1, v1) {
            return Ok(f);
        }
        // first function wins: list its pairs first; make_fcn_from_pairs keeps the first of equal keys (stable sort)
        let mut pairs: Vec<(Value, Value)> = Vec::with_capacity(d0.len() + d1.len());
        for i in 0..d0.len() {
            pairs.push((d0[i].clone(), v0[i].clone()));
        }
        for i in 0..d1.len() {
            pairs.push((d1[i].clone(), v1[i].clone()));
        }
        make_fcn_from_pairs(pairs)
    });
    m.op("Permutations", 1, |_, a| {
        let s = set(&a[0], "Permutations", 0)?.elems()?;
        let mut out = vec![];
        let mut used = vec![false; s.len()];
        let mut cur: Vec<Value> = vec![];
        fn rec(s: &[Value], used: &mut Vec<bool>, cur: &mut Vec<Value>, out: &mut Vec<Value>) {
            if cur.len() == s.len() {
                out.push(make_fcn(s, cur.clone()));
                return;
            }
            for i in 0..s.len() {
                if used[i] {
                    continue;
                }
                used[i] = true;
                cur.push(s[i].clone());
                rec(s, used, cur, out);
                cur.pop();
                used[i] = false;
            }
        }
        rec(s, &mut used, &mut cur, &mut out);
        mk_set(out)
    });
    m.op_ops("SortSeq", 2, 0b10, |ev, a| {
        let mut s = seq(&a[0], "SortSeq", 0)?.to_vec();
        try_sort_by(&mut s, |x, y| {
            if matches!(ev.apply_op(&a[1], &[x.clone(), y.clone()])?, Value::Bool(true)) {
                return Ok(Ordering::Less);
            }
            if matches!(ev.apply_op(&a[1], &[y.clone(), x.clone()])?, Value::Bool(true)) {
                return Ok(Ordering::Greater);
            }
            Ok(Ordering::Equal)
        })?;
        Ok(Value::Tuple(TupleV::rc(s)))
    });
    m.op("RandomElement", 1, |ev, a| {
        let x = set(&a[0], "RandomElement", 0)?;
        // TLC builds the set, and refuses one whose elements it cannot count in 31 bits
        let refused = |what: String| fail(format!("Attempted to apply the operator overridden by the Java method\npublic static tlc2.value.impl.Value tlc2.module.TLC.RandomElement(tlc2.value.impl.Value),\nbut it produced the following error:\n{}", what));
        match &x.k {
            SetK::Interval(lo, hi) => {
                if let Some(why) = x.counted().err().as_deref().and_then(count_msg) {
                    return refused(why.to_string());
                }
                // (TLC takes the integer at the position drawn, IntervalValue.randomElement: the same
                // draw and the same element as below, without the 2^31 - 1 integers in memory)
                if hi >= lo {
                    let n = (hi - lo + 1) as u64;
                    return Ok(Value::Int(lo + ((ev.random() * n as f64) as u64).min(n - 1) as i64));
                }
            }
            SetK::Subset(b) if b.enumerable() => match x.counted() {
                Err(e) if count_msg(&e).is_some() => return refused(count_msg(&e).unwrap().to_string()),
                n => drop(n?),
            },
            SetK::KSubset(k, b) if *k > 0 && b.enumerable() && x.size()? > i32::MAX as i64 => return refused(format!("k={} and n={}", k, b.size()?)),
            _ => {}
        }
        // Of a set of subsets that is walked, the element at the position drawn is made directly: the
        // same draw, and the same element, as from the set built.
        if let Some((b, k)) = x.walked()? {
            let n = x.size()? as u64;
            if n == 0 {
                return eval_err("Attempted to apply RandomElement to the empty set.".into());
            }
            return Ok(SetV::walked_at(b, k, ((ev.random() * n as f64) as u64).min(n - 1)));
        }
        let s = x.elems()?;
        if s.is_empty() {
            return eval_err("Attempted to apply RandomElement to the empty set.".into());
        }
        Ok(s[((ev.random() * s.len() as f64) as usize).min(s.len() - 1)].clone())
    });
    m.val("Any", Value::Set(Rc::new(SetV::new(SetK::Any))));
    m.op("ToString", 1, |_, a| Ok(mk_str(&java_wrapped(fmt_checked(&a[0]), "public static tlc2.value.impl.Value tlc2.module.TLC.ToString(tlc2.value.impl.Value)")?)));
    m.op("TLCEval", 1, |_, a| Ok(a[0].clone()));
    let tlc = m.done();

    let mut m = MB::new("TLCExt", &[]);
    m.op("AssertEq", 2, |_, a| {
        let eq = val_eq(&a[0], &a[1])?;
        if !eq {
            print(&format!("\nAssertion failed:\n{}\n!=\n{}\n", fmt(&a[0]), fmt(&a[1])));
        }
        Ok(Value::Bool(eq))
    });
    m.op_lazy("AssertError", 2, |ev, a| {
        let expected = ev.unthunk(&a[0])?;
        match ev.unthunk(&a[1]) {
            Ok(_) => Ok(Value::Bool(false)),
            Err(e) => match &*e {
                Fail::Tla(t) if matches!(t.kind, "eval" | "count" | "count-coded" | "count-bound" | "deep" | "module" | "assert") => {
                    if let Value::Str(s) = &expected {
                        if *string(*s) == t.msg {
                            return Ok(Value::Bool(true));
                        }
                    }
                    print(&format!("\nAssertion failed:\n{}\n!=\n{}\n", fmt(&expected), fmt(&mk_str(&t.msg))));
                    Ok(Value::Bool(false))
                }
                _ => Err(e),
            },
        }
    });
    m.op("TLCModelValue", 1, |_, a| match &a[0] {
        _ if worker_impure("TLCModelValue") => impure_err(),
        Value::Str(s) => Ok(Value::Model(model_value(&string(*s)))),
        v => Ok(Value::Model(model_value(&fmt(v)))),
    });
    // TLCDefer(expr) evaluates nothing: the simulator runs the last expression deferred for the successor
    // it chooses (simulate.rs), and breadth-first search never runs one, as in TLC
    m.op_lazy("TLCDefer", 1, |ev, a| {
        *ev.deferred.borrow_mut() = Some(a[0].clone());
        Ok(Value::Bool(true))
    });
    m.op("PickSuccessor", 1, |_, _| Ok(Value::Bool(true)));
    m.op("TLCNoOp", 1, |_, a| Ok(a[0].clone()));
    // TLCCache(expr, closure), scoped as TLC scopes it, by the level SANY gives expr (`sany_level`): a
    // constant expr is evaluated once per (occurrence, closure value), any other where it is used
    // (TLC_NOTES 15)
    m.op_raw("TLCCache", 2, |ev, a| {
        worker_impure("TLCCache");
        let t = match &a[0] {
            Value::Thunk(t) => t,
            _ => return ev.unthunk(&a[0]),
        };
        let node = t.e as *const crate::ast::Node as usize;
        let known = ev.tlc_cache_kind.borrow().get(&node).copied();
        let (level, effect) = match known {
            Some(k) => k,
            None => {
                let k = (ev.sany_level(t.e, &t.ctx), crate::compile::may_have_effect(t.e));
                ev.tlc_cache_kind.borrow_mut().insert(node, k);
                k
            }
        };
        match level {
            0 => {}
            1 => {
                // TLC's states in model checking keep no cache: it evaluates the closure, expr, and then
                // expr again as the operator's TLA+ definition, which shows when expr prints or counts.
                // Its simulator keeps one per state; here expr is evaluated once per use there.
                ev.unthunk(&a[1])?;
                if effect && ev.stats.sim.get().is_none() {
                    ev.eval(t.e, &t.ctx)?;
                }
                return ev.unthunk(&a[0]);
            }
            _ => return ev.unthunk(&a[0]),
        }
        let key = (node, fmt(&ev.unthunk(&a[1])?));
        if let Some(v) = ev.tlc_cache.borrow().get(&key) {
            return Ok(v.clone());
        }
        let v = ev.unthunk(&a[0])?;
        ev.tlc_cache.borrow_mut().insert(key, v.clone());
        Ok(v)
    });
    m.op("TLCGetOrDefault", 2, |ev, a| {
        worker_impure("TLCGetOrDefault");
        Ok(ev.registers.borrow().get(&reg_key(&a[0], "TLCGetOrDefault")?).cloned().unwrap_or_else(|| a[1].clone()))
    });
    m.op_ops("TLCGetAndSet", 4, 0b10, |ev, a| {
        let key = reg_key(&a[0], "TLCGetAndSet")?;
        if worker_impure("TLCGetAndSet") {
            return impure_err();
        }
        let old = ev.registers.borrow().get(&key).cloned().unwrap_or_else(|| a[3].clone());
        let nv = ev.apply_op(&a[1], &[old.clone(), a[2].clone()])?;
        ev.registers.borrow_mut().insert(key, nv);
        Ok(old)
    });
    // a 32-bit fingerprint of the value: equal values give equal numbers (not the numbers TLC gives, which
    // depend on its randomly chosen polynomial)
    m.op("TLCFP", 1, |ev, a| {
        let mut h = Hasher::new();
        h.value(&unlazy(ev, &a[0])?)?;
        Ok(Value::Int(h.finish() as i32 as i64))
    });
    // The behaviour that leads to the state: it depends on the order of the search, and is never the
    // same in two states.
    m.op("Trace", 0, |ev, _| {
        if worker_impure("Trace") {
            return impure_err();
        }
        if ev.prime_depth.get() > 0 {
            ev.pr_touch.set(ev.pr_touch.get() + 1);
        } else {
            ev.st_touch.set(ev.st_touch.get() + 1);
        }
        ev.trace()
    });
    // In a postcondition after a violation, the behaviour that violates (liveness.rs); anywhere else
    // the empty graph, as in TLC.
    m.op("CounterExample", 0, |ev, _| {
        ev.st_touch.set(ev.st_touch.get() + 1);
        let ce = ev.counterexample.borrow().clone();
        match ce {
            Some(v) => Ok(v),
            None => counterexample(vec![], vec![]),
        }
    });
    // the states of a counterexample, a set of <<position, state>>, as the function position -> state
    m.op("ToTrace", 1, |ev, a| {
        let bad = || fail(format!("The argument of ToTrace should be a counterexample, but instead it is:\n{}", pfmt(&a[0])));
        let states = match unlazy(ev, &a[0])? {
            Value::Record(r) => match r.get(str_id("state")) {
                Some(Value::Set(s)) => s.clone(),
                _ => return bad(),
            },
            _ => return bad(),
        };
        let mut pairs = vec![];
        for x in states.elems()?.iter() {
            match x {
                Value::Tuple(t) if t.len() == 2 => pairs.push((t[0].clone(), t[1].clone())),
                _ => return bad(),
            }
        }
        make_fcn_from_pairs(pairs)
    });
    let tlcext = m.done();

    // ---- Bags ----
    let mut m = MB::new("Bags", &[]);
    m.op("IsABag", 1, |_, a| Ok(Value::Bool(is_fcn(&a[0]) && fcn_values(&a[0])?.iter().all(|x| matches!(x, Value::Int(i) if *i > 0)))));
    m.op("BagToSet", 1, |_, a| Ok(SetV::of(domain_elems(&a[0])?.into_owned())));
    m.op("SetToBag", 1, |_, a| {
        let e = set(&a[0], "SetToBag", 0)?.elems()?;
        Ok(make_fcn(e, e.iter().map(|_| Value::Int(1)).collect()))
    });
    m.op("BagIn", 2, |_, a| {
        let (d, v) = bag_pairs(&a[1], "BagIn")?;
        match bsearch(&d, &a[0])? {
            // (an element with the count 0 is not in the bag)
            Some(k) => match bag_count(&v[k]) {
                Some(n) => Ok(Value::Bool(n > 0)),
                None => arg_err(1, "BagIn", "bag", &a[1]),
            },
            None => Ok(Value::Bool(false)),
        }
    });
    m.val("EmptyBag", empty_tuple());
    m.op("\\oplus", 2, |_, a| {
        let ((d0, v0), (d1, v1)) = (bag_pairs(&a[0], "(+)")?, bag_pairs(&a[1], "(+)")?);
        // TLC adds bags only (IsABag): every count a positive integer
        for (i, v) in [v0, v1].into_iter().enumerate() {
            if !v.iter().all(|x| matches!(x, Value::Int(n) if *n > 0)) {
                return arg_err(i, "(+)", "bag", &a[i]);
            }
        }
        if let Some(v) = bag_merge(&d0, v0, &d1, v1, true) {
            return Ok(v);
        }
        let mut out: Vec<(Value, i64)> = d0.iter().zip(v0.iter()).map(|(d, v)| (d.clone(), bag_n(v))).collect();
        for i in 0..d1.len() {
            match bsearch(&d0, &d1[i])? {
                Some(k) => out[k].1 = bag_add(out[k].1, bag_n(&v1[i]))?,
                None => out.push((d1[i].clone(), bag_n(&v1[i]))),
            }
        }
        mk_bag(out)
    });
    m.op("\\ominus", 2, |_, a| {
        let ((d0, v0), (d1, v1)) = (bag_pairs(&a[0], "(-)")?, bag_pairs(&a[1], "(-)")?);
        if let Some(v) = bag_merge(&d0, v0, &d1, v1, false) {
            return Ok(v);
        }
        let mut out = vec![];
        for i in 0..d0.len() {
            let n = match bsearch(&d1, &d0[i])? {
                Some(k) => bag_n(&v0[i]) - bag_n(&v1[k]),
                None => bag_n(&v0[i]),
            };
            out.push((d0[i].clone(), n));
        }
        mk_bag(out)
    });
    m.op("BagUnion", 1, |_, a| {
        let s = set(&a[0], "BagUnion", 0)?.elems()?;
        // TLC returns the element of a one-element set as it is, bag or not
        if s.len() == 1 {
            return Ok(s[0].clone());
        }
        // and keeps the count of an element that only one of the bags has, whatever it is
        let mut out: Vec<(Value, Value)> = vec![];
        for b in s {
            if !is_fcn(b) {
                return fail(format!("Attempted to apply BagUnion to the following set, whose\nelement is not a bag:\n{}", pfmt(&a[0])));
            }
            let (d, v) = bag_pairs(b, "BagUnion")?;
            'next: for i in 0..d.len() {
                for p in out.iter_mut() {
                    if val_eq(&p.0, &d[i])? {
                        p.1 = bag_sum(&p.1, &v[i], "BagUnion(tlc2.value.impl.Value)")?;
                        continue 'next;
                    }
                }
                out.push((d[i].clone(), v[i].clone()));
            }
        }
        make_fcn_from_pairs(out)
    });
    m.op("\\sqsubseteq", 2, |_, a| {
        let ((d0, v0), (d1, v1)) = (bag_pairs(&a[0], "\\sqsubseteq")?, bag_pairs(&a[1], "\\sqsubseteq")?);
        for i in 0..d0.len() {
            match bsearch(&d1, &d0[i])? {
                Some(k) if bag_n(&v0[i]) <= bag_n(&v1[k]) => {}
                _ => return Ok(Value::Bool(false)),
            }
        }
        Ok(Value::Bool(true))
    });
    m.op("SubBag", 1, |_, a| {
        let (d, v) = general(bag_pairs(&a[0], "SubBag"))?;
        let mut out: Vec<Value> = vec![];
        let mut cur: Vec<(Value, i64)> = vec![];
        fn rec(d: &[Value], v: &[Value], i: usize, cur: &mut Vec<(Value, i64)>, out: &mut Vec<Value>) -> R<()> {
            if i == d.len() {
                out.push(mk_bag(cur.clone())?);
                return Ok(());
            }
            for c in 0..=bag_n(&v[i]) {
                cur.push((d[i].clone(), c));
                rec(d, v, i + 1, cur, out)?;
                cur.pop();
            }
            Ok(())
        }
        rec(&d, v, 0, &mut cur, &mut out)?;
        mk_set(out)
    });
    m.op_ops("BagOfAll", 2, 0b01, |ev, a| {
        let (d, v) = bag_pairs(&a[1], "BagOfAll")?;
        // (as BagUnion: a count that is not added to another is kept as it is)
        let mut out: Vec<(Value, Value)> = vec![];
        'next: for i in 0..d.len() {
            let x = ev.apply_op(&a[0], std::slice::from_ref(&d[i]))?;
            for p in out.iter_mut() {
                if val_eq(&p.0, &x)? {
                    p.1 = bag_sum(&p.1, &v[i], "BagOfAll(tlc2.value.impl.Value,tlc2.value.impl.Value)")?;
                    continue 'next;
                }
            }
            out.push((x, v[i].clone()));
        }
        make_fcn_from_pairs(out)
    });
    m.op("BagCardinality", 1, |_, a| {
        if !is_fcn(&a[0]) {
            return fail(format!("Applying BagCardinality to the following value,\nwhich is not a function with a finite domain:\n{}", pfmt(&a[0])));
        }
        let mut x = 0;
        for y in bag_pairs(&a[0], "BagCardinality")?.1 {
            match bag_count(y) {
                Some(n) if n > 0 => x = bag_add(x, n)?,
                _ => return fail(format!("Applying BagCardinality to the following value,\nwhich is not a bag:\n{}", pfmt(&a[0]))),
            }
        }
        Ok(Value::Int(x))
    });
    m.op("CopiesIn", 2, |_, a| {
        let (d, v) = bag_pairs(&a[1], "CopiesIn")?;
        Ok(match bsearch(&d, &a[0])? {
            Some(k) if bag_count(&v[k]).is_none() => return arg_err(1, "CopiesIn", "bag", &a[1]),
            Some(k) => v[k].clone(),
            None => Value::Int(0),
        })
    });
    let bags = m.done();

    let mut m = MB::new("Randomization", &[]);
    m.op("RandomSubset", 2, |ev, a| {
        let k = match &a[0] {
            Value::Int(k) => *k,
            v => return fail(format!("The first argument of RandomSubset should be a nonnegative integer, but instead it is:\n{}", pfmt(v))),
        };
        let x = finite_set(&a[1], "RandomSubset", 1, "a finite set")?;
        if k < 0 {
            return fail(format!("Attempted to apply the operator overridden by the Java method\npublic static tlc2.value.impl.Value tlc2.module.Randomization.RandomSubset(tlc2.value.impl.Value,tlc2.value.impl.Value),\nbut it produced the following error:\n{}", k));
        }
        random_subset(ev, k, x)
    });
    m.op("RandomSetOfSubsets", 3, |ev, a| {
        let k = match &a[0] {
            Value::Int(k) if *k >= 0 => *k,
            v => return fail(format!("The first argument of RandomSetOfSubsets should be a nonnegative integer, but instead it is:\n{}", pfmt(v))),
        };
        let n1 = match &a[1] {
            Value::Int(k) if *k >= 0 => *k,
            v => return fail(format!("The second argument of RandomSetOfSubsets should be a nonnegative integer, but instead it is:\n{}", pfmt(v))),
        };
        let x = finite_set(&a[2], "RandomSetOfSubsets", 2, "finite set")?;
        let n = card_of(x)?;
        too_many_picks(k, n, "RandomSetOfSubsets")?;
        if n < n1 {
            return fail(format!("The second argument of RandomSetOfSubsets should be a nonnegative integer in range 0..Cardinality(S), but instead it is:\n{}", pfmt(&a[1])));
        }
        random_set_of_subsets(ev, k, if n == 0 { 0.0 } else { n1 as f64 / n as f64 }, x)
    });
    m.op("RandomSubsetSet", 3, |ev, a| {
        let k = match &a[0] {
            Value::Int(k) if *k >= 0 => *k,
            v => return fail(format!("The first argument of RandomSubsetSetProbability should be a nonnegative integer, but instead it is:\n{}", pfmt(v))),
        };
        let p = match &a[1] {
            Value::Str(s) => string(*s).trim().parse::<f64>().unwrap_or(f64::NAN),
            v => return fail(format!("The second argument of RandomSubsetSetProbability should be a string literal representing a probability, but instead it is:\n{}", pfmt(v))),
        };
        if p.is_nan() || !(0.0..=1.0).contains(&p) {
            return fail(format!("The second argument of RandomSubsetSetProbability should be a string literal does not represent a parsable probability, but instead it is:\n{}", pfmt(&a[1])));
        }
        let x = finite_set(&a[2], "RandomSubsetSetProbability", 2, "finite set")?;
        too_many_picks(k, card_of(x)?, "RandomSubsetSetProbability")?;
        random_set_of_subsets(ev, k, p, x)
    });
    m.op("TestRandomSetOfSubsets", 3, |_, _| Ok(Value::Bool(true)));
    let randomization = m.done();

    // ---- _Possible (support module of the _POSSIBLE config keyword) ----
    let mut m = MB::new("_Possible", &[]);
    m.op("_Track", 2, |ev, a| {
        let hit_now = match &a[0] {
            Value::Bool(b) => *b,
            v => return fail(format!("Attempted to evaluate an expression of form IF P THEN ... ELSE ..., but P was the non-boolean value:\n{}", fmt(v))),
        };
        let old = possible_counts(ev);
        let (d, v) = (domain_elems(&old)?, fcn_values(&old)?);
        let mut pairs: Vec<(Value, Value)> = d.iter().cloned().zip(v.iter().cloned()).collect();
        let mut found = false;
        for p in pairs.iter_mut() {
            if matches!((&p.0, &a[1]), (Value::Str(x), Value::Str(y)) if x == y) {
                found = true;
                if hit_now {
                    p.1 = Value::Int(bag_n(&p.1) + 1);
                }
            }
        }
        if !found {
            pairs.push((a[1].clone(), Value::Int(if hit_now { 1 } else { 0 })));
        }
        let nv = make_fcn_from_pairs(pairs)?;
        ev.registers.borrow_mut().insert(RegKey::Str(str_id("s:_possible")), nv);
        Ok(Value::Bool(true))
    });
    m.op("_Counts", 0, |ev, _| {
        ev.st_touch.set(ev.st_touch.get() + 1);
        Ok(possible_counts(ev))
    });
    m.op("_CheckName", 1, |ev, a| {
        let c = possible_counts(ev);
        let (d, v) = (domain_elems(&c)?, fcn_values(&c)?);
        for i in 0..d.len() {
            if matches!((&d[i], &a[0]), (Value::Str(x), Value::Str(y)) if x == y) && !matches!(v[i], Value::Int(0)) {
                return Ok(Value::Bool(true));
            }
        }
        print(&fmt(&c));
        Ok(Value::Bool(false))
    });
    m.op("_PrintCounts", 0, |ev, _| {
        print(&fmt(&possible_counts(ev)));
        Ok(Value::Bool(true))
    });
    let possible = m.done();

    let mut out = HashMap::new();
    for x in [naturals, integers, reals, sequences, finite_sets, tlc, tlcext, bags, randomization, possible] {
        out.insert(x.name.unwrap(), x);
    }
    out
}

fn tlc_get(ev: &Evaluator, k: &str) -> Option<Value> {
    let st = &ev.stats;
    if !st.active.get() {
        return None;
    }
    let ids = |names: &[&str]| -> Vec<StrId> { js_names(names) };
    Some(match k {
        // (in the state ENABLED makes up TLC has level 1: Tool.enabled starts from TLCState.Empty)
        "level" if ev.prime_depth.get() > 0 && ev.in_enabled.get() > 0 => Value::Int(1),
        "level" if ev.prime_depth.get() > 0 => Value::Int(st.next_level.get().unwrap_or(st.level.get() + 1)),
        "level" => Value::Int(st.level.get()),
        "distinct" => Value::Int(st.distinct.get()),
        "generated" => Value::Int(st.generated.get()),
        "queue" => Value::Int(st.queue.get()),
        "diameter" => Value::Int(st.diameter.get()),
        "duration" => Value::Int(0),
        "config" if st.sim.get().is_some() => {
            let (depth, traces, seed, aril, generate) = st.sim.get().unwrap();
            let install = ev.host.borrow().install();
            make_record(
                &ids(&["mode", "depth", "deadlock", "worker", "traces", "seed", "aril", "sched", "install"]),
                vec![
                    mk_str(if generate { "generate" } else { "simulate" }),
                    Value::Int(depth),
                    Value::Bool(st.check_deadlock.get()),
                    Value::Int(1),
                    Value::Int(traces),
                    mk_str(&seed.to_string()),
                    mk_str(&aril.to_string()),
                    mk_str("random"),
                    mk_str(&install),
                ],
            )
        }
        "stats" if st.sim.get().is_some() => make_record(
            &ids(&["traces", "duration", "generated", "behavior", "worker", "distinct", "retries"]),
            vec![
                Value::Int(st.traces.get()),
                Value::Int(0),
                Value::Int(st.generated.get()),
                make_record(&ids(&["id"]), vec![Value::Int(st.traces.get())]),
                Value::Int(0),
                Value::Int(-1),
                Value::Int(-1),
            ],
        ),
        // (TLC: AbstractChecker.createConfig. The seed and the polynomial are strings; the seed is the 0
        // of the first line of the output.)
        "config" => {
            let install = ev.host.borrow().install();
            make_record(
                &ids(&["mode", "deadlock", "worker", "seed", "fingerprint", "install"]),
                vec![
                    mk_str("bfs"),
                    Value::Bool(st.check_deadlock.get()),
                    Value::Int(crate::intern::workers() as i64),
                    mk_str("0"),
                    mk_str(&crate::community::fp_poly().to_string()),
                    mk_str(&install),
                ],
            )
        }
        "stats" => make_record(
            &ids(&["distinct", "generated", "queue", "diameter", "duration"]),
            vec![Value::Int(st.distinct.get()), Value::Int(st.generated.get()), Value::Int(st.queue.get()), Value::Int(st.diameter.get()), Value::Int(0)],
        ),
        // The timestamp and the date are those of the TLC build everystate follows (README, "Which TLC"):
        // specifications require a TLC that is recent enough with `TLCGet("revision").timestamp >= ...`.
        "revision" => make_record(
            &ids(&["tag", "count", "timestamp", "date", "calver"]),
            vec![mk_str("development"), Value::Int(0), Value::Int(1794003837), mk_str("2026-11-06T22:23:57.662Z"), mk_str("everystate")],
        ),
        "spec" => {
            let f = ev.spec_info.borrow();
            match f.as_ref() {
                Some(f) => return f().ok(),
                None => return None,
            }
        }
        _ => {
            if k.starts_with("-D") {
                mk_str(if k.ends_with(".cdot") && crate::eval::cdot_enabled() { "true" } else { "false" })
            } else {
                return None;
            }
        }
    })
}

// ---- native overrides for bundled community modules ----
const NO_CHOICE: &str = "Attempted to compute the value of an expression of form\nCHOOSE x \\in S: P, but no element of S satisfied P.";
thread_local! {
    /// Where the definitions of FiniteSetsExt!Max and Min are (`apply_overrides`): TLC evaluates them, and
    /// the message of the CHOOSE that fails on the empty set ends with that line.
    static CHOOSE_AT: std::cell::RefCell<HashMap<&'static str, String>> = std::cell::RefCell::new(HashMap::new());
}
fn no_choice<T>(op: &str) -> R<T> {
    eval_err(match CHOOSE_AT.with(|c| c.borrow().get(op).cloned()) {
        Some(at) => format!("{}\n{}", NO_CHOICE, at),
        None => NO_CHOICE.into(),
    })
}

fn fold_function(ev: &Evaluator, op: &Value, base: &Value, fun: &Value) -> R<Value> {
    if !is_fcn(fun) {
        return arg_err(2, "FoldFunction", "function", fun);
    }
    let mut acc = base.clone();
    for x in fcn_values(fun)? {
        acc = ev.apply_op(op, &[x.clone(), acc])?; // values are stored in domain order
    }
    Ok(acc)
}
fn expect_bool(v: Value, i: usize, op: &str, what: &str, test: &Value) -> R<bool> {
    match v {
        Value::Bool(b) => Ok(b),
        _ => arg_err(i, op, what, test),
    }
}

fn read_text(path: &str) -> R<String> {
    let h = crate::eval::ev().host.borrow().clone();
    if !h.exists(path) {
        return eval_err(format!("{} (No such file or directory)", path));
    }
    match h.read_file(path) {
        Ok(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
        Err(e) => eval_err(e),
    }
}

/// JSON -> TLA+ values, like the community module's Java override (arrays are sequences, objects records).
struct JsonReader {
    s: Vec<char>,
    i: usize,
}
impl JsonReader {
    fn new(s: &str) -> JsonReader {
        JsonReader { s: s.chars().collect(), i: 0 }
    }
    fn err<T>(&self, msg: &str) -> R<T> {
        eval_err(format!("Malformed JSON: {} at offset {}", msg, self.i))
    }
    fn at(&self) -> Option<char> {
        self.s.get(self.i).copied()
    }
    fn ws(&mut self) {
        while matches!(self.at(), Some(' ' | '\t' | '\n' | '\r' | '\u{feff}')) {
            self.i += 1;
        }
    }
    fn document(&mut self) -> R<Value> {
        let v = self.value()?;
        self.ws();
        if self.i < self.s.len() {
            return self.err("unexpected trailing characters");
        }
        Ok(v)
    }
    fn value(&mut self) -> R<Value> {
        self.ws();
        let c = match self.at() {
            Some(c) => c,
            None => return self.err("unexpected end of input"),
        };
        if c == '[' {
            self.i += 1;
            let mut out = vec![];
            self.ws();
            if self.at() == Some(']') {
                self.i += 1;
                return Ok(empty_tuple());
            }
            loop {
                out.push(self.value()?);
                self.ws();
                let d = self.at();
                self.i += 1;
                if d == Some(']') {
                    return Ok(Value::Tuple(TupleV::rc(out)));
                }
                if d != Some(',') {
                    return self.err("expected ',' or ']'");
                }
            }
        }
        if c == '{' {
            self.i += 1;
            let mut names: Vec<StrId> = vec![];
            let mut vals: Vec<Value> = vec![];
            self.ws();
            if self.at() == Some('}') {
                self.i += 1;
                return Ok(empty_tuple());
            }
            loop {
                self.ws();
                if self.at() != Some('"') {
                    return self.err("expected a member name");
                }
                let nm = self.string()?;
                self.ws();
                let d = self.at();
                self.i += 1;
                if d != Some(':') {
                    return self.err("expected ':'");
                }
                let id = str_id(&nm);
                let v = self.value()?;
                match names.iter().position(|x| *x == id) {
                    Some(k) => vals[k] = v,
                    None => {
                        names.push(id);
                        vals.push(v);
                    }
                }
                self.ws();
                let d = self.at();
                self.i += 1;
                if d == Some('}') {
                    return Ok(make_record(&names, vals));
                }
                if d != Some(',') {
                    return self.err("expected ',' or '}'");
                }
            }
        }
        if c == '"' {
            let v = self.string()?;
            return Ok(mk_str(&v));
        }
        let rest: String = self.s[self.i..].iter().take(40).collect();
        for kw in ["true", "false", "null"] {
            if rest.starts_with(kw) && !rest[kw.len()..].chars().next().map_or(false, |x| x.is_ascii_alphanumeric() || x == '_') {
                self.i += kw.len();
                if kw == "null" {
                    return fail("Cannot convert value: unsupported JSON value null".into());
                }
                return Ok(Value::Bool(kw == "true"));
            }
        }
        // -?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)?
        let start = self.i;
        let mut j = self.i;
        let get = |j: usize| -> char { self.s.get(j).copied().unwrap_or('\0') };
        if get(j) == '-' {
            j += 1;
        }
        if get(j) == '0' {
            j += 1;
        } else if get(j).is_ascii_digit() {
            while get(j).is_ascii_digit() {
                j += 1;
            }
        } else {
            return self.err(&format!("unexpected character '{}'", c));
        }
        let mut is_int = true;
        if get(j) == '.' && get(j + 1).is_ascii_digit() {
            is_int = false;
            j += 1;
            while get(j).is_ascii_digit() {
                j += 1;
            }
        }
        if get(j) == 'e' || get(j) == 'E' {
            let mut k = j + 1;
            if get(k) == '+' || get(k) == '-' {
                k += 1;
            }
            if get(k).is_ascii_digit() {
                while get(k).is_ascii_digit() {
                    k += 1;
                }
                is_int = false;
                j = k;
            }
        }
        let text: String = self.s[start..j].iter().collect();
        self.i = j;
        // Gson's getAsInt(): integers wrap to 32 bits, fractions are truncated.
        if is_int {
            let n: i128 = text.parse().unwrap_or(0);
            return Ok(Value::Int(n as i32 as i64));
        }
        let x: f64 = text.parse::<f64>().unwrap_or(0.0).trunc();
        Ok(Value::Int(if x.is_finite() { (x as i128) as i32 as i64 } else { 0 }))
    }
    /// The four hexadecimal digits of a `\u` escape.
    fn hex4(&mut self) -> R<u32> {
        let h: String = self.s[self.i.min(self.s.len())..(self.i + 4).min(self.s.len())].iter().collect();
        match u32::from_str_radix(&h, 16) {
            Ok(cp) if h.len() == 4 => {
                self.i += 4;
                Ok(cp)
            }
            _ => self.err("bad \\u escape"),
        }
    }
    fn string(&mut self) -> R<String> {
        let mut o = String::new();
        self.i += 1;
        loop {
            let c = match self.at() {
                Some(c) => c,
                None => return self.err("unterminated string"),
            };
            self.i += 1;
            if c == '"' {
                return Ok(o);
            }
            if c != '\\' {
                o.push(c);
                continue;
            }
            let e = self.at();
            self.i += 1;
            match e {
                Some('n') => o.push('\n'),
                Some('t') => o.push('\t'),
                Some('r') => o.push('\r'),
                Some('b') => o.push('\x08'),
                Some('f') => o.push('\x0c'),
                Some('u') => {
                    let mut cp = self.hex4()?;
                    // two escapes that are the halves of a pair are one character above U+FFFF
                    if (0xD800..0xDC00).contains(&cp) && self.s[self.i..].starts_with(&['\\', 'u']) {
                        let at = self.i;
                        self.i += 2;
                        let lo = self.hex4()?;
                        if (0xDC00..0xE000).contains(&lo) {
                            cp = 0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                        } else {
                            self.i = at;
                        }
                    }
                    o.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                }
                Some(x @ ('"' | '\\' | '/' | '\'')) => o.push(x),
                _ => return self.err("bad escape sequence"),
            }
        }
    }
}

type Ov = (&'static str, &'static str, u32, bool, NativeFn);

fn overrides() -> Vec<Ov> {
    let mut v: Vec<Ov> = vec![];
    // FoldSet(op, base, set): op(element, accumulator), elements in normalized order.
    v.push(("FiniteSetsExt", "FoldSet", 0b1, false, |ev, a| {
        let mut acc = a[1].clone();
        for x in general(set(&a[2], "FoldSet", 2))?.elems()? {
            acc = ev.apply_op(&a[0], &[x.clone(), acc])?;
        }
        Ok(acc)
    }));
    v.push(("FiniteSetsExt", "Quantify", 0b10, false, |ev, a| {
        let s = match &a[0] {
            Value::Set(s) => s,
            x => return arg_err(0, "Quantify", "set", x),
        };
        let mut n = 0;
        let mut test = |x: &Value| -> R<()> {
            if expect_bool(ev.apply_op(&a[1], std::slice::from_ref(x))?, 1, "Quantify", "boolean-valued operator", &a[1])? {
                n += 1;
            }
            Ok(())
        };
        match &s.k {
            // (an interval is gone through without making its elements, a vector of 32 MB for
            // 1..2000000; `elems` counts it first, and so does this)
            SetK::Interval(lo, hi) => {
                s.counted()?;
                for i in *lo..=*hi {
                    test(&Value::Int(i))?;
                }
            }
            _ => {
                for x in s.elems()? {
                    test(x)?;
                }
            }
        }
        Ok(Value::Int(n))
    }));
    v.push(("FiniteSetsExt", "SumSet", 0, false, |_, a| {
        let mut x: i64 = 0;
        for y in general(set(&a[0], "SumSet", 0))?.elems()? {
            let yi = int(y, "+", 0)?;
            let r = x + yi;
            if r > 2147483647 || r < -2147483648 {
                return fail(format!("Overflow when computing {} + {}", yi, x));
            }
            x = r;
        }
        Ok(Value::Int(x))
    }));
    v.push(("FiniteSetsExt", "ProductSet", 0, false, |_, a| {
        let mut x: i64 = 1;
        for y in general(set(&a[0], "ProductSet", 0))?.elems()? {
            let yi = int(y, "*", 0)?;
            let r = x.saturating_mul(yi);
            if r > 2147483647 || r < -2147483648 {
                return fail(format!("Overflow when computing {} * {}", yi, x));
            }
            x = r;
        }
        Ok(Value::Int(x))
    }));
    v.push(("FiniteSetsExt", "Max", 0, false, |_, a| {
        let e = set(&a[0], "Max", 0)?.elems()?;
        if e.is_empty() {
            return no_choice("Max");
        }
        let mut x = int(&e[0], ">=", 0)?;
        for y in e {
            x = x.max(int(y, ">=", 0)?);
        }
        Ok(Value::Int(x))
    }));
    v.push(("FiniteSetsExt", "Min", 0, false, |_, a| {
        let e = set(&a[0], "Min", 0)?.elems()?;
        if e.is_empty() {
            return no_choice("Min");
        }
        let mut x = int(&e[0], "=<", 0)?;
        for y in e {
            x = x.min(int(y, "=<", 0)?);
        }
        Ok(Value::Int(x))
    }));
    v.push(("FiniteSetsExt", "kSubset", 0, false, |_, a| {
        let k = match &a[0] {
            Value::Int(k) => *k,
            x => return arg_err(0, "kSubset", "natural number", x),
        };
        let base = match &a[1] {
            Value::Set(s) => s,
            x => return arg_err(1, "kSubset", "set", x),
        };
        if k < 0 {
            return Ok(Value::Set(empty_set()));
        }
        if k == 0 && base.enumerable() {
            return Ok(SetV::of(vec![Value::Set(empty_set())]));
        }
        if !base.enumerable() {
            return Ok(Value::Set(Rc::new(SetV::new(SetK::KSubset(k, base.clone())))));
        }
        let b = base.elems()?;
        if k as usize > b.len() {
            return Ok(Value::Set(empty_set()));
        }
        // TLC keeps kSubset symbolic; do the same when there are too many subsets to enumerate eagerly
        let mut count: u128 = 1;
        for i in 0..(k as u128).min(b.len() as u128 - k as u128) {
            count = count * (b.len() as u128 - i) / (i + 1);
            if count.saturating_mul(k as u128) > 4_000_000 {
                return Ok(Value::Set(Rc::new(SetV::new(SetK::KSubset(k, base.clone())))));
            }
        }
        let mut out = vec![];
        let mut idx: Vec<usize> = vec![];
        fn rec(b: &[Value], start: usize, left: usize, idx: &mut Vec<usize>, out: &mut Vec<Value>) {
            if left == 0 {
                out.push(SetV::of(idx.iter().map(|&i| b[i].clone()).collect()));
                return;
            }
            let mut i = start;
            while i + left <= b.len() {
                idx.push(i);
                rec(b, i + 1, left - 1, idx, out);
                idx.pop();
                i += 1;
            }
        }
        rec(b, 0, k as usize, &mut idx, &mut out);
        Ok(SetV::of(out)) // same-size subsets enumerated lexicographically are in normalized order
    }));
    v.push(("Functions", "Range", 0, false, |ev, a| mk_set(fcn_values(&unlazy(ev, &a[0])?)?.to_vec())));
    v.push(("Functions", "IsInjective", 0, true, |ev, a| {
        let vals: Vec<Value>;
        let mut done = None;
        if let Value::Thunk(t) = &a[0] {
            if let crate::ast::E::RecSet(fields) = &t.e.e {
                let mut vs = vec![];
                for (_, e) in fields {
                    vs.push(ev.eval(e, &t.ctx)?);
                }
                done = Some(vs);
            }
        }
        match done {
            Some(vs) => vals = vs,
            None => {
                let f = unlazy(ev, &ev.unthunk(&a[0])?)?;
                match &f {
                    Value::Set(s) => match &s.k {
                        SetK::RecSet(_, sets) => vals = sets.iter().map(|x| Value::Set(x.clone())).collect(),
                        _ => return one_arg_err("IsInjective", "function", &f),
                    },
                    _ if is_fcn(&f) => vals = fcn_values(&f)?.to_vec(),
                    _ => return one_arg_err("IsInjective", "function", &f),
                }
            }
        }
        for i in 0..vals.len() {
            for j in i + 1..vals.len() {
                if val_eq(&vals[i], &vals[j])? {
                    return Ok(Value::Bool(false));
                }
            }
        }
        Ok(Value::Bool(true))
    }));
    v.push(("Functions", "AntiFunction", 0, false, |ev, a| {
        let f = unlazy(ev, &a[0])?;
        if !is_fcn(&f) {
            return one_arg_err("AntiFunction", "functions", &f);
        }
        let (dom, vals) = (domain_elems(&f)?, fcn_values(&f)?);
        make_fcn_from_pairs(vals.iter().cloned().zip(dom.iter().cloned()).collect())
    }));
    v.push(("Functions", "FoldFunction", 0b1, false, |ev, a| fold_function(ev, &a[0], &a[1], &unlazy(ev, &a[2])?)));
    v.push(("Functions", "FoldFunctionOnSet", 0b1, false, |ev, a| {
        if !is_fcn(&a[2]) && !matches!(a[2], Value::LazyFcn(_)) {
            return arg_err(2, "FoldFunctionOnSet", "function", &a[2]);
        }
        let s = match &a[3] {
            Value::Set(s) => s,
            x => return arg_err(3, "FoldFunctionOnSet", "set", x),
        };
        let mut acc = a[1].clone();
        for d in s.elems()? {
            acc = ev.apply_op(&a[0], &[ev.apply_fcn(&a[2], d, None)?, acc])?;
        }
        Ok(acc)
    }));
    // MapThenFoldSet(op, base, f, choose, S): the element chosen first is combined last.
    v.push(("Folds", "MapThenFoldSet", 0b1101, false, |ev, a| {
        let s = match &a[4] {
            Value::Set(s) => s,
            x => return fail(format!("Attempted to check if the non-enumerable value\n{}\nis element of\nSUBSET {}", fmt(x), fmt(x))),
        };
        let mut rest: Vec<Value> = s.elems()?.to_vec();
        let mut picked: Vec<Value> = vec![];
        while !rest.is_empty() {
            let x = ev.apply_op(&a[3], &[SetV::of(rest.clone())])?;
            match bsearch(&rest, &x)? {
                Some(i) => picked.push(rest.remove(i)),
                None => return fail(format!("The choose operator of MapThenFoldSet returned\n{}\nwhich is not an element of the set it was applied to.", fmt(&x))),
            }
        }
        let mut acc = a[1].clone();
        for p in picked.iter().rev() {
            acc = ev.apply_op(&a[0], &[ev.apply_op(&a[2], std::slice::from_ref(p))?, acc])?;
        }
        Ok(acc)
    }));
    // anabasis: force finite LazyFcn arguments (e.g. recursive sequences) in sequence overrides, as TLC does (#157).
    v.push(("SequencesExt", "FoldSeq", 0b1, false, |ev, a| fold_function(ev, &a[0], &a[1], &unlazy(ev, &a[2])?)));
    v.push(("SequencesExt", "FoldLeft", 0b1, false, |ev, a| {
        let v2 = unlazy(ev, &a[2])?;
        let s = match &v2 {
            Value::Tuple(t) => t,
            x => return arg_err(2, "FoldLeft", "sequence", x),
        };
        let mut acc = a[1].clone();
        for x in s.iter() {
            acc = ev.apply_op(&a[0], &[acc, x.clone()])?;
        }
        Ok(acc)
    }));
    v.push(("SequencesExt", "FoldRight", 0b1, false, |ev, a| {
        let v1 = unlazy(ev, &a[1])?;
        let s = match &v1 {
            Value::Tuple(t) => t,
            x => return arg_err(1, "FoldRight", "sequence", x),
        };
        let mut acc = a[2].clone();
        for x in s.iter().rev() {
            acc = ev.apply_op(&a[0], &[x.clone(), acc])?;
        }
        Ok(acc)
    }));
    v.push(("SequencesExt", "FoldLeftDomain", 0b1, false, |ev, a| {
        let v2 = unlazy(ev, &a[2])?;
        let s = match &v2 {
            Value::Tuple(t) => t,
            x => return arg_err(2, "FoldLeftDomain", "sequence", x),
        };
        let mut acc = a[1].clone();
        for i in 1..=s.len() as i64 {
            acc = ev.apply_op(&a[0], &[acc, Value::Int(i)])?;
        }
        Ok(acc)
    }));
    v.push(("SequencesExt", "FoldRightDomain", 0b1, false, |ev, a| {
        let v1 = unlazy(ev, &a[1])?;
        let s = match &v1 {
            Value::Tuple(t) => t,
            x => return arg_err(1, "FoldRightDomain", "sequence", x),
        };
        let mut acc = a[2].clone();
        for i in (1..=s.len() as i64).rev() {
            acc = ev.apply_op(&a[0], &[Value::Int(i), acc])?;
        }
        Ok(acc)
    }));
    v.push(("SequencesExt", "ToSet", 0, false, |ev, a| mk_set(fcn_values(&unlazy(ev, &a[0])?)?.to_vec())));
    v.push(("SequencesExt", "Reverse", 0, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        // anabasis: in TLC, Reverse("") evaluates [i \in 1..0 |-> ...] = <<>> (#157).
        if matches!(&v0, Value::Str(s) if string(*s).is_empty()) {
            return Ok(empty_tuple());
        }
        Ok(tuple_of(seq(&v0, "Reverse", 0)?.iter().rev().cloned().collect()))
    }));
    v.push(("SequencesExt", "Cons", 0, false, |ev, a| {
        let v1 = unlazy(ev, &a[1])?;
        let s = seq(&v1, "Cons", 1)?;
        let mut out = Vec::with_capacity(s.len() + 1);
        out.push(a[0].clone());
        out.extend_from_slice(s);
        Ok(Value::Tuple(TupleV::rc(out)))
    }));
    v.push(("SequencesExt", "Front", 0, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        if let Value::Str(s) = &v0 {
            let st = string(*s);
            let mut c: Vec<char> = st.chars().collect();
            c.pop();
            return Ok(mk_str(&c.into_iter().collect::<String>()));
        }
        let s = seq(&v0, "Front", 0)?;
        Ok(tuple_of(if s.is_empty() { vec![] } else { s[..s.len() - 1].to_vec() }))
    }));
    v.push(("SequencesExt", "Last", 0, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        let s = seq(&v0, "Last", 0)?;
        match s.last() {
            Some(x) => Ok(x.clone()),
            None => ev.apply_fcn(&v0, &Value::Int(0), None),
        }
    }));
    v.push(("SequencesExt", "IsSuffix", 0, false, |ev, a| {
        let (v0, v1) = (unlazy(ev, &a[0])?, unlazy(ev, &a[1])?);
        // anabasis: in TLC, IsSuffix(s, t) == IsPrefix(Reverse(s), Reverse(t)), so "" behaves as <<>> (#157).
        fn as_slice(v: &Value, pos: usize) -> R<&[Value]> {
            if matches!(v, Value::Str(s) if string(*s).is_empty()) {
                Ok(&[])
            } else {
                Ok(&seq(v, "IsSuffix", pos)?[..])
            }
        }
        let (s, t) = (as_slice(&v0, 0)?, as_slice(&v1, 1)?);
        if s.len() > t.len() {
            return Ok(Value::Bool(false));
        }
        let o = t.len() - s.len();
        // anabasis: TLC evaluates IsPrefix(Reverse(s), Reverse(t)), comparing backward (#157).
        for i in (0..s.len()).rev() {
            if !val_eq(&s[i], &t[o + i])? {
                return Ok(Value::Bool(false));
            }
        }
        Ok(Value::Bool(true))
    }));
    v.push(("SequencesExt", "Contains", 0, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        let s = match &v0 {
            Value::Tuple(t) => t,
            x => return one_arg_err("Contains", "sequence", x),
        };
        for x in s.iter() {
            if val_eq(x, &a[1])? {
                return Ok(Value::Bool(true));
            }
        }
        Ok(Value::Bool(false))
    }));
    v.push(("SequencesExt", "IsPrefix", 0, false, |ev, a| {
        let (v0, v1) = (unlazy(ev, &a[0])?, unlazy(ev, &a[1])?);
        if let (Value::Str(x), Value::Str(y)) = (&v0, &v1) {
            return Ok(Value::Bool(string(*y).starts_with(&*string(*x))));
        }
        let (s, t) = (seq(&v0, "IsPrefix", 0)?, seq(&v1, "IsPrefix", 1)?);
        if s.len() > t.len() {
            return Ok(Value::Bool(false));
        }
        for i in 0..s.len() {
            if !val_eq(&s[i], &t[i])? {
                return Ok(Value::Bool(false));
            }
        }
        Ok(Value::Bool(true))
    }));
    v.push(("SequencesExt", "SetToSeq", 0, false, |_, a| Ok(tuple_of(set(&a[0], "SetToSeq", 0)?.elems()?.to_vec()))));
    v.push(("SequencesExt", "SetToSeqs", 0, false, |_, a| {
        let s = match &a[0] {
            Value::Set(s) if s.enumerable() => s.elems()?,
            x => return fail(format!("Applying SetToSeqs to the following value,\nwhich is not a finite set:\n{}", fmt(x))),
        };
        let mut out = vec![];
        let mut used = vec![false; s.len()];
        let mut cur: Vec<Value> = vec![];
        fn rec(s: &[Value], used: &mut Vec<bool>, cur: &mut Vec<Value>, out: &mut Vec<Value>) {
            if cur.len() == s.len() {
                out.push(tuple_of(cur.clone()));
                return;
            }
            for i in 0..s.len() {
                if used[i] {
                    continue;
                }
                used[i] = true;
                cur.push(s[i].clone());
                rec(s, used, cur, out);
                cur.pop();
                used[i] = false;
            }
        }
        rec(s, &mut used, &mut cur, &mut out);
        mk_set(out)
    }));
    v.push(("SequencesExt", "RemoveFirst", 0, false, |ev, a| {
        let v0 = unlazy(ev, &a[0])?;
        let s = match &v0 {
            Value::Tuple(t) => t,
            x => return arg_err(0, "RemoveFirst", "sequence", x),
        };
        for i in 0..s.len() {
            if val_eq(&s[i], &a[1])? {
                let mut out = s.to_vec();
                out.remove(i);
                return Ok(tuple_of(out));
            }
        }
        Ok(a[0].clone())
    }));
    v.push(("IOUtils", "IOEnv", 0, false, |ev, _| {
        let vars: Vec<(String, String)> = ev.host.borrow().env();
        if vars.is_empty() {
            return Ok(empty_tuple());
        }
        if vars.len() > 1 {
            str_id(&vars[1].0);
        }
        let names: Vec<StrId> = vars.iter().map(|(k, _)| str_id(k)).collect();
        Ok(make_record(&names, vars.iter().map(|(_, v)| mk_str(v)).collect()))
    }));
    v.push(("IOUtils", "atoi", 0, false, |_, a| {
        // anabasis: match java.lang.Integer.parseInt(String), which uses Character.digit(char, 10)
        // over BMP Unicode Nd decimal digit blocks (#157).
        const BMP_ND_ZEROS: [u32; 37] = [
            0x0030, 0x0660, 0x06f0, 0x07c0, 0x0966, 0x09e6, 0x0a66, 0x0ae6, 0x0b66, 0x0be6,
            0x0c66, 0x0ce6, 0x0d66, 0x0de6, 0x0e50, 0x0ed0, 0x0f20, 0x1040, 0x1090, 0x17e0,
            0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90, 0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620,
            0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0, 0xff10,
        ];
        fn java_char_digit10(c: char) -> Option<i64> {
            let cp = c as u32;
            let idx = BMP_ND_ZEROS.partition_point(|&z| z <= cp);
            let z = *BMP_ND_ZEROS.get(idx.checked_sub(1)?)?;
            (cp < z + 10).then_some((cp - z) as i64)
        }
        if let Value::Str(s) = &a[0] {
            let st = string(*s);
            let (neg, digits) = if let Some(rest) = st.strip_prefix('-') {
                (true, rest)
            } else if let Some(rest) = st.strip_prefix('+') {
                (false, rest)
            } else {
                (false, &*st)
            };
            if !digits.is_empty() {
                let mut acc: i64 = 0;
                let mut ok = true;
                for c in digits.chars() {
                    let Some(d) = java_char_digit10(c) else {
                        ok = false;
                        break;
                    };
                    acc = acc * 10 - d;
                    if acc < i32::MIN as i64 || (!neg && acc < -(i32::MAX as i64)) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    return Ok(Value::Int(if neg { acc } else { -acc }));
                }
            }
        }
        one_arg_err("atoi", "string", &a[0])
    }));
    v.push(("Json", "JsonDeserialize", 0, false, |_, a| {
        let path = match &a[0] {
            Value::Str(s) => string(*s),
            x => return general(arg_err(0, "JsonDeserialize", "string", x)),
        };
        JsonReader::new(&read_text(&path)?).document()
    }));
    v.push(("Json", "ndJsonDeserialize", 0, false, |_, a| {
        let path = match &a[0] {
            Value::Str(s) => string(*s),
            x => return general(arg_err(0, "ndJsonDeserialize", "string", x)),
        };
        let text = read_text(&path)?;
        let mut out = vec![];
        for line in text.split(['\n', '\r']) {
            let t = line.trim();
            if !t.is_empty() {
                out.push(JsonReader::new(t).document()?);
            }
        }
        Ok(tuple_of(out))
    }));
    // CausalOrder(log, clock(_), node(_), domain(_)): a topological sort of the log by its vector clocks.
    v.push(("VectorClocks", "CausalOrder", 0b1110, false, |ev, a| {
        let log = match &a[0] {
            Value::Tuple(t) => t,
            x => return general(arg_err(0, "CausalOrder", "sequence", x)),
        };
        struct GN {
            value: Value,
            clock: Value,
            time: Value,
            hosts: Vec<Value>,
            parents: Vec<(usize, usize)>,
            children: Vec<(usize, usize)>,
        }
        let mut keys: Vec<String> = vec![];
        let mut lists: Vec<Vec<GN>> = vec![];
        for value in log.iter() {
            let node_id = ev.apply_op(&a[2], std::slice::from_ref(value))?;
            let clock = ev.apply_op(&a[1], std::slice::from_ref(value))?;
            let time = ev.apply_fcn(&clock, &node_id, None)?;
            let hosts = match ev.apply_op(&a[3], std::slice::from_ref(&clock))? {
                Value::Set(s) => s.elems()?.to_vec(),
                x => return general(arg_err(3, "CausalOrder", "set", &x)),
            };
            let k = fmt(&node_id);
            let idx = match keys.iter().position(|x| *x == k) {
                Some(i) => i,
                None => {
                    keys.push(k);
                    lists.push(vec![]);
                    keys.len() - 1
                }
            };
            lists[idx].push(GN { value: value.clone(), clock, time, hosts, parents: vec![], children: vec![] });
        }
        // A node's own clock component totally orders its events.
        for list in lists.iter_mut() {
            try_sort_by(list, |x, y| compare(&x.time, &y.time))?;
        }
        // Merge the per-node logs into a DAG: an event depends on the latest event of every other node it has seen.
        for h in 0..lists.len() {
            let mut global: Vec<Value> = vec![Value::Int(0); keys.len()];
            for gi in 0..lists[h].len() {
                global[h] = lists[h][gi].time.clone();
                let hosts = lists[h][gi].hosts.clone();
                let clock = lists[h][gi].clock.clone();
                for other in &hosts {
                    let ok = fmt(other);
                    let time = ev.apply_fcn(&clock, other, None)?;
                    let oi = match keys.iter().position(|x| *x == ok) {
                        Some(i) => i,
                        None => {
                            if compare(&Value::Int(0), &time)? == Ordering::Less {
                                return eval_err(format!("CausalOrder: the log has no events of node {}, but a vector clock refers to its event {}.", fmt(other), fmt(&time)));
                            }
                            continue;
                        }
                    };
                    if compare(&global[oi], &time)? == Ordering::Less {
                        global[oi] = time.clone();
                        let pos = general(int(&time, "CausalOrder", 0))? - 1;
                        if pos < 0 || pos as usize >= lists[oi].len() {
                            return eval_err(format!("CausalOrder: the log lacks event {} of node {} (vector clocks must be continuous).", fmt(&time), fmt(other)));
                        }
                        let parent = (oi, pos as usize);
                        if !lists[h][gi].parents.contains(&parent) {
                            lists[h][gi].parents.push(parent);
                        }
                        if !lists[oi][pos as usize].children.contains(&(h, gi)) {
                            lists[oi][pos as usize].children.push((h, gi));
                        }
                    }
                }
            }
        }
        // Repeatedly pop the heads that have no pending predecessor.
        let mut sorted: Vec<Value> = vec![];
        let mut heads = vec![0usize; lists.len()];
        let mut round = 0;
        while round < log.len() && sorted.len() < log.len() {
            for h in 0..lists.len() {
                let i = heads[h];
                if i >= lists[h].len() || !lists[h][i].parents.is_empty() {
                    continue;
                }
                heads[h] = i + 1;
                let children = lists[h][i].children.clone();
                for (ch, ci) in children {
                    lists[ch][ci].parents.retain(|p| *p != (h, i));
                }
                sorted.push(lists[h][i].value.clone());
            }
            round += 1;
        }
        Ok(tuple_of(sorted))
    }));
    v.push(("Bitwise", "And", 0, false, |_, a| Ok(Value::Int(int(&a[0], "And", 0)? & int(&a[1], "And", 1)?))));
    v.push(("Bitwise", "Or", 0, false, |_, a| Ok(Value::Int(int(&a[0], "Or", 0)? | int(&a[1], "Or", 1)?))));
    v.push(("Bitwise", "Xor", 0, false, |_, a| Ok(Value::Int(int(&a[0], "Xor", 0)? ^ int(&a[1], "Xor", 1)?))));
    v
}

/// Replaces the TLA+ definitions of loaded community modules by their native implementations.
pub fn apply_overrides(loader: &Loader) {
    for (mname, op, ops, lazy, f) in overrides().into_iter().chain(crate::community::overrides()) {
        if let Some(m) = loader.modules.get(&name(mname)) {
            if let Some(Sym::Def(d)) = m.syms.get(name(op)) {
                d.builtin.set(Some(leak(Builtin { f: BFn::Native(f), ops, lazy, raw: false, arith: 0 })));
                crate::community::keep_definition(mname, op, d);
                if mname == "FiniteSetsExt" && (op == "Max" || op == "Min") {
                    let (loc, module) = crate::model::body_loc(Sym::Def(d));
                    CHOOSE_AT.with(|c| c.borrow_mut().insert(op, crate::model::loc_str(&loc, &module)));
                }
            }
        }
    }
}
