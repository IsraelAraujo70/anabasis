//! States and values as bytes: the form in which states cross threads (`par.rs`) and in which a state
//! store keeps them (`store.rs`).
//!
//! A state is its variables in order, each as the length of its encoding and the encoding. Strings and
//! model values are written as codes that stand for their ids in the process-wide string table
//! (`intern`, `put_str`), so the bytes mean something only in this process. Operators, lazy functions
//! and sets defined by a predicate have no encoding (`ser_value` returns false).
use crate::eval::{StateData, StateRef};
use crate::intern::*;
use crate::value::*;
use std::collections::HashMap;
use std::cell::{Cell, RefCell};
use std::hash::{BuildHasherDefault, Hasher as StdHasher};
use std::rc::Rc;

pub(crate) const T_FALSE: u8 = 0;
pub(crate) const T_TRUE: u8 = 1;
pub(crate) const T_INT: u8 = 2;
pub(crate) const T_STR: u8 = 3;
pub(crate) const T_MODEL: u8 = 4;
pub(crate) const T_TUPLE: u8 = 5;
pub(crate) const T_RECORD: u8 = 6;
pub(crate) const T_FCN: u8 = 7;
pub(crate) const T_ENUM: u8 = 8;
pub(crate) const T_INTERVAL: u8 = 9;
pub(crate) const T_SUBSET: u8 = 10;
pub(crate) const T_FCNSET: u8 = 11;
pub(crate) const T_RECSET: u8 = 12;
pub(crate) const T_CROSS: u8 = 13;
pub(crate) const T_SEQ: u8 = 14;
pub(crate) const T_INF: u8 = 15;
pub(crate) const T_ANY: u8 = 16;
pub(crate) const T_KSUBSET: u8 = 17;
pub(crate) const T_CUP: u8 = 18;
pub(crate) const T_CAP: u8 = 19;
pub(crate) const T_DIFF: u8 = 20;
pub(crate) const T_UNION: u8 = 21;

