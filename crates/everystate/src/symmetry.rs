//! SYMMETRY: states that a permutation of model values maps to each other (an *orbit*) are one state.
//!
//! TLC builds the images of a state, compares them and fingerprints the least (`least_image`). Without a
//! VIEW nothing looks at that image (the search keeps the first state it meets of an orbit), so any
//! fingerprint that the states of an orbit share gives the same search. `orbit_sum` computes one from
//! the words of the images (`value_word`), which are sums: no image is built, sorted or compared. What
//! does show of TLC's comparisons is one that fails, so they are still made for a state where one might
//! (`survey`).
use crate::checker::{fp_sum, same_value, var_term};
use crate::codec::FxBuild;
use crate::intern::{model_type, StrId, R};
use crate::value::*;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

pub struct Symmetry {
    /// The group, the identity first, as dense tables indexed by string id (see `permute`).
    perms: Vec<Vec<u32>>,
    /// by string id: some permutation moves the model value
    moved: Vec<bool>,
    /// Each of `perms` is one-to-one and keeps the type of a model value (TLC asks for neither).
    proper: bool,
    numbers: Numbers,
    /// `image_word`, by the value and the permutation
    words: Memo<u64>,
    /// `survey`, by the value and the place
    surveys: Memo<Survey>,
    /// the kind of the first value met at each place (`survey`), and how many states were `MIXED` since
    kinds: HashMap<u64, Kind, FxBuild>,
    mixed: u32,
    /// `image`: (word of the value, permutation) -> (the value, its image)
    images: HashMap<(u64, u32), (Value, Option<Value>), FxBuild>,
    /// Buffers of `orbit_sum`: the variables a permutation may change, as (size, index), and the
    /// permutations still to choose from.
    vars: Vec<(usize, usize)>,
    best: Vec<u32>,
}

/// Numbers for composite values, to remember results by: two values with one number are equal. (One
/// value may get several, and no number is given out twice.)
#[derive(Default)]
struct Numbers {
    /// by word: a value met lately that is not interned, and its number
    recent: HashMap<u64, (Value, u64), FxBuild>,
    /// bytes of the nodes put in `recent`, about
    bytes: usize,
    given: u64,
}
impl Numbers {
    #[inline(always)]
    fn of(&mut self, v: &Value, word: u64) -> u64 {
        match crate::hashcons::tag(v) {
            0 => match self.recent.get(&word) {
                Some((kept, number)) if same_value(kept, v) => *number,
                _ => self.keep(v, word),
            },
            tag => tag,
        }
    }
    #[inline(never)]
    fn keep(&mut self, v: &Value, word: u64) -> u64 {
        let (kept, number) = self.recent.entry(word).or_insert((Value::Undef, 0));
        // the word only finds the entry; equality decides
        if *number == 0 || !matches!(val_eq(kept, v), Ok(true)) {
            // (above the tags of interned values)
            *number = 1 << 63 | self.given;
            self.given += 1;
        }
        // (also in place of an equal one: this node is asked about again for the next permutation)
        *kept = v.clone();
        self.bytes += 96 + if is_interval(v) { 0 } else { size(v).unwrap_or(0) * std::mem::size_of::<Value>() };
        *number
    }
    /// Lets go of the values when they take too much memory.
    fn trim(&mut self) {
        if self.bytes > 4 << 20 {
            self.recent.clear();
            self.bytes = 0;
        }
    }
}

/// Results by the number of a value (`Numbers`) and a permutation or a place; one takes the slot of another.
struct Memo<T>(Vec<((u64, u64), T)>);
impl<T: Copy + Default> Memo<T> {
    const SLOTS: usize = 1 << 15;
    fn new() -> Self {
        Memo(vec![((0, 0), T::default()); Self::SLOTS])
    }
    /// (the permutations of a value are next to each other)
    fn slot(key: (u64, u64)) -> usize {
        (key.0.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - Self::SLOTS.ilog2())).wrapping_add(key.1) as usize % Self::SLOTS
    }
    fn get(&self, key: (u64, u64)) -> Option<T> {
        let (k, x) = self.0[Self::slot(key)];
        (k == key).then_some(x)
    }
    fn put(&mut self, key: (u64, u64), x: T) -> T {
        self.0[Self::slot(key)] = (key, x);
        x
    }
}

