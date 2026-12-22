//! Two interners: `Name` for identifiers / operator names (arbitrary order), and `StrId` for TLA+
//! strings and model values, whose ids reproduce TLC's "order of first interning" (see TLC_NOTES 1.1).
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// The interners' tables, the lexer's keywords and the loader's name tables hash with the Fx hash of
/// `codec`: much cheaper than SipHash on short keys, but no defence against keys chosen to collide
/// (HashDoS), which does not matter here, since the keys come from the user's own spec files.
pub type FxHashMap<K, V> = HashMap<K, V, crate::codec::FxBuild>;
pub type FxHashSet<K> = std::collections::HashSet<K, crate::codec::FxBuild>;

#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Name(pub u32);
#[derive(Copy, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct StrId(pub u32);

#[derive(Default)]
struct Interner {
    map: FxHashMap<Rc<str>, u32>,
    items: Vec<Rc<str>>,
}
impl Interner {
    fn get(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.map.get(s) {
            return i;
        }
        let i = self.items.len() as u32;
        let r: Rc<str> = Rc::from(s);
        self.items.push(r.clone());
        self.map.insert(r, i);
        i
    }
}

/// The process-wide string table: ids are positions in first-seen order and are the same in every
/// thread, so that value order and fingerprints agree between parallel workers. Only the main thread
/// adds strings; every thread keeps a cache in front of the table, so the lock is taken once per string
/// and thread.
#[derive(Default)]
struct GlobalStrs {
    map: FxHashMap<Arc<str>, u32>,
    items: Vec<Arc<str>>,
}
impl GlobalStrs {
    fn add(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.map.get(s) {
            return i;
        }
        let i = self.items.len() as u32;
        let a: Arc<str> = Arc::from(s);
        self.items.push(a.clone());
        self.map.insert(a, i);
        i
    }
}
// anabasis: upstream checks one model per process and keeps this state in statics. anabasis checks
// many models in one process, on threads side by side: string ids decide the order of values, so a
// table shared between checks would make the order one check sees (and which counterexample it finds)
// depend on the checks before it. Each thread starts with state of its own; the workers of a parallel
// search take their main thread's (`par`).
/// The state the threads of one check share.
#[derive(Clone, Default)]
pub struct StringTable(Arc<PerCheck>);
#[derive(Default)]
struct PerCheck {
    strs: Mutex<Option<GlobalStrs>>,
    /// see `arm_late`
    late: AtomicU8,
    /// the names of the model values made so far, by the configuration or TLCModelValue
    model_values: Mutex<std::collections::BTreeSet<String>>,
    codes: Mutex<crate::codec::Codes>,
    /// the workers of the search beyond the first: what `-workers` asks for, until the specification
    /// reads TLCGet("config")
    more_workers: std::sync::atomic::AtomicUsize,
}
thread_local! {
    static GLOBAL_STRS: RefCell<StringTable> = RefCell::new(StringTable::default());
}
/// The string table this thread interns into.
pub fn string_table() -> StringTable {
    GLOBAL_STRS.with(|t| t.borrow().clone())
}
/// The codes of strings (`codec::CODES` upstream).
pub(crate) fn with_codes<T>(f: impl FnOnce(&mut crate::codec::Codes) -> T) -> T {
    let table = string_table();
    let mut g = table.0.codes.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}
/// How many workers the search of this check has (`eval::WORKERS` upstream).
pub fn workers() -> usize {
    GLOBAL_STRS.with(|t| t.borrow().0.more_workers.load(Relaxed)) + 1
}
pub fn set_workers(n: usize) {
    GLOBAL_STRS.with(|t| t.borrow().0.more_workers.store(n.max(1) - 1, Relaxed));
}
/// Makes this thread intern into `table` (a worker of a parallel search, before it starts).
pub fn use_string_table(table: StringTable) {
    GLOBAL_STRS.with(|t| *t.borrow_mut() = table);
}

