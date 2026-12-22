//! Runtime values. Functions are kept in canonical form: domain 1..n => Tuple, non-empty all-string
//! domain => Record, anything else => Fcn. Sets are an explicit sorted vector or a symbolic set.
use crate::ast::N;
use crate::eval::{ev, Closure, Ctx, DefRef, Lazy, LazyFcn, StateRef};
use crate::intern::*;
use std::cell::{Cell, OnceCell};
use std::cmp::Ordering;
use std::rc::Rc;

#[derive(Clone)]
pub enum Value {
    Undef,
    Bool(bool),
    Int(i64),
    Str(StrId),
    Model(StrId),
    Tuple(Rc<TupleV>),
    Record(Rc<RecordV>),
    Fcn(Rc<FcnV>),
    Set(Rc<SetV>),
    Closure(Rc<Closure>),
    DefRef(Rc<DefRef>),
    LazyFcn(Rc<LazyFcn>),
    Thunk(Rc<Lazy>),
}
impl Value {
    /// The word and mark of a tuple, record, function or set.
    #[inline(always)]
    pub fn meta(&self) -> Option<&Meta> {
        match self {
            Value::Tuple(t) => Some(&t.m),
            Value::Record(r) => Some(&r.m),
            Value::Fcn(f) => Some(&f.m),
            Value::Set(s) => Some(&s.m),
            _ => None,
        }
    }
}

/// What a tuple, record, function or set carries besides its parts. Composites put it first (`repr(C)`),
/// so `Value::meta` finds it at one offset whatever the kind.
#[derive(Clone, Default)]
pub struct Meta {
    /// the fingerprint word of the value (`value_word`; 0 = not computed yet)
    pub h: Cell<u64>,
    /// marks a node interned by `hashcons` (0 = not interned; see `hashcons::tag`)
    pub canon: Cell<u64>,
}
impl Meta {
    /// Forgets the word and the mark: the value was changed in place.
    #[inline]
    pub fn reset(&self) {
        self.h.set(0);
        self.canon.set(0);
    }
}

/// A sequence / tuple.
#[derive(Clone)]
#[repr(C)]
pub struct TupleV {
    pub m: Meta,
    pub e: Vec<Value>,
}
impl TupleV {
    #[inline]
    pub fn rc(e: Vec<Value>) -> Rc<TupleV> {
        Rc::new(TupleV { m: Meta::default(), e })
    }
}
impl std::ops::Deref for TupleV {
    type Target = Vec<Value>;
    #[inline]
    fn deref(&self) -> &Vec<Value> {
        &self.e
    }
}