/// What `survey` finds in a value: any of `MOVED` and `MIXED`.
type Survey = u8;
/// a model value that some permutation moves
const MOVED: Survey = 1;
/// a part of another kind than the first one met at its place
const MIXED: Survey = 2;

/// `compare` fails only where it comes to two values of different kinds. (An untyped model value
/// compares with anything, and has none.)
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Bool,
    Int,
    Str,
    Typed(u8),
    Set,
    Fcn,
}

impl Symmetry {
    /// `group`: `Model::symmetry`.
    pub fn new(group: &[HashMap<StrId, StrId>]) -> Symmetry {
        let ids = group.iter().flat_map(|p| p.keys()).map(|x| x.0 + 1).max().unwrap_or(0);
        let mut perms: Vec<Vec<u32>> = vec![(0..ids).collect(); group.len() + 1];
        let mut moved = vec![false; ids as usize];
        for (table, p) in perms[1..].iter_mut().zip(group) {
            for (x, y) in p {
                table[x.0 as usize] = y.0;
                moved[x.0 as usize] = true;
            }
        }
        Symmetry {
            perms,
            moved,
            proper: group.iter().all(|p| p.keys().collect::<HashSet<_>>() == p.values().collect() && p.iter().all(|(x, y)| model_type(*x) == model_type(*y))),
            numbers: Numbers::default(),
            words: Memo::new(),
            surveys: Memo::new(),
            kinds: Default::default(),
            mixed: 0,
            images: Default::default(),
            vars: vec![],
            best: vec![],
        }
    }

    /// In place of `fp_sum`, a sum that the states of an orbit share. It stands for the image whose
    /// words are least, variable by variable: each variable is looked at under the permutations that
    /// gave the least word for those before it, so the large ones, which come last, under few.
    pub fn orbit_sum(&mut self, vals: &[Value]) -> R<u64> {
        // (a value without a word is an error, which a comparison that fails may come before)
        if !self.proper || vals.iter().any(|v| value_word(v).is_err()) {
            return fp_sum(self.least_image(vals, false)?.as_deref().unwrap_or(vals));
        }
        self.numbers.trim();
        // (the kinds are learnt afresh when there are many places, or when they do not fit: those met
        // first may be of placeholders in the initial state)
        if self.kinds.len() > 1 << 14 || self.mixed > 256 {
            self.kinds.clear();
            self.surveys = Memo::new();
            self.mixed = 0;
        }
        let (mut sum, mut mixed) = (0u64, false);
        self.vars.clear();
        for (i, v) in vals.iter().enumerate() {
            let found = self.survey(v, place(0, i))?;
            if found & MOVED == 0 {
                sum = sum.wrapping_add(var_term(i, value_word(v)?));
            } else {
                mixed |= found & MIXED != 0;
                self.vars.push((size(v)?, i));
            }
        }
        if mixed {
            // (for its error alone: which states are mixed depends on those this thread met before)
            self.least_image(vals, false)?;
            self.mixed += 1;
        }
        self.vars.sort_unstable();
        self.best.clear();
        self.best.extend(0..self.perms.len() as u32);
        for k in 0..self.vars.len() {
            let i = self.vars[k].1;
            let (mut least, mut greatest, mut kept) = (u64::MAX, 0, 0);
            for j in 0..self.best.len() {
                let p = self.best[j];
                let word = self.image_word(&vals[i], p)?;
                greatest = greatest.max(word);
                if word < least {
                    (least, kept) = (word, 0);
                }
                if word == least {
                    self.best[kept] = p;
                    kept += 1;
                }
            }
            self.best.truncate(kept);
            // (the least of many words starts with zeros: with the greatest, the term has all 64 bits)
            sum = sum.wrapping_add(var_term(i, entry_term(least, greatest)));
        }
        Ok(sum)
    }

