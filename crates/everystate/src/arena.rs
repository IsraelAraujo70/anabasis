//! Per-run arena for allocations that upstream `everystate` leaks with `Box::leak`.
//!
//! This module is part of anabasis, not upstream `everystate` (see `UPSTREAM.md`).
//! Upstream runs as a one-shot binary that exits after a single check, so it leaks
//! parsed modules, definitions, declarations, builtins and the [`crate::eval::Evaluator`]
//! to obtain `'static` references. When anabasis embeds `everystate` in a long-lived
//! process such as `anabasis watch`, wrapping each run in [`run`] records those
//! allocations on the current thread and drops and frees them when the run finishes.

use std::cell::RefCell;

struct Entry {
    ptr: *mut (),
    len: usize,
    drop_fn: unsafe fn(*mut (), usize),
}

impl Drop for Entry {
    fn drop(&mut self) {
        // SAFETY: Each `Entry` is created by `leak` or `leak_slice` from a
        // fresh `Box::into_raw` allocation and stored in `STATE`. `Guard::drop`
        // moves all entries out of `STATE` and drops each one at most once
        // after `f` has returned or unwound and `eval::clear_ev()` has cleared
        // the thread-local evaluator pointer.
        unsafe {
            (self.drop_fn)(self.ptr, self.len);
        }
    }
}

enum State {
    Idle,
    Open(Vec<Entry>),
    Done,
}

thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State::Idle) };
}

unsafe fn drop_box<T>(ptr: *mut (), _len: usize) {
    // SAFETY: `ptr` came from `Box::into_raw(Box::new(x))` for this `T`, and
    // this function is called at most once when the run's arena is torn down.
    unsafe {
        drop(Box::from_raw(ptr.cast::<T>()));
    }
}

unsafe fn drop_boxed_slice<T>(ptr: *mut (), len: usize) {
    let slice = std::ptr::slice_from_raw_parts_mut(ptr.cast::<T>(), len);
    // SAFETY: `ptr` and `len` came from `Box::into_raw(v.into_boxed_slice())`
    // for this `T`, and this function is called at most once when the run's
    // arena is torn down.
    unsafe {
        drop(Box::from_raw(slice));
    }
}

/// Boxes `x` and returns a `'static` reference to it.
///
/// If a [`run`] is open on the current thread, the allocation is recorded and
/// will be dropped and freed when that [`run`] ends. With no run open, this
/// leaks `x` with `Box::leak`, matching upstream `everystate`.
pub fn leak<T: 'static>(x: T) -> &'static T {
    let raw = Box::into_raw(Box::new(x));
    STATE.with(|s| {
        if let State::Open(entries) = &mut *s.borrow_mut() {
            entries.push(Entry {
                ptr: raw.cast::<()>(),
                len: 0,
                drop_fn: drop_box::<T>,
            });
        }
    });
    // SAFETY: `raw` points to a freshly boxed `T`. While a run is open the
    // allocation stays live until `run` tears down its arena (callers must not
    // use references into it after `run` returns); with no run open it is
    // never freed.
    unsafe { &*raw }
}

/// Converts `v` into a boxed slice and returns a `'static` slice reference to it.
///
/// If a [`run`] is open on the current thread, the slice is recorded and will
/// be dropped and freed when that [`run`] ends. With no run open, it is leaked
/// permanently, matching upstream `everystate`.
pub fn leak_slice<T: 'static>(v: Vec<T>) -> &'static [T] {
    let boxed = v.into_boxed_slice();
    let len = boxed.len();
    let raw = Box::into_raw(boxed);
    STATE.with(|s| {
        if let State::Open(entries) = &mut *s.borrow_mut() {
            entries.push(Entry {
                ptr: (raw as *mut T).cast::<()>(),
                len,
                drop_fn: drop_boxed_slice::<T>,
            });
        }
    });
    // SAFETY: `raw` points to a freshly boxed `[T]` of length `len`. While a
    // run is open the allocation stays live until `run` tears down its arena
    // (callers must not use references into it after `run` returns); with no
    // run open it is never freed.
    unsafe { &*raw }
}