// anabasis: `LATE`, a static upstream, is one per check: `PerCheck::late`.
// TLC makes some names of its own (`tlcstrings::LATE`) after it has evaluated the constant definitions
// and before it evaluates anything else. Constant definitions are evaluated here when first used, so
// those names are interned just before the first string that is made outside one: 0 before the first
// model is built, 1 while they wait, 2 when they are in the table.
thread_local! {
    /// How many constant definitions this thread is evaluating, one inside the other.
    static IN_CONST: Cell<u32> = const { Cell::new(0) };
}
pub fn arm_late() {
    GLOBAL_STRS.with(|t| {
        let _ = t.borrow().0.late.compare_exchange(0, 1, Relaxed, Relaxed);
    });
}
/// Whether TLC's later names still wait: only then does it matter which strings a constant definition makes.
#[inline]
pub fn late_waits() -> bool {
    GLOBAL_STRS.with(|t| t.borrow().0.late.load(Relaxed)) == 1
}
/// Held while a constant definition is evaluated.
pub struct InConst;
impl InConst {
    pub fn enter() -> InConst {
        IN_CONST.with(|c| c.set(c.get() + 1));
        InConst
    }
}
impl Drop for InConst {
    fn drop(&mut self) {
        IN_CONST.with(|c| c.set(c.get() - 1));
    }
}

/// Ids from here on are private to one worker thread: a string that worker made and the table does not
/// have. They are numbered across all threads (`NEXT_PROVISIONAL`), so an id that reached another thread
/// by mistake is found in no list there instead of standing for another string.
pub(crate) const PROVISIONAL: u32 = 0x4000_0000;
static NEXT_PROVISIONAL: AtomicU32 = AtomicU32::new(PROVISIONAL);

#[derive(Default)]
struct StrCache {
    map: FxHashMap<Rc<str>, u32>,
    items: Vec<Option<Rc<str>>>,
    /// this worker's private ids and their strings, by id
    provisional: Vec<(u32, Rc<str>)>,
}
impl StrCache {
    /// Called for a string not in `map`, or whose entry there is a private id.
    #[cold]
    fn slow_id(&mut self, s: &str) -> u32 {
        let i = {
            let table = string_table();
            let mut g = table.0.strs.lock().unwrap_or_else(|e| e.into_inner());
            let g = g.get_or_insert_with(GlobalStrs::default);
            match g.map.get(s) {
                Some(&i) => i,
                None if is_worker() => {
                    // A worker must not decide the position of a new string in the global order: the
                    // state being evaluated goes back to the sequential search, which interns the string
                    // in its turn. Until then the worker computes with a private id, the same one each
                    // time, and each evaluation that meets it goes back too: its states would carry the
                    // id to threads that do not know it (`codec::new_code`).
                    worker_impure("a string first created during the search");
                    MADE_PRIVATE.with(|c| c.set(true));
                    if let Some(&i) = self.map.get(s) {
                        return i;
                    }
                    let i = NEXT_PROVISIONAL.fetch_add(1, Relaxed);
                    assert!(i < u32::MAX, "too many strings made by the workers");
                    let r: Rc<str> = Rc::from(s);
                    self.provisional.push((i, r.clone()));
                    self.map.insert(r, i);
                    return i;
                }
                None => {
                    if table.0.late.load(Relaxed) == 1 && IN_CONST.with(|c| c.get()) == 0 {
                        // TLC's own later names are older than this string (see `arm_late`)
                        table.0.late.store(2, Relaxed);
                        for t in crate::tlcstrings::LATE {
                            g.add(t);
                        }
                    }
                    g.add(s)
                }
            }
        };
        // (a private id this worker used for the string is replaced: the table has it now)
        let r: Rc<str> = Rc::from(s);
        self.put(i, r.clone());
        self.map.insert(r, i);
        i
    }
    fn put(&mut self, i: u32, r: Rc<str>) {
        let i = i as usize;
        if i >= self.items.len() {
            self.items.resize(i + 1, None);
        }
        self.items[i] = Some(r);
    }
    #[cold]
    fn slow_str(&mut self, i: u32) -> Rc<str> {
        if i >= PROVISIONAL {
            return match self.provisional.binary_search_by_key(&i, |p| p.0) {
                Ok(k) => self.provisional[k].1.clone(),
                Err(_) => panic!("string id {i:#x} is private to another thread"),
            };
        }
        let r: Rc<str> = {
            let table = string_table();
            let g = table.0.strs.lock().unwrap_or_else(|e| e.into_inner());
            Rc::from(&*g.as_ref().expect("string table").items[i as usize])
        };
        self.put(i, r.clone());
        self.map.insert(r.clone(), i);
        r
    }
}