    /// `value_word` of the image of `v` under permutation `p`, which is not built.
    #[inline(always)]
    fn image_word(&mut self, v: &Value, p: u32) -> R<u64> {
        if let Value::Model(x) = v {
            return Ok(model_word(self.perms[p as usize].get(x.0 as usize).map_or(*x, |y| StrId(*y))));
        }
        let word = value_word(v)?;
        if p == 0 || v.meta().is_none() {
            return Ok(word);
        }
        let key = (self.numbers.of(v, word), p as u64);
        match self.words.get(key) {
            Some(w) => Ok(w),
            None => self.composite_image_word(v, p).map(|w| self.words.put(key, w)),
        }
    }
    #[inline(never)]
    fn composite_image_word(&mut self, v: &Value, p: u32) -> R<u64> {
        if is_interval(v) {
            return value_word(v);
        }
        let word = word_of_parts(v, |x| self.image_word(x, p))?;
        debug_assert!(permute(v, &self.perms[p as usize]).map_or(true, |x| value_word(x.as_ref().unwrap_or(v)).ok() == Some(word)));
        Ok(word)
    }

    /// What there is in `v`, which is at the place `at` of a state. Places are such that two parts which
    /// can be compared with each other, as an image of a variable is sorted or compared with another,
    /// are at the same one. So no such comparison fails for a variable that is not `MIXED`.
    fn survey(&mut self, v: &Value, at: u64) -> R<Survey> {
        let key = if v.meta().is_some() { Some((self.numbers.of(v, value_word(v)?), at)) } else { None };
        if let Some(found) = key.and_then(|key| self.surveys.get(key)) {
            return Ok(found);
        }
        // (functions of different sizes are compared no further; the long ones share their places)
        const LONG: usize = 8;
        let keys = |len: usize| place(place(at, 1), len.min(LONG));
        let values = |len: usize| place(place(at, 2), len.min(LONG));
        let mut found = 0;
        let kind = match v {
            Value::Bool(_) => Some(Kind::Bool),
            Value::Int(_) => Some(Kind::Int),
            Value::Str(_) => Some(Kind::Str),
            Value::Model(x) => {
                if self.moved.get(x.0 as usize) == Some(&true) {
                    found = MOVED;
                }
                model_type(*x).map(Kind::Typed)
            }
            Value::Set(s) => {
                let elems = place(at, 0);
                if let SetK::Interval(..) = s.k {
                    found = self.meet(Kind::Int, elems);
                } else {
                    for x in s.elems()? {
                        found |= self.survey(x, elems)?;
                    }
                }
                Some(Kind::Set)
            }
            Value::Tuple(t) => {
                found = self.meet(Kind::Int, keys(t.len()));
                for (i, x) in t.iter().enumerate() {
                    found |= self.survey(x, place(values(t.len()), i.min(LONG)))?;
                }
                Some(Kind::Fcn)
            }
            Value::Record(r) => {
                found = self.meet(Kind::Str, keys(r.vals.len()));
                // (nor are records with different names)
                let fields = r.names.iter().fold(place(at, 3), |at, name| place(at, name.0 as usize));
                for (i, x) in r.vals.iter().enumerate() {
                    found |= self.survey(x, place(fields, i))?;
                }
                Some(Kind::Fcn)
            }
            Value::Fcn(f) => {
                // (a permutation of the keys may put any value in the position of any other)
                let (keys, values) = (keys(f.dom.len()), place(values(f.dom.len()), LONG + 1));
                for (k, x) in f.dom.iter().zip(&f.vals) {
                    found |= self.survey(k, keys)? | self.survey(x, values)?;
                }
                Some(Kind::Fcn)
            }
            _ => unreachable!("a value with a word"),
        };
        found |= kind.map_or(0, |kind| self.meet(kind, at));
        Ok(key.map_or(found, |key| self.surveys.put(key, found)))
    }
    /// A value of this kind is at the place `at`.
    fn meet(&mut self, kind: Kind, at: u64) -> Survey {
        if *self.kinds.entry(at).or_insert(kind) == kind { 0 } else { MIXED }
    }