/// Runs `f` inside a per-run arena on the current thread and frees every
/// allocation recorded via [`leak`] or [`leak_slice`] when `f` returns or
/// unwinds, newest first, after clearing `eval`'s thread-local `EV`.
///
/// # Contract
///
/// Nothing that points into the run's allocations may be used after `run`
/// returns (whether via the return value, a thread-local, or another thread).
/// The `T: Send` bound enforces the static part of this contract: `Def`,
/// `Decl`, `Node` and `Evaluator` hold `Cell`s (not `Sync`), so `'static`
/// references to them are not `Send` and cannot be returned out of `run`, and
/// `Value` holds `Rc`.
///
/// # Panics
///
/// Panics if called more than once on the same thread (nested or sequentially).
/// The thread's other state (interners, hash-consing table, caches keyed by
/// node address) outlives the run, and a later run on the same thread could
/// reuse a freed node's address and hit a stale entry. Each run gets a thread
/// of its own, as a process of its own did.
pub fn run<T: Send>(f: impl FnOnce() -> T) -> T {
    STATE.with(|s| {
        let mut state = s.borrow_mut();
        match *state {
            State::Idle => *state = State::Open(Vec::new()),
            State::Open(_) => {
                panic!("everystate::arena::run cannot be nested on the same thread");
            }
            State::Done => {
                panic!(
                    "everystate::arena::run can run only once per thread; spawn a fresh thread per check"
                );
            }
        }
    });

    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            crate::eval::clear_ev();
            let mut entries =
                STATE.with(
                    |s| match std::mem::replace(&mut *s.borrow_mut(), State::Done) {
                        State::Open(entries) => entries,
                        _ => Vec::new(),
                    },
                );
            entries.reverse();
            drop(entries);
        }
    }

    let _guard = Guard;
    f()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::{leak, leak_slice, run};

    struct CountDrop(Arc<AtomicUsize>);

    impl Drop for CountDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn leaked_values_are_dropped_when_run_returns() {
        let drops = Arc::new(AtomicUsize::new(0));
        let drops_in = drops.clone();
        std::thread::spawn(move || {
            let sum = run(|| {
                let _a = leak(CountDrop(drops_in.clone()));
                let slice = leak_slice(vec![
                    CountDrop(drops_in.clone()),
                    CountDrop(drops_in.clone()),
                ]);
                assert_eq!(drops_in.load(Ordering::SeqCst), 0);
                slice.len()
            });
            assert_eq!(sum, 2);
            assert_eq!(drops_in.load(Ordering::SeqCst), 3);
        })
        .join()
        .unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn leaked_values_are_dropped_when_run_panics() {
        let drops = Arc::new(AtomicUsize::new(0));
        let drops_in = drops.clone();
        let res = std::thread::spawn(move || {
            run(|| {
                let _a = leak(CountDrop(drops_in.clone()));
                let _b = leak_slice(vec![CountDrop(drops_in.clone())]);
                panic!("boom");
            })
        })
        .join();
        assert!(res.is_err());
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn leak_without_run_is_not_dropped() {
        let drops = Arc::new(AtomicUsize::new(0));
        let drops_in = drops.clone();
        std::thread::spawn(move || {
            let _a = leak(CountDrop(drops_in.clone()));
            let _b = leak_slice(vec![CountDrop(drops_in.clone())]);
        })
        .join()
        .unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn second_run_on_same_thread_panics() {
        let res = std::thread::spawn(|| {
            run(|| 1);
            run(|| 2)
        })
        .join();
        assert!(res.is_err());
    }

    #[test]
    fn nested_run_on_same_thread_panics() {
        let drops = Arc::new(AtomicUsize::new(0));
        let drops_in = drops.clone();
        let res = std::thread::spawn(move || {
            run(|| {
                let _a = leak(CountDrop(drops_in.clone()));
                run(|| 2)
            })
        })
        .join();
        assert!(res.is_err());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}