thread_local! {
    static NAMES: RefCell<Interner> = RefCell::new(Interner::default());
    static STRS: RefCell<StrCache> = RefCell::new(StrCache::default());
    /// Set on the threads of parallel workers (see `worker_impure`).
    static WORKER: Cell<bool> = const { Cell::new(false) };
    static IMPURE: Cell<Option<&'static str>> = const { Cell::new(None) };
    /// Set once this worker has made a private string id (`StrCache::slow_id`). From then on everything
    /// it evaluates goes back to the sequential search (`take_impure`), until it is replaced at the end
    /// of the level: a value it remembered (the memo of a recursive function, a lazy thunk, `TLCCache`)
    /// can hold a private id without the evaluation that uses it making a string, and private ids are
    /// ordered as this worker met their strings, not as the sequential search will.
    static MADE_PRIVATE: Cell<bool> = const { Cell::new(false) };
    /// How many effects or order-dependent reads (`worker_impure`, printing) this thread has met.
    static EFFECTS: Cell<u64> = const { Cell::new(0) };
}

/// The number of effects or order-dependent reads met on this thread so far (see `note_effect`).
#[inline]
pub fn effects() -> u64 {
    EFFECTS.with(|c| c.get())
}
/// Counts an effect, or a read of something that is not a function of the state (`effects`): while the
/// initial states are enumerated, a value whose evaluation met one is computed again at every use, as
/// in TLC (`Evaluator::force_cell`).
#[inline]
pub fn note_effect() {
    EFFECTS.with(|c| c.set(c.get() + 1));
}

/// Marks the current thread as a parallel worker.
#[cfg(not(target_arch = "wasm32"))]
pub fn set_worker(on: bool) {
    WORKER.with(|w| w.set(on));
}
#[inline]
pub fn is_worker() -> bool {
    WORKER.with(|w| w.get())
}
/// Called where evaluation has an effect, or reads something, that depends on the order in which the
/// states are explored (printing, TLCSet / TLCGet registers, random choices, I/O, a new string). On a
/// worker thread it records the reason and returns true: the caller must not perform the effect, and the
/// state being expanded is handed back to the sequential search. Always false on the main thread.
#[inline]
pub fn worker_impure(what: &'static str) -> bool {
    note_effect();
    if !is_worker() {
        return false;
    }
    IMPURE.with(|c| {
        if c.get().is_none() {
            c.set(Some(what));
        }
    });
    true
}
/// Whether `worker_impure` recorded a reason on this thread since the last `take_impure`: what is being
/// evaluated is to be thrown away, and nothing made by it is to be remembered.
#[inline]
pub fn impure_pending() -> bool {
    IMPURE.with(|c| c.get().is_some()) || MADE_PRIVATE.with(|c| c.get())
}
/// The first reason recorded by `worker_impure` on this thread since the last call; always one on a
/// worker that has made a private string id (`MADE_PRIVATE`).
#[cfg(not(target_arch = "wasm32"))]
pub fn take_impure() -> Option<&'static str> {
    IMPURE.with(|c| c.take()).or_else(|| MADE_PRIVATE.with(|c| c.get()).then_some("a string first created during the search"))
}
/// What a builtin returns on a worker thread instead of performing an order-dependent effect.
#[cold]
pub fn impure_err<T>() -> R<T> {
    eval_err("this operator is evaluated by the sequential search only".to_string())
}

pub fn name(s: &str) -> Name {
    NAMES.with(|n| Name(n.borrow_mut().get(s)))
}
pub fn name_str(n: Name) -> Rc<str> {
    NAMES.with(|t| t.borrow().items[n.0 as usize].clone())
}
/// Interns a TLA+ string; the id is its position in first-seen order.
pub fn str_id(s: &str) -> StrId {
    STRS.with(|n| {
        let mut n = n.borrow_mut();
        match n.map.get(s) {
            Some(&i) if i < PROVISIONAL => StrId(i),
            _ => StrId(n.slow_id(s)),
        }
    })
}
/// 64-bit hash of the bytes of a string (FNV-1a, then a multiply-xorshift finalizer); never 0.
fn content_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h = (h ^ *b as u64).wrapping_mul(0x0000_0100_0000_01B3);
    }
    h ^= h >> 32;
    h = h.wrapping_mul(0xD6E8_FEB8_6659_FD93);
    h ^= h >> 32;
    h | (h == 0) as u64
}
thread_local! {
    /// Content hash of each string this thread has fingerprinted, by id (0: not computed yet), and the
    /// table's (pointer, length) for `str_hash` to read without a borrow.
    static STR_HASH_TABLE: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    static STR_HASHES: Cell<(*const u64, usize)> = const { Cell::new((std::ptr::null(), 0)) };
}
/// Hash of the text of a string / model value. Fingerprints are built from it, so they depend on what a
/// state contains and not on string ids: the same in every thread and for every order of interning.
#[inline]
pub fn str_hash(id: StrId) -> u64 {
    let (p, len) = STR_HASHES.with(|c| c.get());
    if (id.0 as usize) < len {
        // SAFETY: the table belongs to this thread, and the pointer and length are refreshed whenever it
        // is resized (`str_hash_slow`); the index was just checked.
        let h = unsafe { *p.add(id.0 as usize) };
        if h != 0 {
            return h;
        }
    }
    str_hash_slow(id)
}
#[cold]
fn str_hash_slow(id: StrId) -> u64 {
    let h = content_hash(&str_of(id));
    if id.0 < PROVISIONAL {
        STR_HASH_TABLE.with(|t| {
            let mut t = t.borrow_mut();
            let i = id.0 as usize;
            if i >= t.len() {
                t.resize((i + 1).next_power_of_two(), 0);
            }
            t[i] = h;
            STR_HASHES.with(|c| c.set((t.as_ptr(), t.len())));
        });
    }
    h
}
pub fn str_of(id: StrId) -> Rc<str> {
    STRS.with(|t| {
        let mut t = t.borrow_mut();
        if let Some(Some(r)) = t.items.get(id.0 as usize) {
            return r.clone();
        }
        t.slow_str(id.0)
    })
}