#[derive(Clone)]
#[repr(C)]
pub struct RecordV {
    pub m: Meta,
    pub names: Rc<Vec<StrId>>, // sorted by string id
    pub vals: Vec<Value>,
}
impl RecordV {
    #[inline]
    pub fn new(names: Rc<Vec<StrId>>, vals: Vec<Value>) -> RecordV {
        RecordV { m: Meta::default(), names, vals }
    }
    #[inline]
    pub fn get(&self, name: StrId) -> Option<&Value> {
        self.names.iter().position(|n| *n == name).map(|i| &self.vals[i])
    }
}
#[derive(Clone)]
#[repr(C)]
pub struct FcnV {
    pub m: Meta,
    pub dom: Rc<Vec<Value>>, // sorted, deduplicated
    pub vals: Vec<Value>,
}
impl FcnV {
    #[inline]
    pub fn new(dom: Rc<Vec<Value>>, vals: Vec<Value>) -> FcnV {
        FcnV { m: Meta::default(), dom, vals }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Inf {
    Nat,
    Int,
    Real,
    String,
}

pub struct FilterSet {
    pub s: Rc<SetV>,
    pub node: N, // the SetFilter node
    pub ctx: Option<Rc<Ctx>>,
    pub cur: StateRef,
    pub nxt: Option<StateRef>,
}

pub enum SetK {
    Enum(Vec<Value>),
    /// An enumeration as it was made, not sorted: TLC sorts a set when it first needs its elements in
    /// order, and until then finds an element by testing each in turn for equality. Only what cannot
    /// be sorted, or what answers differently before it is (`uneven`), is kept this way
    /// (`set_as_made`); `elems()` sorts it, as for any other set that is not `Enum`.
    Raw(Vec<Value>),
    Interval(i64, i64),
    Subset(Rc<SetV>),
    FcnSet(Rc<SetV>, Rc<SetV>),
    RecSet(Rc<Vec<StrId>>, Vec<Rc<SetV>>),
    Cross(Vec<Rc<SetV>>),
    Seq(Rc<SetV>),
    Inf(Inf),
    Any,
    KSubset(i64, Rc<SetV>),
    // TLC's lazy SetCup / SetCap / SetDiff / SetPred values
    Cup(Rc<SetV>, Rc<SetV>),
    Cap(Rc<SetV>, Rc<SetV>),
    Diff(Rc<SetV>, Rc<SetV>),
    Union(Vec<Rc<SetV>>),
    Filter(Box<FilterSet>),
}

#[repr(C)]
pub struct SetV {
    pub m: Meta,
    pub k: SetK,
    /// made on first use: most sets are explicit and never the domain of a function, and the table of
    /// values keeps every one of those (88 bytes a set with both here, 56 with this)
    later: OnceCell<Box<Later>>,
}
/// What a set computes about itself once it is asked for.
#[derive(Default)]
struct Later {
    /// the elements of a set that is not explicit (`elems`)
    elems: OnceCell<Vec<Value>>,
    /// of the functions whose domain the set is (`fcn_shape`)
    shape: OnceCell<FcnShape>,
}

/// A pass over `SUBSET S` (`SetV::walk`) builds the set while S has at most this many elements and
/// makes the subsets one at a time beyond. Built, the 2^20 subsets of 20 elements take 0.3 GB and
/// half a second, and every further element doubles both; up to there the vector is affordable, and it
/// serves every later pass over the same set.
const KEPT_BASE: i64 = 20;
/// What needs the vector (`SetV::elems`) gets it for `SUBSET S` while S has at most this many elements.
const BUILT_BASE: usize = 26;

/// The elements of a set for one pass over them (`SetV::walk`).
pub enum Elems<'a> {
    /// of a set that is kept as a vector
    Kept(&'a [Value]),
    /// of a set of subsets that is not: made one at a time
    Made(Subsets<'a>),
}
impl Elems<'_> {
    /// Calls `f` with one element after the other until it returns true; whether it did. This is for
    /// the subsets that are made. The loop over the vector of a set that is kept stays where it was,
    /// in the caller: quantifiers over small sets are evaluated by the million, and a call per element
    /// costs them several percent.
    pub fn until(self, f: &mut dyn FnMut(&Value) -> R<bool>) -> R<bool> {
        match self {
            Elems::Kept(es) => {
                for x in es {
                    crate::eval::cancel_point()?; // anabasis
                    if f(x)? {
                        return Ok(true);
                    }
                }
            }
            Elems::Made(subsets) => {
                for x in subsets {
                    crate::eval::cancel_point()?; // anabasis
                    if f(&x)? {
                        return Ok(true);
                    }
                }
            }
        }
        Ok(false)
    }
}
/// The elements of a set by position (`SetV::by_index`): of a set of functions, a set of records and
/// a product, the position read with one digit for each component, the last changing fastest, which
/// is the order `compute` builds them in.
pub enum ByIndex<'a> {
    Interval(i64, usize),
    Kept(&'a [Value]),
    /// the subsets of a base, of one size or of all sizes (`walked_at`), and how many there are
    Subsets(&'a [Value], Option<usize>, usize),
    /// functions: the shape their domain gives them, its size, the range, and how many there are
    Fcns(&'a FcnShape, usize, Box<ByIndex<'a>>, usize),
    Recs(&'a Rc<Vec<StrId>>, Vec<ByIndex<'a>>, usize),
    Tuples(Vec<ByIndex<'a>>, usize),
}
impl ByIndex<'_> {
    pub fn len(&self) -> usize {
        match self {
            ByIndex::Kept(es) => es.len(),
            ByIndex::Interval(_, n) | ByIndex::Subsets(_, _, n) | ByIndex::Fcns(_, _, _, n) | ByIndex::Recs(_, _, n) | ByIndex::Tuples(_, n) => *n,
        }
    }
    pub fn get(&self, i: usize) -> Value {
        // one value of each component, from the last digit to the first
        fn digits<'b>(parts: impl DoubleEndedIterator<Item = &'b ByIndex<'b>> + ExactSizeIterator, mut i: usize) -> Vec<Value> {
            let mut vals = Vec::with_capacity(parts.len());
            for p in parts.rev() {
                vals.push(p.get(i % p.len()));
                i /= p.len();
            }
            vals.reverse();
            vals
        }
        match self {
            ByIndex::Interval(lo, _) => Value::Int(lo + i as i64),
            ByIndex::Kept(es) => es[i].clone(),
            ByIndex::Subsets(base, size, _) => SetV::walked_at(base, *size, i as u64),
            ByIndex::Fcns(shape, n, range, _) => shape.make(digits((0..*n).map(|_| &**range), i)),
            ByIndex::Recs(names, parts, _) => Value::Record(Rc::new(RecordV::new((*names).clone(), digits(parts.iter(), i)))),
            ByIndex::Tuples(parts, _) => Value::Tuple(TupleV::rc(digits(parts.iter(), i))),
        }
    }
}
/// The subsets of `base` (normalized) with `idx.len()` to `max` elements: by size, and those of one
/// size by index combinations in lexicographic order, which is the normalized order. `idx` is the
/// combination to give next, None after the last.
pub struct Subsets<'a> {
    base: &'a [Value],
    idx: Option<Vec<usize>>,
    max: usize,
}
impl<'a> Subsets<'a> {
    fn new(base: &'a [Value], min: usize, max: usize) -> Subsets<'a> {
        Subsets { base, idx: if min <= max && max <= base.len() { Some((0..min).collect()) } else { None }, max }
    }
}
impl Iterator for Subsets<'_> {
    type Item = Value;
    fn next(&mut self) -> Option<Value> {
        let ix = self.idx.as_mut()?;
        let v = SetV::of(ix.iter().map(|&i| self.base[i].clone()).collect());
        // the next combination: the last index that can still move goes up by one and those
        // after it follow it; when none can, the first combination of the next size
        let (n, k) = (self.base.len(), ix.len());
        match (0..k).rev().find(|&i| ix[i] < n - k + i) {
            Some(i) => {
                ix[i] += 1;
                for j in i + 1..k {
                    ix[j] = ix[j - 1] + 1;
                }
            }
            None if k < self.max => self.idx = Some((0..=k).collect()),
            None => self.idx = None,
        }
        Some(v)
    }
}

thread_local! {
    static EMPTY_TUPLE: Value = Value::Tuple(TupleV::rc(Vec::new()));
    static EMPTY_SET: Rc<SetV> = Rc::new(SetV::new(SetK::Enum(Vec::new())));
}
pub fn empty_tuple() -> Value {
    EMPTY_TUPLE.with(|v| v.clone())
}
pub fn empty_set() -> Rc<SetV> {
    EMPTY_SET.with(|v| v.clone())
}

impl SetV {
    pub fn new(k: SetK) -> SetV {
        SetV { m: Meta::default(), k, later: OnceCell::new() }
    }
    pub fn of(elems: Vec<Value>) -> Value {
        Value::Set(Rc::new(SetV::new(SetK::Enum(elems))))
    }
    /// The canonical shape of functions whose domain is this set (cached: it is shared by all such functions).
    pub fn fcn_shape(&self) -> R<&FcnShape> {
        if let Some(s) = self.later.get().and_then(|l| l.shape.get()) {
            return Ok(s);
        }
        let sh = FcnShape::of(self.elems()?);
        Ok(self.later().shape.get_or_init(|| sh))
    }
    fn later(&self) -> &Later {
        self.later.get_or_init(Default::default)
    }
    /// The elements of a set that is not explicit, once `elems` has made them.
    #[inline]
    fn cached(&self) -> Option<&Vec<Value>> {
        self.later.get()?.elems.get()
    }
    #[inline]
    pub fn reducible(&self) -> bool {
        matches!(self.k, SetK::Enum(_) | SetK::Raw(_) | SetK::Interval(..))
    }
    /// The elements of an enumeration that has not been sorted, in the order they were made in.
    #[inline]
    pub fn as_made(&self) -> Option<&[Value]> {
        match &self.k {
            SetK::Raw(e) if self.cached().is_none() => Some(e),
            _ => None,
        }
    }
    pub fn enumerable(&self) -> bool {
        match &self.k {
            SetK::Enum(_) | SetK::Raw(_) | SetK::Interval(..) => true,
            SetK::Subset(b) => b.enumerable(),
            // ([{} -> S] is {<<>>}, whatever S is; and a set of functions, of records or of tuples that
            // TLC finds empty without its elements is {}, whatever its other components are)
            SetK::FcnSet(d, r) => (d.enumerable() && (r.enumerable() || d.size().map_or(false, |n| n == 0))) || self.void() == Some(true),
            SetK::RecSet(_, s) | SetK::Cross(s) => s.iter().all(|x| x.enumerable()) || self.void() == Some(true),
            SetK::Seq(_) | SetK::Inf(_) | SetK::Any => false,
            SetK::KSubset(k, _) => *k == 0, // kSubset(0, S) = {{}} whatever S is
            SetK::Cup(a, b) => a.enumerable() && b.enumerable(),
            SetK::Cap(a, b) => a.enumerable() || b.enumerable(),
            SetK::Diff(a, _) => a.enumerable(),
            SetK::Union(ss) => ss.iter().all(|x| x.enumerable()),
            // (the base only has to be walked: a kSubset that is never enumerated will do)
            SetK::Filter(f) => f.s.enumerable() || matches!(&f.s.k, SetK::KSubset(_, b) if b.enumerable()),
        }
    }
    pub fn size(&self) -> R<i64> {
        Ok(match &self.k {
            SetK::Enum(e) => e.len() as i64,
            SetK::Interval(lo, hi) => (hi - lo + 1).max(0),
            SetK::Subset(b) => {
                let n = b.size()?;
                if n >= 62 { i64::MAX } else { 1i64 << n }
            }
            SetK::FcnSet(d, _) if d.enumerable() && d.size()? == 0 => 1,
            SetK::FcnSet(..) | SetK::RecSet(..) | SetK::Cross(_) if self.void() == Some(true) => 0,
            SetK::FcnSet(d, r) => {
                let (r, d) = (r.size()?, d.size()?);
                r.checked_pow(d.min(u32::MAX as i64) as u32).unwrap_or(i64::MAX)
            }
            SetK::RecSet(_, s) | SetK::Cross(s) => {
                let mut n: i64 = 1;
                for x in s {
                    n = n.saturating_mul(x.size()?);
                }
                n
            }
            SetK::KSubset(k, b) if *k > 0 && b.enumerable() => {
                // n choose k, through the short side of Pascal's triangle
                let n = b.size()? as i128;
                let k = (*k as i128).min(n - *k as i128);
                if k < 0 {
                    return Ok(0);
                }
                let mut c: i128 = 1;
                for i in 0..k {
                    c = c * (n - i) / (i + 1);
                    if c > i64::MAX as i128 {
                        return Ok(i64::MAX);
                    }
                }
                c as i64
            }
            _ => self.elems()?.len() as i64,
        })
    }
    /// The number of elements as TLC's `size()` counts them, in 31 bits and without building the set,
    /// or its error for a set it cannot count: an interval, a set of subsets, of functions, of
    /// records and a product each have their own words (two of them under an error code:
    /// `count_coded_err`), and Nat, Int, STRING, Seq(S) and Any are not counted (`no_size`). A set of
    /// functions with an empty domain, an empty range or a range of one element is counted without
    /// its domain. Any other set is counted as `size` counts it.
    pub fn counted(&self) -> R<i64> {
        let over = |coded: bool, sep: &str| {
            let msg = format!("Overflow when computing the number of elements in{}{}", sep, crate::pprint::ppr(&fmt_set(self)));
            if coded {
                count_coded_err(msg)
            } else {
                count_err(msg)
            }
        };
        let none = |s: &SetV| s.tlc_empty();
        let max = i32::MAX as i64;
        match &self.k {
            SetK::Interval(lo, hi) if hi - lo >= max => count_err(format!("Size of interval value exceeds the maximum representable size (32bits): {}..{}.", lo, hi)),
            SetK::Subset(b) => match b.counted()? {
                n if n >= 31 => over(true, ":\n"),
                n => Ok(1 << n),
            },
            SetK::FcnSet(d, r) => {
                if none(d)? {
                    return Ok(1);
                }
                if none(r)? {
                    return Ok(0);
                }
                let rs = r.counted()?;
                if rs == 1 {
                    return Ok(1);
                }
                let mut n: i64 = 1;
                for _ in 0..d.counted()? {
                    n *= rs;
                    if n > max {
                        return over(false, ":\n");
                    }
                }
                Ok(n)
            }
            SetK::RecSet(_, ss) | SetK::Cross(ss) => {
                if none(self)? {
                    return Ok(0);
                }
                let mut n: i64 = 1;
                for x in ss {
                    n *= x.counted()?;
                    if n > max {
                        return if matches!(self.k, SetK::Cross(_)) { over(false, " ") } else { over(true, ":\n") };
                    }
                }
                Ok(n)
            }
            SetK::Seq(_) | SetK::Inf(_) | SetK::Any => self.no_size(),
            _ => self.size(),
        }
    }
    /// The number of elements by which TLC decides to print a set of functions, of records or of
    /// tuples by its elements (fewer than 2000), counted as its toString counts them: a set of
    /// functions by the sizes of its domain and its range unless the domain is empty, the other two by
    /// the sizes of their components up to the first empty one.
    fn print_size(&self) -> R<i64> {
        let max = i32::MAX as i64;
        let mut n: i64 = 1;
        match &self.k {
            SetK::FcnSet(d, r) => {
                if !d.tlc_empty()? {
                    let (ds, rs) = (d.counted()?, r.counted()?);
                    let mut i = 0;
                    while i < ds && n <= max {
                        n *= rs;
                        i += 1;
                    }
                }
            }
            SetK::RecSet(_, ss) | SetK::Cross(ss) => {
                for x in ss {
                    let k = x.counted()?;
                    if k == 0 {
                        return Ok(0);
                    }
                    if n <= max {
                        n *= k;
                    }
                }
            }
            _ => n = self.counted()?,
        }
        Ok(n)
    }
    /// TLC's refusal to count an overridden value (UserValue.size), which a Java method reports wrapped.
    fn no_size<X>(&self) -> R<X> {
        count_err(format!("Attempted to compute the number of elements in the overridden value {}.", fmt_set(self)))
    }
    /// Is this one of the sets that TLC keeps as an overridden value (Nat, Int, Real, STRING, Seq(S),
    /// Any)? They are not Enumerable there: what enumerates a set made from one refuses in its own
    /// words when it meets one, and goes into any other set (whose own refusal is then the error).
    pub fn overridden(&self) -> bool {
        matches!(self.k, SetK::Seq(_) | SetK::Inf(_) | SetK::Any)
    }
    /// TLC's isEmpty (Value.isEmpty): a set of functions, of records or of tuples asks its components,
    /// in order, and is empty or not whatever the others are; Nat, Int, STRING, Seq(S) and SUBSET S are
    /// not empty; Any refuses; the other sets are enumerated.
    pub fn tlc_empty(&self) -> R<bool> {
        Ok(match &self.k {
            SetK::Enum(e) | SetK::Raw(e) => e.is_empty(),
            SetK::Interval(lo, hi) => {
                self.counted()?;
                hi < lo
            }
            SetK::FcnSet(d, r) => !d.tlc_empty()? && r.tlc_empty()?,
            SetK::RecSet(_, ss) | SetK::Cross(ss) => {
                for x in ss {
                    if x.tlc_empty()? {
                        return Ok(true);
                    }
                }
                false
            }
            SetK::Subset(_) | SetK::Seq(_) | SetK::Inf(_) => false,
            SetK::Any => return eval_err("Shouldn't call isEmpty() on value ANY".into()),
            SetK::KSubset(k, b) => *k < 0 || (b.tlc_finite()? && b.counted()? < *k),
            // (a union is asked for its first element, which its sides give without the others)
            SetK::Cup(a, b) if self.cached().is_none() && !a.overridden() && !b.overridden() => a.tlc_empty()? && b.tlc_empty()?,
            SetK::Union(ss) if self.cached().is_none() && !ss.iter().any(|x| x.overridden()) => {
                for x in ss {
                    if !x.tlc_empty()? {
                        return Ok(false);
                    }
                }
                true
            }
            SetK::Cup(..) | SetK::Cap(..) | SetK::Diff(..) | SetK::Union(_) | SetK::Filter(_) => self.elems()?.is_empty(),
        })
    }
    /// `tlc_empty` where it answers without an error and without enumerating a set that cannot be
    /// enumerated; None where it would fail. It decides that a set of functions, of records or of
    /// tuples whose other components cannot be enumerated is `enumerable`, because it is empty.
    pub fn void(&self) -> Option<bool> {
        match &self.k {
            SetK::Interval(lo, hi) if hi - lo < i32::MAX as i64 => Some(hi < lo),
            SetK::FcnSet(d, r) => match d.void()? {
                true => Some(false),
                false => r.void(),
            },
            SetK::RecSet(_, ss) | SetK::Cross(ss) => {
                for x in ss {
                    if x.void()? {
                        return Some(true);
                    }
                }
                Some(false)
            }
            SetK::Enum(e) | SetK::Raw(e) => Some(e.is_empty()),
            SetK::Subset(_) | SetK::Seq(_) | SetK::Inf(_) => Some(false),
            SetK::Any | SetK::Interval(..) => None,
            _ if self.enumerable() => self.tlc_empty().ok(),
            _ => None,
        }
    }
    /// TLC's isFinite. A set of functions with an empty domain, an empty range or a range of one
    /// element is finite, and so is a set of records or of tuples with an empty component, whatever
    /// the other components are; Seq(S) is finite only when S is empty. An intersection of two sets
    /// neither of which is finite, a difference of two sets that are not, and a filter of a set that
    /// is not, are refused. These refusals and those of the components are TLC's Assert.fail, which a
    /// Java method reports wrapped (`count_err`).
    pub fn tlc_finite(&self) -> R<bool> {
        let refused = |what: String| count_err(what);
        Ok(match &self.k {
            SetK::Enum(_) | SetK::Raw(_) | SetK::Interval(..) => true,
            SetK::Subset(b) => b.tlc_finite()?,
            SetK::FcnSet(d, r) => {
                // (emptiness is asked only of what is finite: Nat \ {0} would fail to answer it)
                let fd = d.tlc_finite()?;
                if fd && d.tlc_empty()? {
                    return Ok(true);
                }
                let fr = r.tlc_finite()?;
                if fr && r.tlc_empty()? {
                    return Ok(true);
                }
                if fd && fr {
                    return Ok(true);
                }
                fr && r.counted()? == 1
            }
            SetK::RecSet(_, ss) | SetK::Cross(ss) => {
                let mut all = true;
                for x in ss {
                    if x.tlc_finite()? {
                        if x.tlc_empty()? {
                            return Ok(true);
                        }
                    } else {
                        all = false;
                    }
                }
                all
            }
            SetK::Seq(b) => b.tlc_finite()? && b.tlc_empty()?,
            SetK::Inf(_) | SetK::Any => false,
            SetK::KSubset(k, b) => *k <= 0 || b.tlc_finite()?,
            SetK::Cup(a, b) => a.tlc_finite()? && b.tlc_finite()?,
            SetK::Cap(a, b) => {
                if !a.tlc_finite()? && !b.tlc_finite()? {
                    return refused(format!("Attempted to check if the set {}is finite.", crate::pprint::ppr(&fmt_set(self))));
                }
                true
            }
            SetK::Diff(a, b) => {
                if a.tlc_finite()? {
                    return Ok(true);
                }
                if !b.tlc_finite()? {
                    return refused(format!("Attempted to check if the set {}is finite.", crate::pprint::ppr(&fmt_set(self))));
                }
                false
            }
            SetK::Union(ss) => {
                for x in ss {
                    if !x.tlc_finite()? {
                        return Ok(false);
                    }
                }
                true
            }
            SetK::Filter(f) => {
                if !f.s.tlc_finite()? {
                    return refused(format!(
                        "Attempted to check if expression of form {{x \\in S : p(x)}} is a finite set, but cannot check if S:\n{}\nis finite.",
                        crate::pprint::ppr(&fmt_set(&f.s))
                    ));
                }
                true
            }
        })
    }
    /// A model value asked of a set that has none (ModelValue.modelValueMember): not an element when
    /// it is untyped, an error when it is typed.
    fn has_model(&self, m: StrId) -> R<bool> {
        if model_type(m).is_none() {
            return Ok(false);
        }
        eval_err(format!("Attempted to check if the typed model value {} is an element of\n{}", str_of(m), crate::pprint::ppr(&fmt_set(self))))
    }
    fn is_derived(&self) -> bool {
        matches!(self.k, SetK::Cup(..) | SetK::Cap(..) | SetK::Diff(..) | SetK::Union(_) | SetK::Filter(_))
    }
    pub fn contains(&self, v: &Value) -> R<bool> {
        match &self.k {
            SetK::Enum(e) => Ok(bsearch(e, v)?.is_some()),
            SetK::Interval(lo, hi) => match v {
                Value::Int(i) => Ok(i >= lo && i <= hi),
                _ => {
                    if hi < lo || matches!(v, Value::Model(m) if model_type(*m).is_none()) {
                        Ok(false)
                    } else {
                        eval_err(format!("Attempted to check if the value:\n{}\nis in the integer interval {}", fmt(v), fmt_set(self)))
                    }
                }
            },
            SetK::Subset(base) => {
                let s = match v {
                    Value::Set(s) => s,
                    _ => return eval_err(format!("Attempted to check if the non-set value:\n{}\nis in {}", fmt(v), fmt_set(self))),
                };
                if !s.enumerable() {
                    return eval_err("Attempted to check if a non-enumerable set is an element of SUBSET".into());
                }
                for x in s.elems()? {
                    if !base.contains(x)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            SetK::FcnSet(dom, rng) => {
                // the common shape, a function whose domain is literally the set's (scalars in the same
                // order), without building the domain as a set
                let same_dom = match (v, &dom.k) {
                    (Value::Fcn(f), SetK::Enum(e)) => f.dom.len() == e.len() && f.dom.iter().zip(e.iter()).all(|(x, y)| scalar_cmp(x, y) == Some(Ordering::Equal)),
                    (Value::Tuple(t), SetK::Interval(1, hi)) => t.len() as i64 == *hi,
                    _ => false,
                };
                if same_dom {
                    for x in fcn_values(v)? {
                        if !rng.contains(x)? {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
                let d = match domain_of(v) {
                    None => {
                        return match v {
                            Value::Model(m) => {
                                if model_type(*m).is_none() {
                                    Ok(false)
                                } else {
                                    eval_err(format!("Attempted to check if the typed model value {} is an element of\n{}", str_of(*m), fmt_set(self)))
                                }
                            }
                            Value::Set(_) | Value::Int(_) | Value::Bool(_) | Value::Str(_) | Value::Undef => {
                                eval_err(format!("Attempted to check if \n{}\nwhich is not a TLC function value, is in the set of functions:\n{}", fmt(v), fmt_set(self)))
                            }
                            // (TLC builds the function first, and refuses where it cannot)
                            Value::LazyFcn(f) => {
                                f.refusal(ev())?;
                                match f.force(ev())? {
                                    Value::LazyFcn(_) => Ok(false),
                                    g => self.contains(&g),
                                }
                            }
                            _ => Ok(false),
                        };
                    }
                    Some(d) => d,
                };
                // (TLC asks the set's domain to equal the function's, and the interval of a tuple to
                // equal the set's domain: the side asked decides the words of a refusal)
                let same = if dom.enumerable() || matches!(v, Value::Tuple(_)) { set_eq(&d, dom)? } else { set_eq(dom, &d)? };
                if !same {
                    return Ok(false);
                }
                for x in fcn_values(v)? {
                    if !rng.contains(x)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            SetK::RecSet(names, sets) => {
                // (SetOfRcdsValue.member: a record, which the empty tuple is, or a model value)
                let r = match v {
                    Value::Record(r) if r.names.len() == names.len() => r,
                    Value::Record(_) => return Ok(false),
                    Value::Tuple(t) if t.is_empty() => return Ok(false),
                    Value::Model(m) => return self.has_model(*m),
                    _ => return eval_err(format!("Attempted to check if non-record\n{}\nis in the set of records:\n{}", fmt(v), crate::pprint::ppr(&fmt_set(self)))),
                };
                for i in 0..names.len() {
                    if r.names[i] != names[i] || !sets[i].contains(&r.vals[i])? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            SetK::Cross(sets) => {
                // (SetOfTuplesValue.member: a tuple, a function whose keys are numbers, or a model value)
                let t = match v {
                    Value::Tuple(t) if t.len() == sets.len() => t,
                    Value::Tuple(_) => return Ok(false),
                    Value::Fcn(f) if f.dom.iter().all(|k| matches!(k, Value::Int(_))) => return Ok(false),
                    Value::Model(m) => return self.has_model(*m),
                    _ => return eval_err(format!("Attempted to check if non-tuple\n{}\nis in the set of tuples:\n{}", crate::pprint::pfmt(v), crate::pprint::ppr(&fmt_set(self)))),
                };
                for i in 0..sets.len() {
                    // (a number in an interval, the common case, without a call)
                    if let (SetK::Interval(lo, hi), Value::Int(x)) = (&sets[i].k, &t[i]) {
                        if x < lo || x > hi {
                            return Ok(false);
                        }
                        continue;
                    }
                    if !sets[i].contains(&t[i])? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            SetK::Seq(base) => {
                // (the Seq of TLC's Sequences module: a tuple or a model value)
                let t = match v {
                    Value::Tuple(t) => t,
                    Value::Model(m) => return self.has_model(*m),
                    _ => return eval_err(format!("Attempted to check if the value:\n{}\nis an element of {}.", crate::pprint::pfmt(v), crate::pprint::ppr(&fmt_set(self)))),
                };
                for x in t.iter() {
                    if !base.contains(x)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            SetK::Inf(kind) => {
                let ok = match (kind, v) {
                    (Inf::Nat, Value::Int(i)) => *i >= 0,
                    (Inf::Int, Value::Int(_)) | (Inf::Real, Value::Int(_)) | (Inf::String, Value::Str(_)) => true,
                    (_, Value::Model(m)) => return self.has_model(*m),
                    _ => return eval_err(format!("Attempted to check if the value:\n{}\nis an element of {}.", crate::pprint::ppr(&fmt(v)), fmt_set(self))),
                };
                Ok(ok)
            }
            SetK::Any => Ok(true),
            SetK::KSubset(k, base) => {
                let s = match v {
                    Value::Set(s) => s,
                    _ => return eval_err(format!("Attempted to check if the non-set value:\n{}\nis in {}", fmt(v), fmt_set(self))),
                };
                if !s.enumerable() {
                    return Ok(false);
                }
                let e = s.elems()?;
                if e.len() as i64 != *k {
                    return Ok(false);
                }
                for x in e {
                    if !base.contains(x)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            _ => {
                if let Some(c) = self.cached() {
                    return Ok(bsearch(c, v)?.is_some());
                }
                match &self.k {
                    // (TLC's ValueVec.search of a vector that is not sorted)
                    SetK::Raw(es) => {
                        for e in es {
                            if val_eq(e, v)? {
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    }
                    SetK::Cup(a, b) => Ok(a.contains(v)? || b.contains(v)?),
                    SetK::Cap(a, b) => Ok(a.contains(v)? && b.contains(v)?),
                    SetK::Diff(a, b) => Ok(a.contains(v)? && !b.contains(v)?),
                    SetK::Union(ss) => {
                        for x in ss {
                            if x.contains(v)? {
                                return Ok(true);
                            }
                        }
                        Ok(false)
                    }
                    SetK::Filter(f) => Ok(f.s.contains(v)? && ev().filter_test(f, v)?),
                    _ => unreachable!(),
                }
            }
        }
    }

    /// Normalized (sorted, duplicate-free) elements; fails if the set is not enumerable.
    pub fn elems(&self) -> R<&[Value]> {
        if let SetK::Enum(e) = &self.k {
            return Ok(e);
        }
        if let Some(c) = self.cached() {
            return Ok(c);
        }
        let v = self.compute()?;
        Ok(self.later().elems.get_or_init(|| v))
    }

    /// For a set of subsets too large to keep as a vector: the elements of its base and, when the
    /// subsets all have one size, that size. That is `SUBSET S` with more than `KEPT_BASE` elements in S,
    /// and a `kSubset(k, S)` that was not enumerated when it was made. None for a set that is kept.
    pub fn walked(&self) -> R<Option<(&[Value], Option<usize>)>> {
        if self.cached().is_none() {
            match &self.k {
                SetK::Subset(b) if b.enumerable() && b.size()? > KEPT_BASE => {
                    // (TLC counts the base before it goes through its subsets)
                    b.counted()?;
                    return Ok(Some((b.elems()?, None)));
                }
                SetK::KSubset(k, b) if *k > 0 && b.enumerable() => {
                    // TLC counts the subsets in 63 bits and enumerates at most 2^31 - 1 of them
                    // (SubsetValue.numberOfKElements, KElementEnumerator); these are its words
                    let n = self.size()?;
                    if n == i64::MAX {
                        return eval_err(format!("k={} and n={}", k, b.size()?));
                    }
                    if n > i32::MAX as i64 {
                        return eval_err("Subset too large.".into());
                    }
                    return Ok(Some((b.elems()?, Some(usize::try_from(*k).unwrap_or(usize::MAX)))));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// Is this a set that is only ever walked, because `elems` cannot build it? (What is wrong with
    /// such a set is left for the walk to report.)
    pub fn never_built(&self) -> bool {
        self.cached().is_none()
            && match &self.k {
                SetK::Subset(b) => b.enumerable() && matches!(b.size(), Ok(n) if n > BUILT_BASE as i64),
                SetK::KSubset(k, b) => *k > 0 && b.enumerable(),
                _ => false,
            }
    }
    /// The filter, when this is a filter that has not been enumerated of a set that is never built.
    pub fn unbuilt_filter(&self) -> Option<&FilterSet> {
        match &self.k {
            SetK::Filter(f) if self.cached().is_none() && f.s.never_built() => Some(f),
            _ => None,
        }
    }
    /// Does enumerating this set take a pass over a set that is never built, through a filter of it?
    /// Such a pass is long and may end at TLC's bound on what a filter keeps, so what can answer without
    /// the elements does not ask for them: a function over such a set stays lazy, as in TLC, and an
    /// intersection enumerates its other side. (The cases are those of `compute`; a base that is such
    /// a pass itself is seen before its size is asked for.)
    pub fn long_pass(&self) -> bool {
        self.cached().is_none()
            && match &self.k {
                SetK::Filter(f) => f.s.long_pass() || f.s.never_built(),
                SetK::Subset(a) | SetK::Diff(a, _) => a.long_pass(),
                SetK::Cup(a, b) | SetK::FcnSet(a, b) => a.long_pass() || b.long_pass(),
                SetK::Cap(a, b) => (!a.enumerable() || a.long_pass()) && (!b.enumerable() || b.long_pass()),
                SetK::RecSet(_, ss) | SetK::Cross(ss) | SetK::Union(ss) => ss.iter().any(|x| x.long_pass()),
                _ => false,
            }
    }

    /// The element at position `at` of a pass over the subsets of `base` (those of `size` elements, or
    /// all of them: `walked`), without the pass: for each place in turn, the first index that leaves
    /// more combinations than are still to be skipped. There are fewer than 2^31 subsets.
    pub fn walked_at(base: &[Value], size: Option<usize>, mut at: u64) -> Value {
        fn choose(n: usize, k: usize) -> u64 {
            (0..k.min(n - k)).fold(1, |c, i| c * (n - i) as u64 / (i as u64 + 1))
        }
        let n = base.len();
        // of all subsets, the smaller come first
        let mut k = size.unwrap_or(0);
        while size.is_none() && at >= choose(n, k) {
            at -= choose(n, k);
            k += 1;
        }
        let mut out = Vec::with_capacity(k);
        let mut i = 0;
        for left in (0..k).rev() {
            // the combinations with index i in this place
            while at >= choose(n - i - 1, left) {
                at -= choose(n - i - 1, left);
                i += 1;
            }
            out.push(base[i].clone());
            i += 1;
        }
        SetV::of(out)
    }

    /// The elements by their position in the normalized order (`elems`), for what takes a few of them:
    /// a set of functions, a set of records, a product and a set of subsets are not built for it, as
    /// TLC does not build the first three to draw an element (SetOfFcnsOrRcdsValue.SubsetEnumerator).
    /// None for a set with 2^31 elements or more, which TLC does not count, and for one this cannot
    /// index: the caller then builds the set, and reports what is wrong with it if it cannot.
    pub fn by_index(&self) -> Option<ByIndex<'_>> {
        if let Some(c) = self.cached() {
            return Some(ByIndex::Kept(c));
        }
        let len = |s: &SetV| s.size().ok().filter(|n| *n <= i32::MAX as i64).map(|n| n as usize);
        // a component: indexed in its turn, or built as `compute` builds it
        fn part(s: &Rc<SetV>) -> Option<ByIndex<'_>> {
            match s.by_index() {
                Some(ix) => Some(ix),
                None => s.elems().ok().map(ByIndex::Kept),
            }
        }
        Some(match &self.k {
            SetK::Enum(e) => ByIndex::Kept(e),
            SetK::Interval(lo, hi) => ByIndex::Interval(*lo, (hi - lo + 1).max(0) as usize),
            SetK::Subset(b) if b.enumerable() => ByIndex::Subsets(b.elems().ok()?, None, len(self)?),
            SetK::KSubset(..) => match self.walked().ok()? {
                Some((b, k)) => ByIndex::Subsets(b, k, len(self)?),
                None => return None,
            },
            SetK::FcnSet(d, r) if self.enumerable() => {
                let n = len(self)?;
                ByIndex::Fcns(d.fcn_shape().ok()?, d.size().ok()? as usize, Box::new(part(r)?), n)
            }
            SetK::RecSet(_, ss) | SetK::Cross(ss) if self.enumerable() => {
                let n = len(self)?;
                let parts = ss.iter().map(part).collect::<Option<Vec<_>>>()?;
                match &self.k {
                    SetK::RecSet(names, _) => ByIndex::Recs(names, parts, n),
                    _ => ByIndex::Tuples(parts, n),
                }
            }
            _ => return None,
        })
    }

    /// The elements in normalized order, for one pass over them. A set that is not kept (`walked`) is
    /// not built: its elements are made one at a time, in the order `elems` would have them, as TLC's
    /// SubsetValue.elementsNormalized and KElementEnumerator make them. Fails as `elems` does when the
    /// set, or the base of such a set, cannot be enumerated; the pass itself cannot fail.
    #[inline(always)]
    pub fn walk(&self) -> R<Elems<'_>> {
        match &self.k {
            SetK::Subset(_) | SetK::KSubset(..) => self.walk_subsets(),
            _ => Ok(Elems::Kept(self.elems()?)),
        }
    }
    fn walk_subsets(&self) -> R<Elems<'_>> {
        Ok(match self.walked()? {
            Some((b, None)) => Elems::Made(Subsets::new(b, 0, b.len())),
            Some((b, Some(k))) => Elems::Made(Subsets::new(b, k, k)),
            None => Elems::Kept(self.elems()?),
        })
    }

    /// The number of elements `compute` is about to build for this set of functions, set of records or
    /// product (`what`), from the sizes of its components and before any of them is enumerated; None
    /// when a component has no size (enumerating it then reports that). More than 50 million is an
    /// error, in the words TLC has from a million on (it builds these sets element by element, and
    /// TLCGlobals.setBound is the most it keeps: ValueVec.addElement).
    fn enum_size(&self) -> R<Option<usize>> {
        match self.size() {
            Ok(n) if n > 50_000_000 => bound_err(),
            Ok(n) => Ok(Some(n as usize)),
            Err(_) => Ok(None),
        }
    }

    fn compute(&self) -> R<Vec<Value>> {
        /// Calls `emit` with every index vector below `lens`, the last index fastest (none is 0).
        fn odometer(lens: &[usize], mut emit: impl FnMut(&[usize])) {
            let mut idx = vec![0usize; lens.len()];
            loop {
                emit(&idx);
                let mut k = lens.len();
                loop {
                    if k == 0 {
                        return;
                    }
                    k -= 1;
                    idx[k] += 1;
                    if idx[k] < lens[k] {
                        break;
                    }
                    idx[k] = 0;
                }
            }
        }
        match &self.k {
            SetK::Enum(_) => unreachable!(),
            SetK::Raw(es) => tlc_sort(es.clone()).map_err(|(e, _)| e),
            SetK::Interval(lo, hi) => {
                // (2^31 integers or more: TLC's error, where the vector would be 32 GB)
                self.counted()?;
                Ok((*lo..=*hi).map(Value::Int).collect())
            }
            SetK::Subset(base) => {
                // TLC counts the subsets before it builds them (SubsetValue.toSetEnum), and does
                // not count those of 31 elements or more
                if base.enumerable() || base.overridden() {
                    self.counted()?;
                }
                let b = base.elems()?;
                let n = b.len();
                if n > BUILT_BASE {
                    return eval_err(format!("Attempted to enumerate SUBSET of a set with {} elements; this is too large.", n));
                }
                let mut out: Vec<Value> = Vec::with_capacity(1usize << n);
                // by size, then lexicographic: this is the normalized set order
                out.extend(Subsets::new(b, 0, n));
                Ok(out)
            }
            SetK::FcnSet(dom, rng) => {
                if self.starts_empty()? {
                    return Ok(vec![]);
                }
                self.enum_size()?;
                let d = dom.elems()?;
                if d.is_empty() {
                    // (the one function with no argument, whatever the range, which may be too large to build)
                    return Ok(vec![dom.fcn_shape()?.make(vec![])]);
                }
                let r = rng.elems()?;
                let n = d.len();
                if r.is_empty() {
                    return Ok(if n == 0 { vec![empty_tuple()] } else { vec![] });
                }
                let total = (r.len() as f64).powi(n as i32);
                let mut out = Vec::with_capacity(total as usize);
                let shape = dom.fcn_shape()?;
                odometer(&vec![r.len(); n], |idx| out.push(shape.make(idx.iter().map(|&i| r[i].clone()).collect())));
                Ok(out) // odometer order over normalized components is already the normalized order
            }
            SetK::RecSet(names, sets) => {
                if self.starts_empty()? {
                    return Ok(vec![]);
                }
                let total = self.enum_size()?;
                if total == Some(0) {
                    return Ok(vec![]);
                }
                let mut es = Vec::with_capacity(sets.len());
                for s in sets {
                    es.push(s.elems()?);
                }
                let mut out = Vec::with_capacity(total.unwrap_or(0));
                if es.iter().any(|e| e.is_empty()) {
                    return Ok(out);
                }
                let lens: Vec<usize> = es.iter().map(|e| e.len()).collect();
                odometer(&lens, |idx| out.push(Value::Record(Rc::new(RecordV::new(names.clone(), idx.iter().enumerate().map(|(k, &i)| es[k][i].clone()).collect())))));
                Ok(out) // odometer order over normalized components is already the normalized order
            }
            SetK::Cross(sets) => {
                if self.starts_empty()? {
                    return Ok(vec![]);
                }
                let total = self.enum_size()?;
                if total == Some(0) {
                    return Ok(vec![]);
                }
                let mut es = Vec::with_capacity(sets.len());
                for s in sets {
                    es.push(s.elems()?);
                }
                let mut out = Vec::with_capacity(total.unwrap_or(0));
                if es.iter().any(|e| e.is_empty()) {
                    return Ok(out);
                }
                let lens: Vec<usize> = es.iter().map(|e| e.len()).collect();
                odometer(&lens, |idx| out.push(Value::Tuple(TupleV::rc(idx.iter().enumerate().map(|(k, &i)| es[k][i].clone()).collect()))));
                Ok(out)
            }
            SetK::Seq(base) => eval_err(format!("Attempted to enumerate the non-enumerable set Seq({}).", fmt_set(base))),
            SetK::Inf(_) => eval_err(format!("Attempted to enumerate the non-enumerable set {}.", fmt_set(self))),
            SetK::KSubset(0, _) => Ok(vec![Value::Set(empty_set())]),
            SetK::Any | SetK::KSubset(..) => eval_err(format!("Attempted to enumerate a non-enumerable set ({}).", fmt_set(self))),
            SetK::Cup(a, b) => {
                if !(a.enumerable() && b.enumerable()) {
                    return self.not_enum();
                }
                let mut out = a.elems()?.to_vec();
                out.extend_from_slice(b.elems()?);
                sort_dedup(out)
            }
            SetK::Cap(a, b) => {
                // (of two sets that can be enumerated, not the one that takes a pass over a set never built)
                // (and as TLC, which intersects an enumeration or an interval with the other side when
                // it meets one: Reducible.cap)
                let (x, y) = if !a.reducible() && b.reducible() {
                    (b, a)
                } else if a.enumerable() && !(b.enumerable() && a.long_pass()) {
                    (a, b)
                } else if b.enumerable() {
                    (b, a)
                } else {
                    return self.not_enum();
                };
                let mut out = Vec::new();
                for e in x.elems()? {
                    if y.contains(e)? {
                        out.push(e.clone());
                    }
                }
                sort_dedup(out)
            }
            SetK::Diff(a, b) => {
                if !a.enumerable() {
                    return self.not_enum();
                }
                let mut out = Vec::new();
                for e in a.elems()? {
                    if !b.contains(e)? {
                        out.push(e.clone());
                    }
                }
                sort_dedup(out)
            }
            SetK::Union(ss) => {
                if !self.enumerable() {
                    return self.not_enum();
                }
                let mut out = Vec::new();
                for x in ss {
                    out.extend_from_slice(x.elems()?);
                }
                sort_dedup(out)
            }
            SetK::Filter(f) => {
                if !self.enumerable() {
                    return self.not_enum();
                }
                sort_dedup(ev().filter_elems(f)?)
            }
        }
    }
    /// TLC's refusal to enumerate this union, intersection, difference, UNION or filter, which is not
    /// `enumerable`. TLC goes into a side that is a set of its own kind (Nat \ {0} in Nat \ {0} \cup {1}),
    /// whose refusal is then the error, and refuses in this set's words at Nat, Int, STRING, Seq(S) or
    /// Any (`overridden`); an Assert.fail there, which a Java method reports wrapped (`count_err`).
    fn not_enum<X>(&self) -> R<X> {
        let p = |s: &SetV| crate::pprint::ppr(&fmt_set(s));
        let msg = match &self.k {
            SetK::Cup(a, b) => {
                if !a.overridden() && !b.overridden() {
                    a.elems()?;
                    b.elems()?;
                }
                format!("Attempted to enumerate S \\cup T when S:\n{}\nand T:\n{}\nare not both enumerable", p(a), p(b))
            }
            SetK::Cap(a, b) => {
                if !a.overridden() {
                    a.elems()?;
                } else if !b.overridden() {
                    b.elems()?;
                }
                format!("Attempted to enumerate S \\cap T when neither S:\n{}\nnor T:\n{}\nis enumerable", p(a), p(b))
            }
            SetK::Diff(a, _) => {
                if !a.overridden() {
                    a.elems()?;
                }
                format!("Attempted to enumerate S \\ T when S:\n{}\nis not enumerable.", p(a))
            }
            SetK::Union(ss) => {
                for x in ss {
                    if !x.overridden() {
                        x.elems()?;
                    }
                }
                "Attempted to enumerate UNION(s), but some element of s is nonenumerable.".to_string()
            }
            SetK::Filter(f) => {
                if !f.s.overridden() {
                    f.s.elems()?;
                }
                format!("Attempted to enumerate {{ x \\in S : p(x) }} when S:\n{}\nis not enumerable", p(&f.s))
            }
            _ => format!("Attempted to enumerate a non-enumerable set ({}).", self.desc()),
        };
        count_err(msg)
    }
    /// What TLC's enumeration of a set of functions, of records or of tuples does before its first
    /// element (SetOfFcnsValue.elements and its Enumerator, and those of the other two): true when the
    /// set is empty (`tlc_empty`), which is asked first; else, for a set that is not `enumerable`, the
    /// refusal of the first component it cannot enumerate, in this set's words where that component is
    /// Nat, Int, STRING, Seq(S) or Any and in the component's own otherwise.
    fn starts_empty(&self) -> R<bool> {
        if self.void() == Some(true) {
            return Ok(true);
        }
        if self.enumerable() {
            return Ok(false);
        }
        if self.tlc_empty()? {
            return Ok(true);
        }
        let p = |s: &SetV| crate::pprint::ppr(&fmt_set(s));
        match &self.k {
            SetK::FcnSet(d, r) => {
                if d.overridden() {
                    return count_err(format!("Attempted to enumerate a set of the form [D -> R],but the domain D:\n{}\ncannot be enumerated.", p(d)));
                }
                if !d.elems()?.is_empty() {
                    if r.overridden() {
                        return count_err(format!("Attempted to enumerate a set of the form [D -> R],but the range R:\n{}\ncannot be enumerated.", p(r)));
                    }
                    r.elems()?;
                }
            }
            SetK::RecSet(names, ss) => {
                for (x, n) in ss.iter().zip(names.iter()) {
                    if x.overridden() {
                        return count_err(format!(
                            "Attempted to enumerate a set of the form [l1 : v1, ..., ln : vn],\nbut can't enumerate the value of the `{}' field:\n{}",
                            str_of(*n),
                            p(x)
                        ));
                    }
                    if x.elems()?.is_empty() {
                        return Ok(true);
                    }
                }
            }
            SetK::Cross(ss) => {
                for (i, x) in ss.iter().enumerate() {
                    if x.overridden() {
                        return count_err(format!("Attempted to enumerate a set of the form s1 \\X s2 ... \\X sn,\nbut can't enumerate s{}:\n{}", i, p(x)));
                    }
                    if x.elems()?.is_empty() {
                        return Ok(true);
                    }
                }
            }
            _ => {}
        }
        Ok(false)
    }
    fn desc(&self) -> String {
        match &self.k {
            SetK::Cup(a, b) => format!("{} \\cup {}", fmt_set(a), fmt_set(b)),
            SetK::Cap(a, b) => format!("{} \\cap {}", fmt_set(a), fmt_set(b)),
            SetK::Diff(a, b) => format!("{} \\ {}", fmt_set(a), fmt_set(b)),
            SetK::Filter(f) => format!("{{x \\in {} : ...}}", fmt_set(&f.s)),
            SetK::Union(_) => "UNION ...".to_string(),
            _ => fmt_set(self),
        }
    }
}

// ---- kinds, comparison, equality ----
// TLC compares and tests equality from the left: `a.compareTo(b)` and `a.equals(b)` are methods of the
// class of `a`, and what `b` may be, and the words of the refusal, are that class's (TLC_NOTES 1.1 to
// 1.3). `compare(a, b)` and `val_eq(a, b)` are those two calls, so the order of the arguments matters
// where one of the two classes accepts the other and not the other way round (a tuple and a record).
/// TLC's refusal to compare (`eq`: to test the equality of) `a` with a value its class does not accept.
#[cold]
fn kind_fail<X>(a: &Value, b: &Value, eq: bool) -> R<X> {
    use crate::pprint::pfmt;
    let op = if eq { "check equality of" } else { "compare" };
    let kind = match a {
        Value::Bool(_) => "boolean",
        Value::Int(_) => "integer",
        Value::Str(_) => "string",
        Value::Set(_) => return eval_err(format!("Attempted to {} the set {} with the value:\n{}", op, pfmt(a), pfmt(b))),
        Value::Record(_) => return eval_err(format!("Attempted to {} record:\n{}\nwith non-record\n{}", op, pfmt(a), pfmt(b))),
        Value::Tuple(_) | Value::Fcn(_) => return eval_err(format!("Attempted to {} the function {} with the value:\n{}", op, pfmt(a), pfmt(b))),
        _ => return eval_err(format!("Attempted to {} {} with {}", op, fmt(a), fmt(b))),
    };
    // (BoolValue.equals has words of its own)
    let op = if eq && kind == "boolean" { "compare equality of" } else { op };
    eval_err(format!("Attempted to {} {} {} with non-{}:\n{}", op, kind, pfmt(a), kind, pfmt(b)))
}
#[cold]
fn cmp_fail<X>(a: &Value, b: &Value) -> R<X> {
    kind_fail(a, b, false)
}
#[cold]
fn eq_fail<X>(a: &Value, b: &Value) -> R<X> {
    kind_fail(a, b, true)
}
/// A key that is not a number where TLC compares the keys of a function with `1..n`, the domain of a
/// tuple (FcnRcdValue.compareTo and equals with a domain kept as an interval).
#[cold]
fn key_fail<X>(k: &Value, eq: bool, colon: bool) -> R<X> {
    eval_err(format!("Attempted to compare {} with non-integer{}\n{}.", if eq { "an integer" } else { "integer" }, if colon { ":" } else { "" }, crate::pprint::pfmt(k)))
}


/// The model value `m` compared with `o` (`left`: `m.compareTo(o)`; otherwise `o` is not a model value
/// and its class asks `m`, ModelValue.modelValueCompareTo).
fn model_cmp(m: StrId, o: &Value, left: bool) -> R<Ordering> {
    if let Value::Model(x) = o {
        if m != *x && any_typed() {
            if let (Some(t1), Some(t2)) = (model_type(m), model_type(*x)) {
                if t1 != t2 {
                    return eval_err(format!("Attempted to compare the differently-typed model values {} and {}", str_of(m), str_of(*x)));
                }
            }
        }
        return Ok(m.0.cmp(&x.0));
    }
    if any_typed() && model_type(m).is_some() {
        return eval_err(format!("Attempted to compare the typed model value {} and {}non-model value\n{}", str_of(m), if left { "" } else { "the " }, crate::pprint::pfmt(o)));
    }
    Ok(Ordering::Less) // an untyped model value is smaller than every non-model value
}

/// Total order used for set normalization. Mirrors TLC's compareTo.
#[inline]
pub fn compare(a: &Value, b: &Value) -> R<Ordering> {
    match scalar_cmp(a, b) {
        Some(c) => Ok(c),
        None => compare_composite(a, b),
    }
}
/// `compare` past two scalars of one kind (also for a caller that has looked with `scalar_cmp` itself, as
/// the binary searches do: `compare` would look again). This only tells the kind of pair: two tuples
/// and two records (the keys of functions, the elements of sets) are what a search compares most, and
/// each has a function that calls nothing while the elements are scalars, so that it needs no frame.
/// Never inlined: as a part of `bsearch` it cost every search over scalars 20% more instructions.
#[inline(never)]
pub fn compare_composite(a: &Value, b: &Value) -> R<Ordering> {
    match (a, b) {
        (Value::Tuple(x), Value::Tuple(y)) => tuple_cmp(x, y),
        (Value::Record(x), Value::Record(y)) => record_cmp(x, y),
        _ => compare_rest(a, b),
    }
}
#[inline(never)]
fn tuple_cmp(x: &Rc<TupleV>, y: &Rc<TupleV>) -> R<Ordering> {
    if Rc::ptr_eq(x, y) {
        return Ok(Ordering::Equal);
    }
    if x.len() != y.len() {
        return Ok(x.len().cmp(&y.len()));
    }
    vals_cmp(&x.e, &y.e)
}
#[inline(never)]
fn record_cmp(x: &Rc<RecordV>, y: &Rc<RecordV>) -> R<Ordering> {
    if Rc::ptr_eq(x, y) {
        return Ok(Ordering::Equal);
    }
    let n = x.names.len();
    if n != y.names.len() {
        return Ok(n.cmp(&y.names.len()));
    }
    if !Rc::ptr_eq(&x.names, &y.names) {
        for i in 0..n {
            if x.names[i] != y.names[i] {
                return Ok(x.names[i].0.cmp(&y.names[i].0));
            }
        }
    }
    vals_cmp(&x.vals, &y.vals)
}
/// Two vectors of one length, element by element.
#[inline(always)]
fn vals_cmp(x: &[Value], y: &[Value]) -> R<Ordering> {
    for (i, (p, q)) in x.iter().zip(y).enumerate() {
        match scalar_cmp(p, q) {
            Some(Ordering::Equal) => {}
            Some(c) => return Ok(c),
            None => return vals_cmp_from(x, y, i),
        }
    }
    Ok(Ordering::Equal)
}
/// `vals_cmp` from element `from`, which is not a pair of scalars.
#[inline(never)]
fn vals_cmp_from(x: &[Value], y: &[Value], from: usize) -> R<Ordering> {
    for (p, q) in x[from..].iter().zip(&y[from..]) {
        let c = compare(p, q)?;
        if c != Ordering::Equal {
            return Ok(c);
        }
    }
    Ok(Ordering::Equal)
}
fn compare_rest(a: &Value, b: &Value) -> R<Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Ok(x.cmp(y)),
        (Value::Str(x), Value::Str(y)) => Ok(x.0.cmp(&y.0)),
        (Value::Bool(x), Value::Bool(y)) => Ok(x.cmp(y)),
        (Value::Model(m), _) => model_cmp(*m, b, true),
        (_, Value::Model(m)) => Ok(model_cmp(*m, a, false)?.reverse()),
        (Value::Int(_), _) | (Value::Str(_), _) | (Value::Bool(_), _) => cmp_fail(a, b),
        (Value::Set(x), Value::Set(y)) => {
            if let (SetK::Inf(i), SetK::Inf(j)) = (&x.k, &y.k) {
                return Ok((*i as u8).cmp(&(*j as u8)));
            }
            if matches!(x.k, SetK::Inf(_)) || matches!(y.k, SetK::Inf(_)) {
                let (u, o) = if matches!(x.k, SetK::Inf(_)) { (x, y) } else { (y, x) };
                return eval_err(format!("Attempted to compare overridden value {} with non-overridden value:\n{}", fmt_set(u), fmt_set(o)));
            }
            if Rc::ptr_eq(x, y) {
                return Ok(Ordering::Equal);
            }
            // TLC (KSubsetValue.compareTo): k-subsets of the same infinite base are ordered by k
            if let (SetK::KSubset(k1, b1), SetK::KSubset(k2, b2)) = (&x.k, &y.k) {
                if let (SetK::Inf(i), SetK::Inf(j)) = (&b1.k, &b2.k) {
                    if i == j && k1 != k2 {
                        return Ok(k1.cmp(k2));
                    }
                }
            }
            let (x, y) = (x.elems()?, y.elems()?);
            if x.len() != y.len() {
                return Ok(x.len().cmp(&y.len()));
            }
            for i in 0..x.len() {
                let c = compare(&x[i], &y[i])?;
                if c != Ordering::Equal {
                    return Ok(c);
                }
            }
            Ok(Ordering::Equal)
        }
        (Value::Set(_), _) => cmp_fail(a, b),
        (Value::Tuple(x), Value::Tuple(y)) => tuple_cmp(x, y),
        (Value::Record(x), Value::Record(y)) => record_cmp(x, y),
        (Value::Tuple(_) | Value::Record(_) | Value::Fcn(_), Value::Tuple(_) | Value::Record(_) | Value::Fcn(_)) => fcn_cmp(a, b),
        _ => cmp_fail(a, b),
    }
}

/// A tuple, a record and a function of another form, two of different forms (TLC_NOTES 1.2). A record
/// compares with records only, and the empty tuple is one. A tuple compares as the function on `1..n`:
/// by size, then key by key, and a key that is not a number is an error. A function and a record
/// compare by size, then key by key, then value by value.
///
/// Which of TLC's classes made a value is not kept, and the same tuple, record or function made by
/// `[x \in S |-> e]` over an enumerated `S`, or by `:>`, is a function with its keys listed, which
/// compares with any other such function key by key. Where that answers and the form taken here
/// refuses, TLC answers for some spellings, so the answer is given (`fcn_listed_cmp`).
fn fcn_cmp(a: &Value, b: &Value) -> R<Ordering> {
    fcn_form_cmp(a, b).or_else(|e| fcn_listed_cmp(a, b).map_err(|_| e))
}
/// Two functions with their keys listed (FcnRcdValue.compareTo): by size, then key by key, then
/// value by value.
fn fcn_listed_cmp(a: &Value, b: &Value) -> R<Ordering> {
    let (da, db) = (domain_elems(a)?, domain_elems(b)?);
    if da.len() != db.len() {
        return Ok(da.len().cmp(&db.len()));
    }
    for i in 0..da.len() {
        let c = compare(&da[i], &db[i])?;
        if c != Ordering::Equal {
            return Ok(c);
        }
    }
    let (va, vb) = (fcn_values(a)?, fcn_values(b)?);
    for i in 0..va.len() {
        let c = compare(&va[i], &vb[i])?;
        if c != Ordering::Equal {
            return Ok(c);
        }
    }
    Ok(Ordering::Equal)
}
fn fcn_form_cmp(a: &Value, b: &Value) -> R<Ordering> {
    let (va, vb) = (fcn_values(a)?, fcn_values(b)?);
    if matches!(a, Value::Record(_)) {
        return if vb.is_empty() { Ok(Ordering::Greater) } else { cmp_fail(a, b) };
    }
    if va.len() != vb.len() {
        return Ok(va.len().cmp(&vb.len()));
    }
    let tuple = matches!(a, Value::Tuple(_));
    if tuple || matches!(b, Value::Tuple(_)) {
        for (i, k) in domain_elems(if tuple { b } else { a })?.iter().enumerate() {
            let Value::Int(k) = k else {
                return key_fail(k, false, tuple);
            };
            if *k != i as i64 + 1 {
                let c = k.cmp(&(i as i64 + 1));
                return Ok(if tuple { c.reverse() } else { c });
            }
        }
    } else {
        let (da, db) = (domain_elems(a)?, domain_elems(b)?);
        for i in 0..da.len() {
            let c = compare(&da[i], &db[i])?;
            if c != Ordering::Equal {
                return Ok(c);
            }
        }
    }
    for i in 0..va.len() {
        let c = compare(&va[i], &vb[i])?;
        if c != Ordering::Equal {
            return Ok(c);
        }
    }
    Ok(Ordering::Equal)
}
/// `fcn_cmp` for equality (the equals methods of the same classes).
fn fcn_eq(a: &Value, b: &Value) -> R<bool> {
    fcn_form_eq(a, b).or_else(|e| fcn_listed_eq(a, b).map_err(|_| e))
}
fn fcn_listed_eq(a: &Value, b: &Value) -> R<bool> {
    let (da, db) = (domain_elems(a)?, domain_elems(b)?);
    if da.len() != db.len() {
        return Ok(false);
    }
    for i in 0..da.len() {
        if !val_eq(&da[i], &db[i])? {
            return Ok(false);
        }
    }
    let (va, vb) = (fcn_values(a)?, fcn_values(b)?);
    for i in 0..va.len() {
        if !val_eq(&va[i], &vb[i])? {
            return Ok(false);
        }
    }
    Ok(true)
}
fn fcn_form_eq(a: &Value, b: &Value) -> R<bool> {
    let (va, vb) = (fcn_values(a)?, fcn_values(b)?);
    if matches!(a, Value::Record(_)) {
        return if vb.is_empty() { Ok(false) } else { eq_fail(a, b) };
    }
    if va.len() != vb.len() {
        return Ok(false);
    }
    let tuple = matches!(a, Value::Tuple(_));
    if tuple || matches!(b, Value::Tuple(_)) {
        for (i, k) in domain_elems(if tuple { b } else { a })?.iter().enumerate() {
            match k {
                Value::Int(k) if *k == i as i64 + 1 => {}
                Value::Int(_) => return Ok(false),
                _ => return key_fail(k, true, true),
            }
        }
    } else {
        let (da, db) = (domain_elems(a)?, domain_elems(b)?);
        for i in 0..da.len() {
            if !val_eq(&da[i], &db[i])? {
                return Ok(false);
            }
        }
    }
    for i in 0..va.len() {
        if !val_eq(&va[i], &vb[i])? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `model_cmp` for equality (ModelValue.equals and modelValueEquals).
fn model_eq(m: StrId, o: &Value, left: bool) -> R<bool> {
    if let Value::Model(x) = o {
        if m == *x {
            return Ok(true);
        }
        if let (Some(t1), Some(t2)) = (model_type(m), model_type(*x)) {
            if t1 != t2 {
                return eval_err(format!("Attempted to check equality of the differently-typed model values {} and {}", str_of(m), str_of(*x)));
            }
        }
        return Ok(false);
    }
    if model_type(m).is_some() {
        let the = if left { "" } else { "the " };
        return eval_err(format!("Attempted to check equality of {}typed model value {} and {}non-model value\n{}", the, str_of(m), the, crate::pprint::pfmt(o)));
    }
    Ok(false)
}

#[inline]
pub fn val_eq(a: &Value, b: &Value) -> R<bool> {
    match scalar_cmp(a, b) {
        Some(c) => Ok(c == Ordering::Equal),
        None => val_eq_composite(a, b),
    }
}
/// `val_eq` past two scalars of one kind.
fn val_eq_composite(a: &Value, b: &Value) -> R<bool> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Ok(x == y),
        (Value::Str(x), Value::Str(y)) => Ok(x == y),
        (Value::Bool(x), Value::Bool(y)) => Ok(x == y),
        (Value::Model(m), _) => model_eq(*m, b, true),
        (_, Value::Model(m)) => model_eq(*m, a, false),
        (Value::Int(_) | Value::Str(_) | Value::Bool(_) | Value::Undef, _) => eq_fail(a, b),
        (_, Value::Int(_) | Value::Str(_) | Value::Bool(_) | Value::Undef) => eq_fail(a, b),
        (Value::Set(x), Value::Set(y)) => set_eq(x, y),
        (Value::Set(_), _) => eq_fail(a, b),
        (Value::Tuple(x), Value::Tuple(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            if x.len() != y.len() {
                return Ok(false);
            }
            for i in 0..x.len() {
                if !val_eq(&x[i], &y[i])? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Value::Record(x), Value::Record(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            let n = x.names.len();
            if n != y.names.len() {
                return Ok(false);
            }
            if !Rc::ptr_eq(&x.names, &y.names) && x.names[..] != y.names[..] {
                return Ok(false);
            }
            for i in 0..n {
                if !val_eq(&x.vals[i], &y.vals[i])? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Value::Fcn(x), Value::Fcn(y)) => {
            if Rc::ptr_eq(x, y) {
                return Ok(true);
            }
            let n = x.dom.len();
            if n != y.dom.len() {
                return Ok(false);
            }
            if !Rc::ptr_eq(&x.dom, &y.dom) {
                for i in 0..n {
                    if !val_eq(&x.dom[i], &y.dom[i])? {
                        return Ok(false);
                    }
                }
            }
            for i in 0..n {
                if !val_eq(&x.vals[i], &y.vals[i])? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        (Value::Tuple(_) | Value::Record(_) | Value::Fcn(_), Value::Tuple(_) | Value::Record(_) | Value::Fcn(_)) => fcn_eq(a, b),
        (Value::Closure(x), Value::Closure(y)) if Rc::ptr_eq(x, y) => Ok(true),
        (Value::DefRef(x), Value::DefRef(y)) if Rc::ptr_eq(x, y) => Ok(true),
        (Value::LazyFcn(x), Value::LazyFcn(y)) if Rc::ptr_eq(x, y) => Ok(true),
        // (TLC builds a function it compares, and refuses where it cannot)
        (Value::LazyFcn(x), _) | (Value::Tuple(_) | Value::Record(_) | Value::Fcn(_), Value::LazyFcn(x)) => {
            x.refusal(ev())?;
            if let Value::LazyFcn(y) = b {
                y.refusal(ev())?;
            }
            eq_fail(a, b)
        }
        _ => eq_fail(a, b),
    }
}

/// TLC's equals of two sets one of which is not `enumerable`, asked of the left one. Nat, Int, STRING,
/// Seq(S) and Any compare as values (UserValue.compareTo). Two sets of functions, of records or of
/// tuples are decided by emptiness first and then by their components (SetOfFcnsValue.equals and
/// those of the other two), so `[Nat -> {1}] = [Nat -> {1}]` without either set's elements. Any other
/// set is enumerated (convertAndCache), and then so is the right one (SetEnumValue.equals), each with
/// TLC's refusal if it cannot be; the right one may not be an overridden value.
fn set_eq_unbuilt(a: &Rc<SetV>, b: &Rc<SetV>) -> R<bool> {
    let p = |s: &SetV| crate::pprint::ppr(&fmt_set(s));
    if a.overridden() {
        if !b.overridden() {
            return eval_err(format!("Attempted to compare overridden value {} with non-overridden value:\n{}", p(a), p(b)));
        }
        return match (&a.k, &b.k) {
            (SetK::Inf(x), SetK::Inf(y)) if x == y => Ok(true),
            // (Nat and Int compare with each other only)
            (SetK::Inf(Inf::Nat | Inf::Int), SetK::Inf(Inf::Nat | Inf::Int)) => Ok(false),
            // (Sequences.compareTo compares the ranges)
            (SetK::Seq(x), SetK::Seq(y)) => Ok(compare(&Value::Set(x.clone()), &Value::Set(y.clone()))? == Ordering::Equal),
            _ => eval_err(format!("Attempted to compare {} with the value\n{}", if matches!(a.k, SetK::Any) { "ANY".into() } else { p(a) }, p(b))),
        };
    }
    match (&a.k, &b.k) {
        (SetK::FcnSet(d1, r1), SetK::FcnSet(d2, r2)) => {
            let (u1, u2) = (d1.tlc_empty()?, d2.tlc_empty()?);
            if u1 || u2 {
                return Ok(u1 == u2);
            }
            let (e1, e2) = (r1.tlc_empty()?, r2.tlc_empty()?);
            if e1 || e2 {
                return Ok(e1 == e2);
            }
            Ok(set_eq(d1, d2)? && set_eq(r1, r2)?)
        }
        (SetK::RecSet(_, s1), SetK::RecSet(_, s2)) | (SetK::Cross(s1), SetK::Cross(s2)) => {
            if a.tlc_empty()? {
                return b.tlc_empty();
            }
            if b.tlc_empty()? || s1.len() != s2.len() {
                return Ok(false);
            }
            if let (SetK::RecSet(n1, _), SetK::RecSet(n2, _)) = (&a.k, &b.k) {
                if n1 != n2 {
                    return Ok(false);
                }
            }
            for (x, y) in s1.iter().zip(s2.iter()) {
                if !set_eq(x, y)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => {
            let x = a.elems()?;
            if b.overridden() {
                return eval_err(format!("Attempted to check equality of the set {} with the value:\n{}", crate::pprint::pfmt(&SetV::of(x.to_vec())), p(b)));
            }
            let y = b.elems()?;
            if x.len() != y.len() {
                return Ok(false);
            }
            for i in 0..x.len() {
                if !val_eq(&x[i], &y[i])? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
}

pub fn set_eq(a: &Rc<SetV>, b: &Rc<SetV>) -> R<bool> {
    if Rc::ptr_eq(a, b) {
        return Ok(true);
    }
    if let (SetK::Interval(l1, h1), SetK::Interval(l2, h2)) = (&a.k, &b.k) {
        let (s1, s2) = ((h1 - l1 + 1).max(0), (h2 - l2 + 1).max(0));
        return Ok(s1 == s2 && (s1 == 0 || l1 == l2));
    }
    // SUBSET A = SUBSET B exactly when A = B: no need to build either (they may be too large to)
    if let (SetK::Subset(x), SetK::Subset(y)) = (&a.k, &b.k) {
        return set_eq(x, y);
    }
    let (ea, eb) = (a.enumerable(), b.enumerable());
    if !ea || !eb {
        // TLC (KSubsetValue.equals): two non-empty k-subset values are equal iff k and the base sets are
        if let (SetK::KSubset(k1, b1), SetK::KSubset(k2, b2)) = (&a.k, &b.k) {
            if *k1 > 0 && *k2 > 0 {
                return Ok(k1 == k2 && set_eq(b1, b2)?);
            }
        }
        return set_eq_unbuilt(a, b);
    }
    let (x, y) = (a.elems()?, b.elems()?);
    if x.len() != y.len() {
        return Ok(false);
    }
    for i in 0..x.len() {
        if !val_eq(&x[i], &y[i])? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `compare` for two scalars of the same kind, without a call; None for everything else.
#[inline(always)]
pub fn scalar_cmp(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Str(x), Value::Str(y)) => Some(x.0.cmp(&y.0)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Model(x), Value::Model(y)) if !any_typed() => Some(x.0.cmp(&y.0)),
        _ => None,
    }
}

pub fn bsearch(arr: &[Value], v: &Value) -> R<Option<usize>> {
    // A number among numbers, a model value among model values, a string among strings: the keys of
    // most functions and the elements of most sets, searched without telling the kinds of the two
    // values at each step. Among values of one such kind any search gives the same answer; at an
    // element of another kind the search starts again below, with the steps of TLC's.
    macro_rules! among {
        ($kind:ident, $x:expr) => {{
            let (mut lo, mut hi) = (0isize, arr.len() as isize - 1);
            while lo <= hi {
                let mid = (lo + hi) >> 1;
                let Value::$kind(y) = &arr[mid as usize] else {
                    return bsearch_any(arr, v);
                };
                match y.cmp($x) {
                    Ordering::Equal => return Ok(Some(mid as usize)),
                    Ordering::Less => lo = mid + 1,
                    Ordering::Greater => hi = mid - 1,
                }
            }
            Ok(None)
        }};
    }
    match v {
        Value::Int(x) => among!(Int, x),
        Value::Model(x) if !any_typed() => among!(Model, x),
        Value::Str(x) => among!(Str, x),
        _ => bsearch_any(arr, v),
    }
}
/// `bsearch` of the tuple of the numbers `key` with the steps of `bsearch_any`, where every element it
/// meets is a tuple of as many numbers (compared then as `tuple_cmp` compares them). None: it met
/// another element, and the general search has to answer.
#[inline]
pub fn bsearch_ints(arr: &[Value], key: &[i64]) -> Option<Option<usize>> {
    let (mut lo, mut hi) = (0, arr.len());
    while lo < hi {
        let mid = (lo + hi) >> 1;
        let Value::Tuple(e) = &arr[mid] else { return None };
        if e.len() != key.len() {
            return None;
        }
        let mut o = Ordering::Equal;
        for (k, x) in key.iter().zip(e.iter()) {
            let Value::Int(x) = x else { return None };
            o = k.cmp(x);
            if o != Ordering::Equal {
                break;
            }
        }
        match o {
            Ordering::Equal => return Some(Some(mid)),
            Ordering::Greater => lo = mid + 1,
            Ordering::Less => hi = mid,
        }
    }
    Some(None)
}
/// The search among values of any kinds, with the steps of TLC's search of a sorted set
/// (ValueVec.search) and each comparison asked of `v`, as TLC asks it: where values of several kinds
/// lie together, which of them the search meets, and from which side, decides whether it answers.
fn bsearch_any(arr: &[Value], v: &Value) -> R<Option<usize>> {
    macro_rules! search {
        ($cmp:expr) => {{
            let (mut lo, mut hi) = (0, arr.len());
            while lo < hi {
                let mid = (lo + hi) >> 1;
                match $cmp(&arr[mid])? {
                    Ordering::Equal => return Ok(Some(mid)),
                    Ordering::Greater => lo = mid + 1,
                    Ordering::Less => hi = mid,
                }
            }
            Ok(None)
        }};
    }
    // (a value that is no scalar is never compared as one)
    if matches!(v, Value::Int(_) | Value::Str(_) | Value::Bool(_) | Value::Model(_)) {
        search!(|e| compare(v, e))
    } else {
        search!(|e| compare_composite(v, e))
    }
}

/// `bsearch` of the record with the sorted field names `names` and the values `vals` in `arr`, without
/// making it: the steps of `bsearch_any`, with the comparisons of `record_cmp`. None when an element it
/// meets is not a record, or two values it compares are not scalars, for the general search to answer.
pub fn bsearch_record(arr: &[Value], names: &[StrId], vals: &[Value]) -> Option<Option<usize>> {
    let (mut lo, mut hi) = (0, arr.len());
    while lo < hi {
        let mid = (lo + hi) >> 1;
        let Value::Record(y) = &arr[mid] else { return None };
        let mut c = names.len().cmp(&y.names.len());
        if c == Ordering::Equal {
            if let Some(i) = (0..names.len()).find(|&i| names[i] != y.names[i]) {
                c = names[i].0.cmp(&y.names[i].0);
            }
        }
        if c == Ordering::Equal {
            for (p, q) in vals.iter().zip(&y.vals) {
                c = scalar_cmp(p, q)?;
                if c != Ordering::Equal {
                    break;
                }
            }
        }
        match c {
            Ordering::Equal => return Some(Some(mid)),
            Ordering::Greater => lo = mid + 1,
            Ordering::Less => hi = mid,
        }
    }
    Some(None)
}

/// Stable sort with a fallible comparator: the first comparison error is reported.
pub fn try_sort_by<T>(a: &mut [T], mut f: impl FnMut(&T, &T) -> R<Ordering>) -> R<()> {
    let mut error: Option<Box<Fail>> = None;
    a.sort_by(|x, y| {
        if error.is_some() {
            return Ordering::Equal;
        }
        match f(x, y) {
            Ok(o) => o,
            Err(e) => {
                error = Some(e);
                Ordering::Equal
            }
        }
    });
    match error {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

pub fn sort_dedup(a: Vec<Value>) -> R<Vec<Value>> {
    sort_or_keep(a, false).map_err(|(e, _)| e.unwrap())
}
/// `sort_dedup`, which gives the elements back as they were when they cannot be sorted, with TLC's
/// error. `made`: they are those of a set TLC makes without sorting it, and are also given back, with
/// no error, when the set answers differently before it is sorted (`uneven`).
///
/// Whether elements can be sorted depends on which pairs the sort compares. Numbers, strings and
/// Booleans among themselves, and model values where none is typed, always can. Others are sorted in
/// any way, and only when that fails, or when the elements are `uneven`, in TLC's way (`tlc_sort`), which
/// then decides.
fn sort_or_keep(a: Vec<Value>, made: bool) -> Result<Vec<Value>, (Option<Box<Fail>>, Vec<Value>)> {
    if a.len() < 2 {
        return Ok(a);
    }
    let (mut sorted, mut alike) = (true, true);
    for i in 1..a.len() {
        match compare(&a[i - 1], &a[i]) {
            Ok(Ordering::Less) => {}
            Ok(_) => {
                sorted = false;
                break;
            }
            Err(_) => return sort_uneven(a, made),
        }
        alike &= std::mem::discriminant(&a[i - 1]) == std::mem::discriminant(&a[i]);
    }
    // (in order and of one kind, model values aside: most sets, kept as they are without a second look)
    if sorted && alike && !matches!(a[0], Value::Model(_)) {
        return Ok(a);
    }
    if sorted {
        // (which of a tuple, a record, a function and a model value there are: see `uneven`)
        let mut forms = 0u8;
        for x in &a {
            forms |= match x {
                Value::Tuple(_) => 1,
                Value::Record(_) => 2,
                Value::Fcn(_) => 4,
                Value::Model(_) => 8,
                _ => 0,
            };
        }
        if (forms & 7).count_ones() > 1 || (forms & 8 != 0 && uneven(&a)) {
            return sort_uneven(a, made);
        }
        return Ok(a);
    }
    if !a.iter().all(|x| scalar_cmp(&a[0], x).is_some()) {
        if uneven(&a) {
            return sort_uneven(a, made);
        }
        let kept = a.clone();
        return match sort_any(a) {
            Ok(a) => Ok(a),
            Err(_) => sort_uneven(kept, made),
        };
    }
    sort_any(a).map_err(|e| (Some(e), Vec::new()))
}
fn sort_any(mut a: Vec<Value>) -> R<Vec<Value>> {
    // anabasis: a large set (the symmetry group of several interchangeable sets) takes seconds to
    // sort; a deadline stops it (see `Host::cancelled`)
    if a.len() > 256 && crate::eval::cancel_enabled() {
        try_sort_by(&mut a, |x, y| {
            crate::eval::cancel_point()?;
            compare(x, y)
        })?;
    } else {
        try_sort_by(&mut a, compare)?;
    }
    let mut out: Vec<Value> = Vec::with_capacity(a.len());
    for v in a {
        if let Some(last) = out.last() {
            if compare(last, &v)? == Ordering::Equal {
                continue;
            }
        }
        out.push(v);
    }
    Ok(out)
}
fn sort_uneven(a: Vec<Value>, made: bool) -> Result<Vec<Value>, (Option<Box<Fail>>, Vec<Value>)> {
    if made && uneven(&a) {
        return Err((None, a));
    }
    tlc_sort(a).map_err(|(e, a)| (Some(e), a))
}
/// Whether an element can meet one it does not compare with while others are found or passed
/// without an error, so that the order of the elements, and whether TLC has sorted them, decide what
/// a search answers: two of a tuple, a record and a function of another form, or a typed model value
/// beside anything but a model value of its type. (Only the elements themselves are looked at, not
/// their parts.)
fn uneven(a: &[Value]) -> bool {
    let typed = any_typed();
    let (mut forms, mut ty, mut other) = (0u8, None, false);
    for x in a {
        match x {
            Value::Tuple(_) => forms |= 1,
            Value::Record(_) => forms |= 2,
            Value::Fcn(_) => forms |= 4,
            Value::Model(m) if typed => match (model_type(*m), ty) {
                (None, _) => other = true,
                (t, None) => ty = t,
                (t, _) => other |= t != ty,
            },
            _ => other = true,
        }
    }
    forms.count_ones() > 1 || (ty.is_some() && (other || forms != 0))
}
/// TLC's sort of the elements of a set (ValueVec.sort): each element in turn is put among those before
/// it by a binary search, and one equal to an element met there is dropped. The same comparisons in
/// the same order, so the same error, which comes with the elements as they were.
fn tlc_sort(a: Vec<Value>) -> Result<Vec<Value>, (Box<Fail>, Vec<Value>)> {
    let mut out: Vec<Value> = Vec::with_capacity(a.len());
    for (i, x) in a.iter().enumerate() {
        if i == 0 {
            out.push(x.clone());
            continue;
        }
        let (mut c, mut at, mut lo, mut hi) = (Ordering::Equal, 0, 0, out.len());
        while lo < hi {
            at = lo + ((hi - lo) >> 1);
            c = match compare(x, &out[at]) {
                Ok(c) => c,
                Err(e) => return Err((e, a)),
            };
            match c {
                Ordering::Equal => break,
                Ordering::Less => hi = at,
                Ordering::Greater => lo = at + 1,
            }
        }
        match c {
            Ordering::Equal => {}
            Ordering::Less => out.insert(at, x.clone()),
            Ordering::Greater => out.insert(at + 1, x.clone()),
        }
    }
    Ok(out)
}
pub fn mk_set(elems: Vec<Value>) -> R<Value> {
    Ok(SetV::of(sort_dedup(elems)?))
}
/// The set of `{e1, ..., en}` and of `{e : x \in S}`, which TLC makes without sorting it. It is sorted
/// here as every set is, unless it cannot be or answers differently before it is: then it is kept
/// as it was made (`SetK::Raw`).
pub fn set_as_made(elems: Vec<Value>) -> Value {
    match sort_or_keep(elems, true) {
        Ok(e) => SetV::of(e),
        Err((_, e)) => raw_set(e),
    }
}
/// `v \in {e1, ..., en}` with the elements as the enumeration has them: TLC has just made the set and
/// has not sorted it, so it tests each element in turn for equality (ValueVec.search).
pub fn in_as_made(es: &[Value], v: &Value) -> R<bool> {
    for e in es {
        if val_eq(e, v)? {
            return Ok(true);
        }
    }
    Ok(false)
}
/// A set kept as it was made (one of fewer than two elements is sorted as it is).
fn raw_set(elems: Vec<Value>) -> Value {
    if elems.len() < 2 {
        return SetV::of(elems);
    }
    Value::Set(Rc::new(SetV::new(SetK::Raw(elems))))
}
/// `a \cup b` (`op` 0), `a \cap b` (1) and `a \ b` (2) where one of the two is an enumeration that has
/// not been sorted, as TLC's SetEnumValue makes them (cup, cap, diff): from the elements of the one
/// in their order, with the other asked for each, and not sorted either. None: for the general code.
pub fn op_as_made(op: u8, a: &Rc<SetV>, b: &Rc<SetV>) -> Option<R<Value>> {
    let keep = |es: &[Value], of: &Rc<SetV>, by: &Rc<SetV>, want: bool| -> R<Value> {
        let mut out = Vec::with_capacity(es.len());
        for e in es {
            if by.contains(e)? == want {
                out.push(e.clone());
            }
        }
        Ok(if out.len() == es.len() { Value::Set(of.clone()) } else { raw_set(out) })
    };
    match (op, a.as_made(), b.as_made()) {
        (0, Some(es), _) if b.reducible() => Some((|| {
            // (the other set is enumerated, so sorted, and what it adds comes after)
            let mut out = es.to_vec();
            for e in b.elems()? {
                if !a.contains(e)? {
                    out.push(e.clone());
                }
            }
            Ok(if out.len() == es.len() { Value::Set(a.clone()) } else { raw_set(out) })
        })()),
        (0, Some(_), _) => Some(Ok(Value::Set(Rc::new(SetV::new(SetK::Cup(a.clone(), b.clone())))))),
        // (the union with the empty set is the other set as it is)
        (0, None, Some(_)) if matches!(&a.k, SetK::Enum(e) if e.is_empty()) || matches!(&a.k, SetK::Interval(lo, hi) if hi < lo) => Some(Ok(Value::Set(b.clone()))),
        (1, Some(es), _) => Some(keep(es, a, b, true)),
        (1, None, Some(es)) if !a.reducible() => Some(keep(es, b, a, true)),
        (2, Some(es), _) => Some(keep(es, a, b, false)),
        _ => None,
    }
}

// ---- functions ----
/// The canonical shape of a function with a given (sorted, duplicate-free) domain.
pub enum FcnShape {
    Empty,
    Tuple,
    Record(Rc<Vec<StrId>>),
    Fcn(Rc<Vec<Value>>),
}
impl FcnShape {
    pub fn of(dom: &[Value]) -> FcnShape {
        let n = dom.len();
        if n == 0 {
            return FcnShape::Empty;
        }
        match &dom[0] {
            Value::Int(1) => {
                if dom.iter().enumerate().all(|(i, d)| matches!(d, Value::Int(x) if *x == i as i64 + 1)) {
                    return FcnShape::Tuple;
                }
            }
            Value::Str(_) => {
                if dom.iter().all(|d| matches!(d, Value::Str(_))) {
                    return FcnShape::Record(Rc::new(dom.iter().map(|d| if let Value::Str(s) = d { *s } else { unreachable!() }).collect()));
                }
            }
            _ => {}
        }
        FcnShape::Fcn(Rc::new(dom.to_vec()))
    }
    /// As `of`, taking the domain: a function that is neither a tuple nor a record keeps the vector.
    pub fn of_owned(dom: Vec<Value>) -> FcnShape {
        match dom.first() {
            None => FcnShape::Empty,
            Some(Value::Int(1)) | Some(Value::Str(_)) => match FcnShape::of(&dom) {
                FcnShape::Fcn(_) => FcnShape::Fcn(Rc::new(dom)),
                sh => sh,
            },
            _ => FcnShape::Fcn(Rc::new(dom)),
        }
    }
    pub fn make(&self, vals: Vec<Value>) -> Value {
        match self {
            FcnShape::Empty => empty_tuple(),
            FcnShape::Tuple => Value::Tuple(TupleV::rc(vals)),
            FcnShape::Record(names) => Value::Record(Rc::new(RecordV::new(names.clone(), vals))),
            FcnShape::Fcn(dom) => Value::Fcn(Rc::new(FcnV::new(dom.clone(), vals))),
        }
    }
}
/// Build a function from a sorted, deduplicated domain and parallel values, in canonical form.
pub fn make_fcn(dom: &[Value], vals: Vec<Value>) -> Value {
    FcnShape::of(dom).make(vals)
}
/// As `make_fcn`, for a domain the caller no longer needs.
pub fn make_fcn_owned(dom: Vec<Value>, vals: Vec<Value>) -> Value {
    FcnShape::of_owned(dom).make(vals)
}
/// Build from unsorted pairs (the first of equal keys wins).
pub fn make_fcn_from_pairs(mut pairs: Vec<(Value, Value)>) -> R<Value> {
    // already strictly increasing (the usual case: pairs derived from a sorted domain): nothing to sort
    let mut sorted = true;
    for i in 1..pairs.len() {
        let c = match scalar_cmp(&pairs[i - 1].0, &pairs[i].0) {
            Some(c) => c,
            None => compare_composite(&pairs[i - 1].0, &pairs[i].0).unwrap_or(Ordering::Equal), // a failure is reported by the sort
        };
        if c != Ordering::Less {
            sorted = false;
            break;
        }
    }
    if sorted {
        let (dom, vals): (Vec<Value>, Vec<Value>) = pairs.into_iter().unzip();
        return Ok(make_fcn_owned(dom, vals));
    }
    try_sort_by(&mut pairs, |x, y| compare(&x.0, &y.0))?;
    let mut dom: Vec<Value> = Vec::with_capacity(pairs.len());
    let mut vals: Vec<Value> = Vec::with_capacity(pairs.len());
    for (d, v) in pairs {
        if let Some(last) = dom.last() {
            if compare(last, &d)? == Ordering::Equal {
                continue;
            }
        }
        dom.push(d);
        vals.push(v);
    }
    Ok(make_fcn(&dom, vals))
}
/// The function with the pairs of two functions, given their domains (sorted, as every domain is) and
/// values, where the first one's value stands for a key of both: what `make_fcn_from_pairs` makes of the
/// first one's pairs followed by the second's, in one merging pass instead of a sort. Only when every key
/// is an integer or every key is a string, whose order cannot fail; None otherwise.
pub fn make_fcn_merged(d0: &[Value], v0: &[Value], d1: &[Value], v1: &[Value]) -> Option<Value> {
    let ints = matches!(d0.first()?, Value::Int(_));
    if !d0.iter().chain(d1).all(|k| if ints { matches!(k, Value::Int(_)) } else { matches!(k, Value::Str(_)) }) {
        return None;
    }
    let mut dom: Vec<Value> = Vec::with_capacity(d0.len() + d1.len());
    let mut vals: Vec<Value> = Vec::with_capacity(d0.len() + d1.len());
    let (mut i, mut j) = (0, 0);
    while i < d0.len() && j < d1.len() {
        let c = scalar_cmp(&d0[i], &d1[j])?;
        if c == Ordering::Greater {
            dom.push(d1[j].clone());
            vals.push(v1[j].clone());
        } else {
            dom.push(d0[i].clone());
            vals.push(v0[i].clone());
            i += 1;
        }
        j += (c != Ordering::Less) as usize;
    }
    dom.extend_from_slice(&d0[i..]);
    vals.extend_from_slice(&v0[i..]);
    dom.extend_from_slice(&d1[j..]);
    vals.extend_from_slice(&v1[j..]);
    Some(make_fcn_owned(dom, vals))
}
pub fn make_record(names: &[StrId], vals: Vec<Value>) -> Value {
    let mut idx: Vec<usize> = (0..names.len()).collect();
    idx.sort_by_key(|&i| names[i].0);
    let mut slots: Vec<Option<Value>> = vals.into_iter().map(Some).collect();
    Value::Record(Rc::new(RecordV::new(Rc::new(idx.iter().map(|&i| names[i]).collect()), idx.iter().map(|&i| slots[i].take().unwrap()).collect())))
}
pub fn is_fcn(v: &Value) -> bool {
    matches!(v, Value::Tuple(_) | Value::Record(_) | Value::Fcn(_))
}
pub fn domain_elems(f: &Value) -> R<std::borrow::Cow<'_, [Value]>> {
    use std::borrow::Cow;
    match f {
        Value::Tuple(t) => Ok(Cow::Owned((1..=t.len() as i64).map(Value::Int).collect())),
        Value::Record(r) => Ok(Cow::Owned(r.names.iter().map(|n| Value::Str(*n)).collect())),
        Value::Fcn(f) => Ok(Cow::Borrowed(&f.dom[..])),
        _ => eval_err(format!("Attempted to compute the domain of the non-function value:\n{}", fmt(f))),
    }
}
pub fn domain_of(f: &Value) -> Option<Rc<SetV>> {
    match f {
        Value::Tuple(t) => Some(Rc::new(SetV::new(SetK::Interval(1, t.len() as i64)))),
        Value::Record(r) => Some(Rc::new(SetV::new(SetK::Enum(r.names.iter().map(|n| Value::Str(*n)).collect())))),
        Value::Fcn(f) => Some(Rc::new(SetV::new(SetK::Enum(f.dom.to_vec())))),
        _ => None,
    }
}
pub fn fcn_values(f: &Value) -> R<&[Value]> {
    match f {
        Value::Tuple(t) => Ok(t),
        Value::Record(r) => Ok(&r.vals),
        Value::Fcn(f) => Ok(&f.vals),
        _ => eval_err(format!("Attempted to apply a function operation to the non-function value:\n{}", fmt(f))),
    }
}

// ---- hashing ----
/// 64-bit fingerprint hasher (folded-multiply mixing). Equal values (as decided by `val_eq`) hash equally
/// because every value is hashed in its canonical form.
pub struct Hasher {
    h: u64,
}
const K1: u64 = 0x9E37_79B9_7F4A_7C15;
const K2: u64 = 0xD6E8_FEB8_6659_FD93;
impl Hasher {
    pub fn new() -> Hasher {
        Hasher { h: 0x243F_6A88_85A3_08D3 }
    }
    #[inline]
    pub fn add(&mut self, x: u64) {
        let m = ((self.h ^ x) as u128).wrapping_mul(K2 as u128);
        self.h = ((m as u64) ^ ((m >> 64) as u64)).wrapping_add(K1);
    }
    /// Composite values are hashed once: the result is cached in the value and mixed into the enclosing
    /// hash as a single word (unchanged parts of a state are shared between states, so most of a state is
    /// never re-hashed).
    #[inline]
    pub fn value(&mut self, v: &Value) -> R<()> {
        let w = value_word(v)?;
        self.add(w);
        Ok(())
    }
    #[inline]
    pub fn finish(&self) -> u64 {
        let mut h = self.h;
        h ^= h >> 32;
        h = h.wrapping_mul(0xD6E8_FEB8_6659_FD93);
        h ^= h >> 32;
        h = h.wrapping_mul(0xD6E8_FEB8_6659_FD93);
        h ^= h >> 32;
        h
    }
}
// The words of composite values are sums (mod 2^64) of one term per element, so that the word of a
// value changed in a few places is the old word with those terms replaced (`stepcache::delta_word`):
// - a function (tuple, record or function, whichever its domain makes it: the word does not depend on
//   which) is `fn_tag(n)` plus `entry_term(word of k, word of f[k])` for each k in its domain;
// - a set is `set_tag(n)` plus `elem_term(word of e)` for each element e.
#[inline]
fn mix_word(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
#[inline]
pub fn fn_tag(n: usize) -> u64 {
    mix_word(0x0F17_C710_0000_0008 ^ ((n as u64) << 8))
}
#[inline]
pub fn set_tag(n: usize) -> u64 {
    mix_word(0x05E7_5E75_0000_0007 ^ ((n as u64) << 8))
}
/// One term of such a sum: the folded 128-bit product of `a` and `b`, mixed. The product alone is not
/// enough: it is nearly linear in a small number, so that sums of different terms come out equal
/// (those of `{121, 137}` and `{32, 222}` do).
#[inline]
fn term(a: u64, b: u64) -> u64 {
    let m = (a as u128).wrapping_mul(b as u128);
    mix_word((m as u64) ^ ((m >> 64) as u64))
}
#[inline]
pub fn entry_term(wk: u64, wv: u64) -> u64 {
    term(wk ^ 0xA076_1D64_78BD_642F, wv ^ 0xE703_7ED1_A0B4_28DB)
}
#[inline]
pub fn elem_term(we: u64) -> u64 {
    term(we ^ 0x8EBC_6AF0_9C88_C6E3, 0x5899_65CC_7537_4CC3)
}
/// The words of an integer, a string and a model value (as `value_word` has them).
#[inline]
pub fn int_word(i: i64) -> u64 {
    1 ^ ((i as u64) << 4)
}
#[inline]
pub fn str_word(s: StrId) -> u64 {
    str_hash(s).rotate_left(5) ^ 4
}
#[inline]
pub fn model_word(m: StrId) -> u64 {
    str_hash(m).rotate_left(11) ^ 9
}
/// The 64-bit word that stands for a value in a hash: a tagged scalar, or the (cached) word of a
/// composite (see `fn_tag`). It depends only on the content of the value.
#[inline]
pub fn value_word(v: &Value) -> R<u64> {
    Ok(match v {
        Value::Int(i) => int_word(*i),
        Value::Bool(b) => {
            if *b {
                3
            } else {
                2
            }
        }
        Value::Str(s) => str_word(*s),
        Value::Model(m) => model_word(*m),
        _ => match v.meta() {
            Some(m) if m.h.get() != 0 => m.h.get(),
            _ => composite_word(v)?,
        },
    })
}
/// The word of a composite value that has none yet, which is cached in the value.
#[inline(never)]
fn composite_word(v: &Value) -> R<u64> {
    let Some(m) = v.meta() else {
        return eval_err("Attempted to fingerprint a non-value (operator or lazy function).".into());
    };
    let w = word_of_parts(v, value_word)?;
    m.h.set(w);
    Ok(w)
}
/// The word of the composite `v`, with `word` giving those of its parts.
#[inline(always)]
pub fn word_of_parts(v: &Value, mut word: impl FnMut(&Value) -> R<u64>) -> R<u64> {
    Ok(match v {
        Value::Tuple(t) => {
            let mut w = fn_tag(t.len());
            for (i, x) in t.iter().enumerate() {
                w = w.wrapping_add(entry_term(int_word(i as i64 + 1), word(x)?));
            }
            w
        }
        Value::Record(r) => {
            let mut w = fn_tag(r.names.len());
            for i in 0..r.names.len() {
                w = w.wrapping_add(entry_term(str_word(r.names[i]), word(&r.vals[i])?));
            }
            w
        }
        Value::Set(s) => {
            let mut w;
            if let SetK::Interval(lo, hi) = &s.k {
                // the same as the enumerated set, without materializing it
                let n = (hi - lo + 1).max(0);
                w = set_tag(n as usize);
                for i in *lo..=*hi {
                    w = w.wrapping_add(elem_term(int_word(i)));
                }
            } else {
                let e = s.elems()?;
                w = set_tag(e.len());
                for x in e {
                    w = w.wrapping_add(elem_term(word(x)?));
                }
            }
            w
        }
        Value::Fcn(f) => {
            let mut w = fn_tag(f.dom.len());
            for i in 0..f.dom.len() {
                w = w.wrapping_add(entry_term(word(&f.dom[i])?, word(&f.vals[i])?));
            }
            w
        }
        _ => unreachable!(),
    })
}

// ---- printing (TLC format) ----
fn fmt_str(s: &str, o: &mut String) {
    o.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            '\t' => o.push_str("\\t"),
            '\r' => o.push_str("\\r"),
            '\x0c' => o.push_str("\\f"),
            c => o.push(c),
        }
    }
    o.push('"');
}
/// TLC's test for a field name (FcnRcdValue.isName): letters, digits and `_` with at least one letter, and
/// not the start of a fairness operator. A function whose keys are all such strings prints as a record.
fn is_ident(s: &str) -> bool {
    s.chars().all(|c| c.is_alphanumeric() || c == '_')
        && s.chars().any(|c| c.is_alphabetic())
        && !(s.chars().count() > 3 && (s.starts_with("WF_") || s.starts_with("SF_")))
}

thread_local! {
    static FMT_ERR: std::cell::RefCell<Option<Box<Fail>>> = const { std::cell::RefCell::new(None) };
    static SWALLOW: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Like `fmt`, but reports an error raised while enumerating a lazy set that has to be printed
/// (the TypeScript `fmt` throws in that case).
pub fn fmt_checked(v: &Value) -> R<String> {
    FMT_ERR.with(|c| *c.borrow_mut() = None);
    let s = fmt(v);
    match FMT_ERR.with(|c| c.borrow_mut().take()) {
        Some(e) => Err(e),
        None => Ok(s),
    }
}

/// `fmt_checked` for a value of a state, which TLC prints with toString rather than
/// toStringUnchecked: what a set meets while it counts itself to choose how to print is swallowed,
/// and the set is printed as it was written (`[Nat -> {1}]`).
pub fn fmt_state_checked(v: &Value) -> R<String> {
    SWALLOW.with(|c| c.set(true));
    let r = fmt_checked(v);
    SWALLOW.with(|c| c.set(false));
    r
}

/// A step of printing that can fail (enumerating or counting a set), with what it records itself set
/// aside: the error to report is the one the step fails with, not one met while its message was
/// printed. The first failing step's error is kept.
fn print_step<T>(f: impl FnOnce() -> R<T>) -> Option<T> {
    let before = FMT_ERR.with(|c| c.borrow_mut().take());
    let r = f();
    FMT_ERR.with(|c| {
        let mut c = c.borrow_mut();
        *c = before;
        match r {
            Ok(x) => Some(x),
            Err(e) => {
                if c.is_none() {
                    *c = Some(e);
                }
                None
            }
        }
    })
}

pub fn fmt(v: &Value) -> String {
    let mut o = String::new();
    fmt_into(v, &mut o);
    o
}
pub fn fmt_set(s: &SetV) -> String {
    let mut o = String::new();
    fmt_set_into(s, &mut o);
    o
}
fn join(items: &[Value], sep: &str, o: &mut String) {
    for (i, x) in items.iter().enumerate() {
        if i > 0 {
            o.push_str(sep);
        }
        fmt_into(x, o);
    }
}
fn fmt_set_into(s: &SetV, o: &mut String) {
    // TLC prints these sets by their elements when they are few: SUBSET S when S has fewer than 7
    // elements (SubsetValue.toString), the others when they have fewer than 2000 (TLCGlobals.enumBound)
    let few = match &s.k {
        SetK::Subset(b) => b.enumerable() && b.size().map_or(false, |n| n < 7),
        SetK::FcnSet(..) | SetK::RecSet(..) | SetK::Cross(_) if s.enumerable() && s.void() != Some(true) => s.size().map_or(false, |n| n < 2000),
        // (what TLC cannot count, it prints as it was written, and refuses to print where an error
        // is not swallowed: [Nat -> {}], although it is empty)
        SetK::FcnSet(..) | SetK::RecSet(..) | SetK::Cross(_) => {
            // (a state's value: TLC swallows the error and prints the set as it was written)
            let clean = SWALLOW.with(|c| c.get()) && FMT_ERR.with(|c| c.borrow().is_none());
            let n = print_step(|| s.print_size());
            if clean && n.is_none() {
                FMT_ERR.with(|c| *c.borrow_mut() = None);
            }
            n.map_or(false, |n| n < 2000)
        }
        _ => false,
    };
    if few {
        if let Ok(e) = s.elems() {
            o.push('{');
            join(e, ", ", o);
            o.push('}');
            return;
        }
    }
    match &s.k {
        SetK::Enum(e) => {
            o.push('{');
            join(e, ", ", o);
            o.push('}');
        }
        // (TLC: the empty interval is printed as the empty set)
        SetK::Interval(lo, hi) if hi < lo => o.push_str("{}"),
        SetK::Interval(lo, hi) => {
            o.push_str(&format!("{}..{}", lo, hi));
        }
        SetK::Subset(b) => {
            o.push_str("SUBSET ");
            // (TLC's ParenthesizedSubset: an interval, and a union, intersection or difference it does not enumerate)
            let paren = matches!(b.k, SetK::Interval(..)) || (matches!(b.k, SetK::Cup(..) | SetK::Cap(..) | SetK::Diff(..)) && !b.enumerable());
            if paren {
                o.push('(');
            }
            fmt_set_into(b, o);
            if paren {
                o.push(')');
            }
        }
        SetK::FcnSet(d, r) => {
            o.push('[');
            fmt_set_into(d, o);
            o.push_str(" -> ");
            fmt_set_into(r, o);
            o.push(']');
        }
        SetK::RecSet(names, sets) => {
            o.push('[');
            for i in 0..names.len() {
                if i > 0 {
                    o.push_str(", ");
                }
                o.push_str(&str_of(names[i]));
                o.push_str(": ");
                fmt_set_into(&sets[i], o);
            }
            o.push(']');
        }
        SetK::Cross(sets) => {
            o.push('(');
            for (i, x) in sets.iter().enumerate() {
                if i > 0 {
                    o.push_str(" \\X ");
                }
                fmt_set_into(x, o);
            }
            o.push(')');
        }
        SetK::Seq(b) => {
            o.push_str("Seq(");
            fmt_set_into(b, o);
            o.push(')');
        }
        SetK::Inf(k) => o.push_str(match k {
            Inf::Nat => "Nat",
            Inf::Int => "Int",
            Inf::Real => "Real",
            Inf::String => "STRING",
        }),
        SetK::Any => o.push_str("Any"),
        SetK::KSubset(0, _) => o.push_str("{{}}"),
        SetK::KSubset(k, b) => {
            o.push_str(&format!("kSubset({}, ", k));
            fmt_set_into(b, o);
            o.push(')');
        }
        // (TLC sorts a set to print it; when it cannot, the message that says so has the elements as made)
        SetK::Raw(es) => {
            let e = match s.elems() {
                Ok(e) => e,
                Err(e) => {
                    FMT_ERR.with(|c| {
                        let mut c = c.borrow_mut();
                        if c.is_none() {
                            *c = Some(e);
                        }
                    });
                    es
                }
            };
            o.push('{');
            join(e, ", ", o);
            o.push('}');
        }
        _ => {
            if s.is_derived() && s.enumerable() {
                if let Some(e) = print_step(|| s.elems()) {
                    o.push('{');
                    join(e, ", ", o);
                    o.push('}');
                    return;
                }
            }
            o.push_str(&s.desc());
        }
    }
}
pub fn fmt_into(v: &Value, o: &mut String) {
    match v {
        Value::Undef => o.push_str("<undefined>"),
        Value::Int(i) => o.push_str(&i.to_string()),
        Value::Bool(b) => o.push_str(if *b { "TRUE" } else { "FALSE" }),
        Value::Str(s) => fmt_str(&str_of(*s), o),
        Value::Model(m) => o.push_str(&str_of(*m)),
        Value::Tuple(t) => {
            o.push_str("<<");
            join(t, ", ", o);
            o.push_str(">>");
        }
        Value::Record(r) => {
            // [a |-> 1] only when every key is a name; otherwise ("72" :> 1 @@ ...), as TLC prints it
            let names: Vec<_> = r.names.iter().map(|n| str_of(*n)).collect();
            let rec = names.iter().all(|n| is_ident(n));
            o.push(if rec { '[' } else { '(' });
            for (i, n) in names.iter().enumerate() {
                if i > 0 {
                    o.push_str(if rec { ", " } else { " @@ " });
                }
                if rec {
                    o.push_str(n);
                } else {
                    fmt_str(n, o);
                }
                o.push_str(if rec { " |-> " } else { " :> " });
                fmt_into(&r.vals[i], o);
            }
            o.push(if rec { ']' } else { ')' });
        }
        Value::Fcn(f) => {
            o.push('(');
            for i in 0..f.dom.len() {
                if i > 0 {
                    o.push_str(" @@ ");
                }
                fmt_into(&f.dom[i], o);
                o.push_str(" :> ");
                fmt_into(&f.vals[i], o);
            }
            o.push(')');
        }
        Value::Set(s) => fmt_set_into(s, o),
        Value::Closure(c) => o.push_str(&format!("<operator {}>", c.name)),
        Value::DefRef(d) => o.push_str(&format!("<operator {}>", d.def.name)),
        Value::LazyFcn(_) => o.push_str("<lazy function>"),
        Value::Thunk(_) => o.push_str("<operator>"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fault in the words shows in 32 of their bits long before two of them are equal: of 2^17 random
    /// words, two pairs agree in any given 32 bits.
    #[test]
    fn words_of_similar_values_look_random() {
        let families: [(&str, fn(i64, i64) -> Value); 3] = [
            ("sets", |a, b| SetV::of(vec![Value::Int(a), Value::Int(b)])),
            ("tuples", |a, b| Value::Tuple(TupleV::rc(vec![Value::Int(a), Value::Int(b)]))),
            ("functions", |a, b| make_fcn(&[Value::Int(a), Value::Int(b)], vec![Value::Bool(true); 2])),
        ];
        for (name, make) in families {
            let words: Vec<u64> = (0..512).flat_map(|b| (0..b).map(move |a| value_word(&make(a, b)).unwrap())).collect();
            for shift in [0, 16, 32] {
                let distinct: std::collections::HashSet<u32> = words.iter().map(|w| (w >> shift) as u32).collect();
                let repeated = words.len() - distinct.len();
                assert!(repeated < 16, "{}: {} words repeat the 32 bits from bit {}", name, repeated, shift);
            }
        }
    }
}