#[inline]
pub(crate) fn put_u(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push((x as u8) | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}
#[inline]
pub(crate) fn put_i(out: &mut Vec<u8>, x: i64) {
    put_u(out, ((x << 1) ^ (x >> 63)) as u64);
}
#[inline]
pub(crate) fn get_u(b: &[u8], pos: &mut usize) -> u64 {
    let mut x = 0u64;
    let mut shift = 0;
    loop {
        let c = b[*pos];
        *pos += 1;
        x |= ((c & 0x7f) as u64) << shift;
        if c < 0x80 {
            return x;
        }
        shift += 7;
    }
}
#[inline]
pub(crate) fn get_i(b: &[u8], pos: &mut usize) -> i64 {
    let u = get_u(b, pos);
    ((u >> 1) as i64) ^ -((u & 1) as i64)
}

/// The codes of strings: a string or model value is written as its number among those written so far
/// in this process, not as its id. An id is a place among everything TLC interns, the tokens of every
/// module included (`tlcstrings`), and so takes two bytes or three; the strings that states hold are
/// few, and a code is one byte for the first 128 of them.
#[derive(Default)]
pub(crate) struct Codes {
    /// by code: the id
    ids: Vec<u32>,
    /// by id: the code + 1, 0 for none yet
    of: Vec<u32>,
}
// The codes given so far: the same for every thread, as an encoding is read by another thread than
// wrote it. Each thread keeps what it has seen of them (`MY_CODES`) and comes there once per string.
// anabasis: `CODES`, a static upstream, is one per check: `intern::with_codes`.
thread_local! {
    static MY_CODES: RefCell<Codes> = const { RefCell::new(Codes { ids: Vec::new(), of: Vec::new() }) };
    /// The (pointer, length) of the two tables of `MY_CODES`, `of` and `ids`, to read without a borrow
    /// (as `intern::str_hash` does): a state has many strings, and each is looked up here.
    static MY_OF: Cell<(*const u32, usize)> = const { Cell::new((std::ptr::null(), 0)) };
    static MY_IDS: Cell<(*const u32, usize)> = const { Cell::new((std::ptr::null(), 0)) };
}
impl Codes {
    fn note(&mut self, id: u32, code: u32) {
        let i = id as usize;
        if i >= self.of.len() {
            self.of.resize(i + 1, 0);
        }
        self.of[i] = code + 1;
    }
}
#[inline]
fn put_str(out: &mut Vec<u8>, s: StrId) {
    let (p, len) = MY_OF.with(|c| c.get());
    // SAFETY: the table belongs to this thread, and the pointer and length are refreshed whenever it
    // changes (`new_code`); the index is checked.
    let c = if (s.0 as usize) < len { unsafe { *p.add(s.0 as usize) } } else { 0 };
    put_u(out, if c != 0 { c - 1 } else { new_code(s.0) } as u64);
}
#[cold]
fn new_code(id: u32) -> u32 {
    // (a string only this worker has, with an id of its own: it is its own code, above all the others.
    // What it is written for must not leave the worker: the evaluation goes back to the sequential search.)
    if id >= PROVISIONAL {
        crate::intern::worker_impure("a string first created during the search");
        return id;
    }
    let code = crate::intern::with_codes(|g| match g.of.get(id as usize) {
        Some(&c) if c != 0 => c - 1,
        _ => {
            let c = g.ids.len() as u32;
            g.ids.push(id);
            g.note(id, c);
            c
        }
    });
    MY_CODES.with(|m| {
        let mut m = m.borrow_mut();
        m.note(id, code);
        MY_OF.with(|c| c.set((m.of.as_ptr(), m.of.len())));
    });
    code
}
#[inline]
fn get_str(b: &[u8], pos: &mut usize) -> StrId {
    let c = get_u(b, pos) as u32;
    let (p, len) = MY_IDS.with(|c| c.get());
    // SAFETY: as in `put_str`; refreshed in `code_id`.
    StrId(if (c as usize) < len { unsafe { *p.add(c as usize) } } else { code_id(c) })
}
#[cold]
fn code_id(c: u32) -> u32 {
    if c >= PROVISIONAL {
        return c;
    }
    crate::intern::with_codes(|g| {
        MY_CODES.with(|m| {
            let mut m = m.borrow_mut();
            let n = m.ids.len();
            m.ids.extend_from_slice(&g.ids[n..]);
            MY_IDS.with(|c| c.set((m.ids.as_ptr(), m.ids.len())));
        });
        g.ids[c as usize]
    })
}

/// Appends `v`; false when the value has no serialized form (an operator, a lazy function, a set
/// defined by a predicate), in which case `out` is left with a partial encoding.
pub(crate) fn ser_value(v: &Value, out: &mut Vec<u8>) -> bool {
    match v {
        Value::Bool(b) => out.push(if *b { T_TRUE } else { T_FALSE }),
        Value::Int(i) => {
            out.push(T_INT);
            put_i(out, *i);
        }
        Value::Str(s) => {
            out.push(T_STR);
            put_str(out, *s);
        }
        Value::Model(s) => {
            out.push(T_MODEL);
            put_str(out, *s);
        }
        Value::Tuple(t) => {
            out.push(T_TUPLE);
            put_u(out, t.len() as u64);
            for x in t.iter() {
                if !ser_value(x, out) {
                    return false;
                }
            }
        }
        Value::Record(r) => {
            out.push(T_RECORD);
            put_u(out, r.names.len() as u64);
            for n in r.names.iter() {
                put_str(out, *n);
            }
            for x in &r.vals {
                if !ser_value(x, out) {
                    return false;
                }
            }
        }
        Value::Fcn(f) => {
            out.push(T_FCN);
            put_u(out, f.dom.len() as u64);
            // the domain is length-prefixed: the reader shares equal domains without decoding them again
            let mark = out.len();
            for x in f.dom.iter() {
                if !ser_value(x, out) {
                    return false;
                }
            }
            let len = out.len() - mark;
            let mut tmp = Vec::with_capacity(5);
            put_u(&mut tmp, len as u64);
            out.splice(mark..mark, tmp);
            for x in &f.vals {
                if !ser_value(x, out) {
                    return false;
                }
            }
        }
        Value::Set(s) => return ser_set(s, out),
        Value::Undef | Value::Closure(_) | Value::DefRef(_) | Value::LazyFcn(_) | Value::Thunk(_) => return false,
    }
    true
}
pub(crate) fn ser_set(s: &SetV, out: &mut Vec<u8>) -> bool {
    let all = |ss: &[Rc<SetV>], out: &mut Vec<u8>| ss.iter().all(|x| ser_set(x, out));
    match &s.k {
        SetK::Enum(e) => {
            out.push(T_ENUM);
            put_u(out, e.len() as u64);
            e.iter().all(|x| ser_value(x, out))
        }
        // (an enumeration that was not sorted when it was made: sorted, it is the set above)
        SetK::Raw(_) => match s.elems() {
            Ok(e) => {
                out.push(T_ENUM);
                put_u(out, e.len() as u64);
                e.iter().all(|x| ser_value(x, out))
            }
            Err(_) => false,
        },
        SetK::Interval(lo, hi) => {
            out.push(T_INTERVAL);
            put_i(out, *lo);
            put_i(out, *hi);
            true
        }
        SetK::Subset(b) => {
            out.push(T_SUBSET);
            ser_set(b, out)
        }
        SetK::FcnSet(d, r) => {
            out.push(T_FCNSET);
            ser_set(d, out) && ser_set(r, out)
        }
        SetK::RecSet(names, sets) => {
            out.push(T_RECSET);
            put_u(out, names.len() as u64);
            for n in names.iter() {
                put_str(out, *n);
            }
            all(sets, out)
        }
        SetK::Cross(sets) => {
            out.push(T_CROSS);
            put_u(out, sets.len() as u64);
            all(sets, out)
        }
        SetK::Seq(b) => {
            out.push(T_SEQ);
            ser_set(b, out)
        }
        SetK::Inf(k) => {
            out.push(T_INF);
            out.push(*k as u8);
            true
        }
        SetK::Any => {
            out.push(T_ANY);
            true
        }
        SetK::KSubset(k, b) => {
            out.push(T_KSUBSET);
            put_i(out, *k);
            ser_set(b, out)
        }
        SetK::Cup(a, b) => {
            out.push(T_CUP);
            ser_set(a, out) && ser_set(b, out)
        }
        SetK::Cap(a, b) => {
            out.push(T_CAP);
            ser_set(a, out) && ser_set(b, out)
        }
        SetK::Diff(a, b) => {
            out.push(T_DIFF);
            ser_set(a, out) && ser_set(b, out)
        }
        SetK::Union(ss) => {
            out.push(T_UNION);
            put_u(out, ss.len() as u64);
            all(ss, out)
        }
        SetK::Filter(_) => false,
    }
}
/// Appends one variable: the length of its encoding, then the encoding.
pub(crate) fn ser_var(v: &Value, out: &mut Vec<u8>, tmp: &mut Vec<u8>) -> bool {
    match v {
        // scalars: one length byte, written in place
        Value::Bool(_) | Value::Int(_) | Value::Str(_) | Value::Model(_) => {
            let mark = out.len();
            out.push(0);
            ser_value(v, out);
            out[mark] = (out.len() - mark - 1) as u8;
            true
        }
        _ => {
            tmp.clear();
            if !ser_value(v, tmp) {
                return false;
            }
            put_u(out, tmp.len() as u64);
            out.extend_from_slice(tmp);
            true
        }
    }
}
/// Appends the variables of a state; false when one of them cannot be serialized.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn ser_state(s: &StateRef, nvars: usize, out: &mut Vec<u8>) -> bool {
    let mut tmp = Vec::new();
    s.with(|vals| vals[..nvars].iter().all(|v| ser_var(v, out, &mut tmp)))
}
/// The same value by identity: the variable was not touched between a state and its successor.
#[inline]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn same_rc(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Tuple(x), Value::Tuple(y)) => Rc::ptr_eq(x, y),
        (Value::Record(x), Value::Record(y)) => Rc::ptr_eq(x, y),
        (Value::Fcn(x), Value::Fcn(y)) => Rc::ptr_eq(x, y),
        (Value::Set(x), Value::Set(y)) => Rc::ptr_eq(x, y),
        _ => false,
    }
}
/// `ser_state` for a successor `t` of the state `s` whose encoding is `sb` (variable `i` at `spans[i]`):
/// the variables that `t` shares with `s` are copied instead of encoded again.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn ser_successor(t: &StateRef, s: &StateRef, sb: &[u8], spans: &[(usize, usize)], out: &mut Vec<u8>, tmp: &mut Vec<u8>) -> bool {
    t.with(|tv| ser_row(tv, s, sb, spans, out, tmp))
}
/// `ser_successor` for a successor given as a row of variables.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn ser_row(tv: &[Value], s: &StateRef, sb: &[u8], spans: &[(usize, usize)], out: &mut Vec<u8>, tmp: &mut Vec<u8>) -> bool {
    {
        s.with(|sv| {
            for i in 0..spans.len() {
                if same_rc(&tv[i], &sv[i]) {
                    out.extend_from_slice(&sb[spans[i].0..spans[i].1]);
                } else if !ser_var(&tv[i], out, tmp) {
                    return false;
                }
            }
            true
        })
    }
}
/// Where the variables are in the encoding of a state (each span includes the length prefix).
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) fn var_spans(b: &[u8], nvars: usize, spans: &mut Vec<(usize, usize)>) {
    spans.clear();
    let mut pos = 0;
    for _ in 0..nvars {
        let start = pos;
        let len = get_u(b, &mut pos) as usize;
        pos += len;
        spans.push((start, pos));
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Fx(pub(crate) u64);
impl StdHasher for Fx {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut w = [0u8; 8];
            w[..c.len()].copy_from_slice(c);
            self.write_u64(u64::from_le_bytes(w));
        }
    }
    #[inline]
    fn write_u64(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u32(&mut self, x: u32) {
        self.write_u64(x as u64);
    }
    #[inline]
    fn write_usize(&mut self, x: usize) {
        self.write_u64(x as u64);
    }
    /// (mixed: the table takes its low bits, which a product alone leaves the same for keys that differ
    /// only in their high bytes, as the encodings of numbers do)
    #[inline]
    fn finish(&self) -> u64 {
        let mut x = self.0;
        x ^= x >> 33;
        x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
        x ^ (x >> 29)
    }
}
pub(crate) type FxBuild = BuildHasherDefault<Fx>;

/// Rebuilds values. Record field lists and function domains are shared between the values of one
/// thread, as they are between the values the evaluator itself builds.
#[derive(Default)]
pub(crate) struct De {
    names: HashMap<Box<[StrId]>, Rc<Vec<StrId>>, FxBuild>,
    doms: HashMap<Box<[u8]>, Rc<Vec<Value>>, FxBuild>,
    /// the encoded bytes of the domains in `doms`, and how many they may be (0: no bound)
    dom_bytes: usize,
    dom_limit: usize,
    scratch: Vec<StrId>,
}
impl De {
    /// A decoder that shares function domains of at most `bytes` encoded bytes in all.
    pub(crate) fn bounded(bytes: usize) -> De {
        De { dom_limit: bytes, ..Default::default() }
    }
    fn names(&mut self, b: &[u8], pos: &mut usize, n: usize) -> Rc<Vec<StrId>> {
        self.scratch.clear();
        for _ in 0..n {
            self.scratch.push(get_str(b, pos));
        }
        if let Some(r) = self.names.get(&self.scratch[..]) {
            return r.clone();
        }
        let r = Rc::new(self.scratch.clone());
        self.names.insert(self.scratch.clone().into_boxed_slice(), r.clone());
        r
    }
    fn values(&mut self, b: &[u8], pos: &mut usize, n: usize) -> Vec<Value> {
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.value(b, pos));
        }
        out
    }
    fn sets(&mut self, b: &[u8], pos: &mut usize, n: usize) -> Vec<Rc<SetV>> {
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.set(b, pos));
        }
        out
    }
    pub(crate) fn value(&mut self, b: &[u8], pos: &mut usize) -> Value {
        let tag = b[*pos];
        *pos += 1;
        match tag {
            T_FALSE => Value::Bool(false),
            T_TRUE => Value::Bool(true),
            T_INT => Value::Int(get_i(b, pos)),
            T_STR => Value::Str(get_str(b, pos)),
            T_MODEL => Value::Model(get_str(b, pos)),
            T_TUPLE => {
                let n = get_u(b, pos) as usize;
                if n == 0 {
                    return empty_tuple();
                }
                Value::Tuple(TupleV::rc(self.values(b, pos, n)))
            }
            T_RECORD => {
                let n = get_u(b, pos) as usize;
                let names = self.names(b, pos, n);
                Value::Record(Rc::new(RecordV::new(names, self.values(b, pos, n))))
            }
            T_FCN => {
                let n = get_u(b, pos) as usize;
                let len = get_u(b, pos) as usize;
                let key = &b[*pos..*pos + len];
                let dom = match self.doms.get(key) {
                    Some(d) => {
                        *pos += len;
                        d.clone()
                    }
                    None => {
                        let key: Box<[u8]> = key.into();
                        let d = Rc::new(self.values(b, pos, n));
                        if self.doms.len() >= 1 << 16 || (self.dom_limit != 0 && self.dom_bytes >= self.dom_limit) {
                            self.doms.clear();
                            self.dom_bytes = 0;
                        }
                        self.dom_bytes += key.len();
                        self.doms.insert(key, d.clone());
                        d
                    }
                };
                Value::Fcn(Rc::new(FcnV::new(dom, self.values(b, pos, n))))
            }
            _ => {
                *pos -= 1;
                Value::Set(self.set(b, pos))
            }
        }
    }
    fn set(&mut self, b: &[u8], pos: &mut usize) -> Rc<SetV> {
        let tag = b[*pos];
        *pos += 1;
        let k = match tag {
            T_ENUM => {
                let n = get_u(b, pos) as usize;
                SetK::Enum(self.values(b, pos, n))
            }
            T_INTERVAL => {
                let lo = get_i(b, pos);
                SetK::Interval(lo, get_i(b, pos))
            }
            T_SUBSET => SetK::Subset(self.set(b, pos)),
            T_FCNSET => {
                let d = self.set(b, pos);
                SetK::FcnSet(d, self.set(b, pos))
            }
            T_RECSET => {
                let n = get_u(b, pos) as usize;
                let names = self.names(b, pos, n);
                SetK::RecSet(names, self.sets(b, pos, n))
            }
            T_CROSS => {
                let n = get_u(b, pos) as usize;
                SetK::Cross(self.sets(b, pos, n))
            }
            T_SEQ => SetK::Seq(self.set(b, pos)),
            T_INF => {
                let k = b[*pos];
                *pos += 1;
                SetK::Inf(match k {
                    0 => Inf::Nat,
                    1 => Inf::Int,
                    2 => Inf::Real,
                    _ => Inf::String,
                })
            }
            T_ANY => SetK::Any,
            T_KSUBSET => {
                let k = get_i(b, pos);
                SetK::KSubset(k, self.set(b, pos))
            }
            T_CUP | T_CAP | T_DIFF => {
                let x = self.set(b, pos);
                let y = self.set(b, pos);
                match tag {
                    T_CUP => SetK::Cup(x, y),
                    T_CAP => SetK::Cap(x, y),
                    _ => SetK::Diff(x, y),
                }
            }
            T_UNION => {
                let n = get_u(b, pos) as usize;
                SetK::Union(self.sets(b, pos, n))
            }
            t => panic!("corrupt serialized state (tag {})", t),
        };
        Rc::new(SetV::new(k))
    }
    pub(crate) fn state(&mut self, b: &[u8], nvars: usize) -> StateRef {
        let mut pos = 0;
        let mut vals = Vec::with_capacity(nvars);
        for _ in 0..nvars {
            // (a cache of whole variables keyed by their encoding was tried here: slower than decoding)
            let _len = get_u(b, &mut pos);
            vals.push(self.value(b, &mut pos));
        }
        debug_assert_eq!(pos, b.len());
        StateData::new(vals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A string far up the table is written in one byte, and another thread reads it as the same string.
    #[test]
    fn strings_are_short_codes_in_every_thread() {
        for i in 0..5000 {
            str_id(&format!("codec-filler-{i}"));
        }
        let (s, m) = (str_id("codec-test-string"), str_id("codec-test-model-value"));
        assert!(s.0 >= 5000);
        let write = move || {
            let mut b = vec![];
            assert!(ser_value(&Value::Tuple(TupleV::rc(vec![Value::Str(s), Value::Model(m), Value::Str(s)])), &mut b));
            b
        };
        // what was written, as the ids of a string, a model value and a string
        let read = move |b: &[u8]| match De::default().value(b, &mut 0) {
            Value::Tuple(t) => match &t[..] {
                [Value::Str(x), Value::Model(y), Value::Str(z)] => Some((x.0, y.0, z.0)),
                _ => None,
            },
            _ => None,
        };
        let b = write();
        // (the tuple's tag and length, then a tag and a code three times)
        assert_eq!(b.len(), 2 + 3 * 2);
        assert_eq!(read(&b), Some((s.0, m.0, s.0)));
        let there = b.clone();
        // anabasis: another thread of the same check
        let (t1, t2) = (string_table(), string_table());
        let read_there = move || {
            use_string_table(t1);
            read(&there)
        };
        let write_there = move || {
            use_string_table(t2);
            write()
        };
        assert_eq!(std::thread::spawn(read_there).join().unwrap(), Some((s.0, m.0, s.0)));
        assert_eq!(std::thread::spawn(write_there).join().unwrap(), b);
    }
}