    /// The least image of the state with the variables `base`; None when that is the state itself. For a
    /// `view`, which sees that image, the variables are compared in TLC's order. Otherwise cheapest
    /// first: most permutations are decided on a small function and the big sets are never permuted.
    pub fn least_image(&mut self, base: &[Value], view: bool) -> R<Option<Vec<Value>>> {
        let mut order: Vec<usize> = (0..base.len()).collect();
        if !view {
            order.sort_by_key(|&i| match &base[i] {
                Value::Set(s) if !matches!(s.k, SetK::Enum(_)) => usize::MAX,
                v => size(v).unwrap_or(0),
            });
        }
        let mut least: Option<Vec<Value>> = None;
        let mut u = vec![];
        'perms: for p in 1..self.perms.len() as u32 {
            // Lexicographic comparison with the best candidate so far, variable by variable: most
            // permutations lose early and the rest of the state is never permuted.
            u.resize(base.len(), Value::Undef);
            let mut wins = false;
            for &i in &order {
                u[i] = self.image(&base[i], p)?.unwrap_or_else(|| base[i].clone());
                if !wins {
                    match compare(&u[i], &least.as_deref().unwrap_or(base)[i])? {
                        Ordering::Greater => continue 'perms,
                        Ordering::Less => wins = true,
                        Ordering::Equal => {}
                    }
                }
            }
            if wins {
                u = least.replace(u).unwrap_or_default();
            }
        }
        Ok(least)
    }

    /// `permute` with a memo: the same variable values (a set of messages, say) recur in many states, and
    /// permuting and re-sorting them once per permutation is what `least_image` costs.
    fn image(&mut self, v: &Value, p: u32) -> R<Option<Value>> {
        let table = &self.perms[p as usize];
        if v.meta().is_none() {
            return permute(v, table);
        }
        let key = (value_word(v)?, p);
        if let Some((orig, img)) = self.images.get(&key) {
            // the hash only finds the entry; equality decides
            if matches!(val_eq(orig, v), Ok(true)) {
                return Ok(img.clone());
            }
        }
        let img = permute(v, table)?;
        // bounded: the images are extra copies of state values
        if self.images.len() >= 1 << 17 {
            self.images.clear();
        }
        self.images.insert(key, (v.clone(), img.clone()));
        Ok(img)
    }
}

/// The name of place number `n` below the place `at` (`Symmetry::survey`). Two places with one name are
/// one place, which can only make more states `MIXED`.
fn place(at: u64, n: usize) -> u64 {
    var_term(n, at)
}

fn is_interval(v: &Value) -> bool {
    matches!(v, Value::Set(s) if matches!(s.k, SetK::Interval(..)))
}

/// The number of elements or keys of `v`, which no permutation changes.
fn size(v: &Value) -> R<usize> {
    Ok(match v {
        Value::Tuple(t) => t.len(),
        Value::Record(r) => r.vals.len(),
        Value::Fcn(f) => f.vals.len(),
        Value::Set(s) => s.elems()?.len(),
        _ => 0,
    })
}