impl std::fmt::Display for Name {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&name_str(*self))
    }
}

thread_local! {
    static MV_TYPES: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}
/// Type letter of a typed model value ("a_1" has type 'a'); None for untyped ones. Cached per string id.
static ANY_TYPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[inline]
pub fn any_typed() -> bool {
    ANY_TYPED.load(std::sync::atomic::Ordering::Relaxed)
}
/// Creates (the id of) a model value; remembers whether any typed model value exists, so that the type
/// checks in comparisons cost nothing in the common untyped case.
pub fn model_value(name: &str) -> StrId {
    let b = name.as_bytes();
    if b.len() > 2 && b[1] == b'_' {
        ANY_TYPED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let table = string_table();
    let mut made = table.0.model_values.lock().unwrap_or_else(|e| e.into_inner());
    if !made.contains(name) {
        made.insert(name.to_string());
    }
    str_id(name)
}
/// Is there a model value of this name? What reads values from outside (CBOR) must not make one.
pub fn is_model_value(name: &str) -> bool {
    string_table().0.model_values.lock().unwrap_or_else(|e| e.into_inner()).contains(name)
}
pub fn model_type(id: StrId) -> Option<u8> {
    if !any_typed() || id.0 >= PROVISIONAL {
        return None;
    }
    MV_TYPES.with(|c| {
        let mut c = c.borrow_mut();
        let i = id.0 as usize;
        if i >= c.len() {
            c.resize(i + 1, 255);
        }
        if c[i] == 255 {
            let s = str_of(id);
            let b = s.as_bytes();
            c[i] = if b.len() > 2 && b[1] == b'_' { b[0] } else { 0 };
        }
        if c[i] == 0 { None } else { Some(c[i]) }
    })
}

pub type Loc = [u32; 4];

#[derive(Debug, Clone)]
pub struct TlaError {
    pub msg: String,
    pub loc: Option<Loc>,
    pub module: Option<String>,
    pub kind: &'static str,
    /// Raised while the values of a function constructor were computed (`in_fcn`).
    pub in_fcn: bool,
}

#[derive(Debug)]
pub enum Fail {
    /// Control flow: the first satisfying assignment was found (ENABLED, \cdot as a predicate).
    Found,
    Tla(TlaError),
    /// The checker aborts with a final status (incomplete successor, illegal initial state).
    Check { status: &'static str, message: String },
}
pub type R<T> = Result<T, Box<Fail>>;

pub fn err<T>(kind: &'static str, msg: String) -> R<T> {
    Err(Box::new(Fail::Tla(TlaError { msg, loc: None, module: None, kind, in_fcn: false })))
}
/// Marks an error raised in the body of a function constructor. TLC builds such a function inside its
/// value (FcnLambdaValue.toFcnRcd), and its second pass over the step reports what fails there as
/// "TLC was unable to fingerprint", with exit status 75 whatever the error (`Checker::second_pass`).
/// Not a stack overflow, which the value does not catch.
#[cold]
#[inline(never)]
pub fn in_fcn(mut e: Box<Fail>) -> Box<Fail> {
    if let Fail::Tla(t) = &mut *e {
        t.in_fcn = t.kind != "stack" && t.kind != "deep";
    }
    e
}
/// Takes the mark of `in_fcn` off: TLC evaluates a VIEW outside its second pass's tool, so a function
/// value there has no source and its error is the error's own.
#[cold]
#[inline(never)]
pub fn not_in_fcn(mut e: Box<Fail>) -> Box<Fail> {
    if let Fail::Tla(t) = &mut *e {
        t.in_fcn = false;
    }
    e
}
pub fn eval_err<T>(msg: String) -> R<T> {
    err("eval", msg)
}
/// An error of an operator of a standard or community module. In TLC these are EvalExceptions with an
/// error code of their own, and every other evaluation error is a general one: the two are reported
/// differently and end the run with different exit statuses (`Checker::failed`).
pub fn module_err<T>(msg: String) -> R<T> {
    err("module", msg)
}
/// The error for a set with more elements than TLC counts or keeps: a general error, with a kind of
/// its own for the operators that report it as the error of their Java method (`Cardinality`).
pub fn count_err<T>(msg: String) -> R<T> {
    err("count", msg)
}
/// The same where TLC raises it under an error code (TLC_MODULE_OVERFLOW: SubsetValue.size,
/// SetOfRcdsValue.size). The search reports it as a general error all the same; a simulation
/// prints it as it is (`Sim::thrown`).
pub fn count_coded_err<T>(msg: String) -> R<T> {
    err("count-coded", msg)
}
/// The error for a set of more elements than TLC keeps of a set it builds element by element
/// (TLCGlobals.setBound, a million). General as well, but TLC's exception for it has a class of its
/// own, which its report names and which a simulation reports with the statistics.
pub fn bound_err<T>() -> R<T> {
    err("count-bound", "Attempted to construct a set with too many elements (>1000000).".into())
}
/// The class TLC names in its report of a general error of this kind, when not RuntimeException.
pub fn exception_of(e: &Fail) -> Option<&'static str> {
    matches!(e, Fail::Tla(t) if t.kind == "count-bound").then_some("util.WrongInvocationException")
}
/// The text of an error of one of these three kinds.
pub fn count_msg(e: &Fail) -> Option<&str> {
    match e {
        Fail::Tla(t) if t.kind.starts_with("count") => Some(&t.msg),
        _ => None,
    }
}
/// The error of a module's operator as a general one: where TLC's Java method for the operator fails
/// with an exception that is not the module's own, whatever our text for it says.
pub fn general<T>(r: R<T>) -> R<T> {
    r.map_err(|mut e| {
        if let Fail::Tla(t) = &mut *e {
            if t.kind == "module" {
                t.kind = "eval";
            }
        }
        e
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker computes with a private id for a string the table does not have, and from then on goes
    /// back to the sequential search with everything it evaluates, even what makes no string (a memo may
    /// hand it the private id). Once the main thread has made the string, the worker uses the table's id:
    /// its own would reach threads that know nothing of it (a crash), or that have a private id of that
    /// number for another string.
    #[test]
    fn a_worker_gives_up_its_private_id_once_the_table_has_the_string() {
        let worker = |s: &'static str| {
            let table = string_table(); // anabasis: a worker of the same check
            std::thread::spawn(move || {
                use_string_table(table);
                set_worker(true);
                let a = str_id(s);
                let first = take_impure().is_some();
                let b = str_id(s);
                let again = take_impure().is_some();
                let still = take_impure().is_some();
                (a, first, b, again && still, str_of(a).to_string())
            })
            .join()
            .unwrap()
        };
        let (a, first, b, again, text) = worker("intern-test-one");
        assert!(a.0 >= PROVISIONAL && first && b == a && again && text == "intern-test-one");
        // another worker's private ids are not this one's
        let (c, ..) = worker("intern-test-two");
        assert!(c.0 >= PROVISIONAL && c != a);
        let (tx, rx) = std::sync::mpsc::channel();
        let (back, made) = std::sync::mpsc::channel();
        let table = string_table();
        let w = std::thread::spawn(move || {
            use_string_table(table);
            set_worker(true);
            let p = str_id("intern-test-three");
            take_impure();
            tx.send(()).unwrap();
            made.recv().unwrap();
            let q = str_id("intern-test-three");
            (p, q, take_impure(), std::panic::catch_unwind(|| str_of(c)).is_err())
        });
        rx.recv().unwrap();
        let m = str_id("intern-test-three");
        back.send(()).unwrap();
        let (p, q, impure, foreign) = w.join().unwrap();
        assert!(p.0 >= PROVISIONAL && m.0 < PROVISIONAL);
        assert_eq!(q, m);
        assert!(impure.is_some());
        // a private id of another worker is no string here
        assert!(foreign);
    }
}
