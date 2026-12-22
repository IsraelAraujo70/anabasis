//! anabasis: a run inside `arena::run`, on a thread of its own, leaves
//! nothing on the heap when it ends (#141; see UPSTREAM.md). Not upstream's.
//!
//! The only test of this binary: it counts every allocation of the process.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};

use everystate::host::{Host, HostRef};

/// The bytes and the blocks the process holds.
static BYTES: AtomicIsize = AtomicIsize::new(0);
static BLOCKS: AtomicIsize = AtomicIsize::new(0);

struct Counting;

// SAFETY: every call goes to `System` unchanged; the counters only observe.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
            BLOCKS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            BYTES.fetch_add(layout.size() as isize, Ordering::Relaxed);
            BLOCKS.fetch_add(1, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
        unsafe { System.dealloc(p, layout) };
        BYTES.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        BLOCKS.fetch_sub(1, Ordering::Relaxed);
    }
    unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let q = unsafe { System.realloc(p, layout, size) };
        if !q.is_null() {
            BYTES.fetch_add(size as isize - layout.size() as isize, Ordering::Relaxed);
        }
        q
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// What the generated models and hand-written specs lean on: `LET` groups
/// (nested, with a parameter, with a recursive function, rebinding a record
/// with `EXCEPT`), a `LAMBDA` argument and `CHOOSE`.
const SPEC: &str = r"---- MODULE LetRun ----
EXTENDS Naturals, FiniteSets, Sequences

VARIABLES n, seen, log

Apply(F(_), v) == F(v)

Max(S) == CHOOSE s \in S : \A t \in S : s >= t

Init ==
    /\ n = 0
    /\ seen = {}
    /\ log = <<>>

Step ==
    LET next == n + 1
        pair == [lo |-> n, hi |-> next]
        moved == [pair EXCEPT !.hi = @ + 1]
        swapped == [moved EXCEPT !.lo = moved.hi]
        Scale(k) == k * next
        bumped == Apply(LAMBDA v : v + next, n)
        widest == LET all == seen \cup {pair.hi, bumped} IN Max(all)
    IN  /\ n < 3
        /\ n' = next
        /\ seen' = seen \cup {Scale(2), widest, swapped.lo}
        /\ log' = Append(log, pair)

Reset ==
    LET last == IF log = <<>> THEN 0 ELSE log[Len(log)].hi
    IN  /\ n = 3
        /\ last = 3
        /\ n' = 0
        /\ seen' = {}
        /\ log' = <<>>

Next == Step \/ Reset

Bounded ==
    LET size == Cardinality(seen)
        f[i \in 0..3] == IF i = 0 THEN 0 ELSE f[i - 1] + 1
    IN  size <= 9 /\ f[n] = n

====
";

const CFG: &str = "INIT Init\nNEXT Next\nINVARIANT Bounded\n";

/// The spec and its configuration, in memory; keeps what the run prints.
struct Files(RefCell<String>);

impl Files {
    fn file(path: &str) -> Option<&'static str> {
        match path.rsplit('/').next() {
            Some("LetRun.tla") => Some(SPEC),
            Some("LetRun.cfg") => Some(CFG),
            _ => None,
        }
    }
}

impl Host for Files {
    fn read_file(&self, path: &str) -> Result<Vec<u8>, String> {
        Files::file(path)
            .map(|text| text.as_bytes().to_vec())
            .ok_or_else(|| path.to_owned())
    }
    fn write_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
        Err(path.to_owned())
    }
    fn append_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
        Err(path.to_owned())
    }
    fn exists(&self, path: &str) -> bool {
        Files::file(path).is_some()
    }
    fn env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    fn exec(
        &self,
        _: &[String],
        _: Option<&[(String, String)]>,
    ) -> Result<(i32, String, String), String> {
        Err("no command".to_owned())
    }
    fn print(&self, s: &str) {
        self.0.borrow_mut().push_str(s);
    }
    fn now_ms(&self) -> f64 {
        0.0
    }
}

/// One check of the spec, as anabasis runs one: on a thread of its own,
/// inside `arena::run`. Its exit status and what it printed.
fn check(workers: &str) -> (i32, String) {
    let workers = workers.to_owned();
    std::thread::spawn(move || {
        let files = Rc::new(Files(RefCell::new(String::new())));
        let host: HostRef = files.clone();
        let argv = ["-workers", &workers, "-config", "LetRun.cfg", "LetRun.tla"].map(str::to_owned);
        let status = everystate::arena::run(|| everystate::cli::run_cli(&argv, host, &[]));
        (status, files.0.take())
    })
    .join()
    .expect("the run does not panic")
}

#[test]
fn a_run_leaves_nothing_on_the_heap() {
    // Every level goes to the workers, however small.
    // SAFETY: the only test of the process, before it starts a thread.
    unsafe { std::env::set_var("EVERYSTATE_PAR_MIN", "1") };
    for workers in ["1", "3"] {
        leaves_nothing(workers);
    }
}

fn leaves_nothing(workers: &str) {
    // What the process sets up once (the first runs) is not a run's.
    for _ in 0..2 {
        check(workers);
    }
    let (bytes, blocks) = (BYTES.load(Ordering::SeqCst), BLOCKS.load(Ordering::SeqCst));
    const RUNS: isize = 8;
    for _ in 0..RUNS {
        let (status, printed) = check(workers);
        assert_eq!(status, 0, "{printed}");
        assert!(printed.contains("4 distinct states found"), "{printed}");
    }
    let bytes = BYTES.load(Ordering::SeqCst) - bytes;
    let blocks = BLOCKS.load(Ordering::SeqCst) - blocks;
    eprintln!(
        "run_memory: {RUNS} runs with {workers} workers left {bytes} bytes in {blocks} blocks"
    );
    assert!(
        blocks == 0 && bytes <= 64 * RUNS,
        "{RUNS} runs with {workers} workers left {bytes} bytes in {blocks} blocks on the heap"
    );
}