/// Applies a model-value permutation; None when the value is unchanged.
/// `m` is a dense table indexed by string id (identity where the entry equals the index or is missing).
fn permute(v: &Value, m: &[u32]) -> R<Option<Value>> {
    fn all(vs: &[Value], m: &[u32]) -> R<Option<Vec<Value>>> {
        let mut out: Option<Vec<Value>> = None;
        for (i, x) in vs.iter().enumerate() {
            if let Some(y) = permute(x, m)? {
                let o = out.get_or_insert_with(|| vs.to_vec());
                o[i] = y;
            }
        }
        Ok(out)
    }
    Ok(match v {
        Value::Model(x) => match m.get(x.0 as usize) {
            Some(y) if *y != x.0 => Some(Value::Model(StrId(*y))),
            _ => None,
        },
        Value::Tuple(t) => all(t, m)?.map(|e| Value::Tuple(TupleV::rc(e))),
        Value::Record(r) => all(&r.vals, m)?.map(|vals| Value::Record(Rc::new(RecordV::new(r.names.clone(), vals)))),
        Value::Fcn(f) => {
            let d = all(&f.dom, m)?;
            let vs = all(&f.vals, m)?;
            match (d, vs) {
                (None, None) => None,
                (None, Some(vals)) => Some(Value::Fcn(Rc::new(FcnV::new(f.dom.clone(), vals)))),
                (Some(d), vs) => {
                    let vals = vs.unwrap_or_else(|| f.vals.clone());
                    Some(make_fcn_from_pairs(d.into_iter().zip(vals).collect())?)
                }
            }
        }
        Value::Set(s) => match &s.k {
            SetK::Interval(..) => None,
            _ => match all(s.elems()?, m)? {
                None => None,
                Some(e) => Some(mk_set(e)?),
            },
        },
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::intern::str_id;

    fn draw(seed: &mut u64, n: usize) -> usize {
        *seed += 1;
        (var_term(0, *seed) % n as u64) as usize
    }
    /// A value of the form that `form` stands for, but for a part now and then.
    fn random(seed: &mut u64, form: u64, depth: u32, models: &[StrId]) -> R<Value> {
        let form = if draw(seed, 10) == 0 { var_term(1, *seed) } else { form };
        let n = draw(seed, 3);
        let mut part = |i: usize| random(seed, place(form, i), depth - 1, models);
        Ok(match form % if depth == 0 { 6 } else { 16 } {
            0 | 1 => Value::Model(models[n]),
            2 => Value::Int(n as i64),
            3 => Value::Str(models[n]),
            4 => Value::Bool(n == 0),
            5 => Value::Set(Rc::new(SetV::new(SetK::Interval(1, n as i64)))),
            6 | 7 => Value::Tuple(TupleV::rc((0..n).map(part).collect::<R<_>>()?)),
            8 | 9 => make_record(&[models[n], models[(n + 1) % 3]], vec![part(0)?, part(1)?]),
            10 | 11 => mk_set((0..=n).map(|_| part(0)).collect::<R<_>>()?)?,
            12 | 13 => make_fcn_from_pairs((0..n).map(|_| Ok((part(0)?, part(1)?))).collect::<R<_>>()?)?,
            _ => make_fcn_from_pairs(models.iter().map(|m| Ok((Value::Model(*m), part(0)?))).collect::<R<_>>()?)?,
        })
    }

    #[test]
    fn values_with_one_word_are_told_apart() {
        let [a, b] = ["m1", "m2"].map(str_id);
        let mut sym = Symmetry::new(&[HashMap::from([(a, b), (b, a)])]);
        let pair = |m, x: &Value| Value::Tuple(TupleV::rc(vec![Value::Model(m), x.clone()]));
        for (x, found) in [(Value::Int(1), MOVED), (Value::Bool(true), MOVED | MIXED), (Value::Int(2), MOVED)] {
            let v = pair(a, &x);
            v.meta().unwrap().h.set(7);
            assert_eq!(sym.image_word(&v, 1).unwrap(), value_word(&pair(b, &x)).unwrap());
            assert_eq!(sym.survey(&v, 0).unwrap(), found);
            // (an equal node has the same number; and so by its tag, once it is interned)
            assert_eq!(sym.numbers.of(&pair(a, &x), 7), sym.numbers.of(&v, 7));
            let v = crate::hashcons::canon(&v).unwrap();
            assert_eq!(sym.image_word(&v, 1).unwrap(), value_word(&pair(b, &x)).unwrap());
        }
    }

    #[test]
    fn orbit_sum_agrees_with_the_least_image() {
        let models = ["m1", "m2", "m3"].map(str_id);
        let group = [[0, 2, 1], [1, 0, 2], [1, 2, 0], [2, 0, 1], [2, 1, 0]].map(|p| (0..3).filter(|&i| p[i] != i).map(|i| (models[i], models[p[i]])).collect());
        let mut sym = Symmetry::new(&group);
        let perms = sym.perms.clone();
        let (mut sum_of, mut least_of) = (HashMap::new(), HashMap::new());
        let (mut seed, mut refused) = (0, 0);
        for form in 0..20_000 {
            let Ok(state) = (0..2).map(|i| random(&mut seed, place(form, i), 3, &models)).collect::<R<Vec<_>>>() else { continue };
            // (the kinds are to be learnt afresh)
            sym.mixed = u32::MAX;
            for p in &perms {
                let Ok(image) = state.iter().map(|v| Ok(permute(v, p)?.unwrap_or(v.clone()))).collect::<R<Vec<_>>>() else { continue };
                let shown = || image.iter().map(fmt).collect::<Vec<_>>();
                match (sym.orbit_sum(&image), sym.least_image(&image, false)) {
                    (Ok(sum), Ok(least)) => {
                        let least = fp_sum(least.as_ref().unwrap_or(&image)).unwrap();
                        assert_eq!((*sum_of.entry(least).or_insert(sum), *least_of.entry(sum).or_insert(least)), (sum, least), "{:?}", shown());
                    }
                    (Err(_), Err(_)) => refused += 1,
                    _ => panic!("only one of the two fails: {:?}", shown()),
                }
            }
        }
        assert!(refused > 1000 && sum_of.len() > 1000);
    }
}
