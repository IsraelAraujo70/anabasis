//! Shares the machine's cores among the checks that run at the same time.

use std::sync::Mutex;

/// The number of cores this process may use.
pub fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get())
}

struct State {
    /// Workers no running check holds.
    free: usize,
    /// Runners (`--jobs`) without a check.
    idle: usize,
    /// Checks that have not started.
    pending: usize,
}

/// `total` workers for up to `jobs` checks at a time. A check that starts gets
/// an equal share of what is free, counting the checks about to start beside it:
/// `--jobs` splits the workers instead of multiplying them, and the last checks
/// of a run get what the finished ones held. Every check has at least one, so
/// only `jobs > total` goes past `total`.
pub struct Pool(Mutex<State>);

impl Pool {
    pub fn new(total: usize, jobs: usize, checks: usize) -> Pool {
        Pool(Mutex::new(State {
            free: total,
            idle: jobs,
            pending: checks,
        }))
    }

    /// The workers of a check that starts now, at most `cap` of them. They go
    /// back when the share is dropped.
    pub fn take(&self, cap: Option<usize>) -> Share<'_> {
        let mut s = self.lock();
        s.pending = s.pending.saturating_sub(1);
        s.idle = s.idle.saturating_sub(1);
        let starting = 1 + s.idle.min(s.pending);
        let held = s.free.div_ceil(starting).min(cap.unwrap_or(usize::MAX));
        s.free -= held;
        Share { pool: self, held }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub struct Share<'a> {
    pool: &'a Pool,
    held: usize,
}

impl Share<'_> {
    pub fn count(&self) -> usize {
        self.held.max(1)
    }
}

impl Drop for Share<'_> {
    fn drop(&mut self) {
        let mut s = self.pool.lock();
        s.free += self.held;
        s.idle += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::Pool;

    #[test]
    fn jobs_split_the_workers_and_never_multiply_them() {
        let pool = Pool::new(4, 3, 10);
        let (a, b, c) = (pool.take(None), pool.take(None), pool.take(None));
        assert_eq!((a.count(), b.count(), c.count()), (2, 1, 1));
    }

    #[test]
    fn the_last_check_gets_what_the_finished_ones_held() {
        let pool = Pool::new(4, 2, 3);
        let (a, b) = (pool.take(None), pool.take(None));
        assert_eq!((a.count(), b.count()), (2, 2));
        drop(a);
        drop(b);
        assert_eq!(pool.take(None).count(), 4);
    }

    #[test]
    fn a_cap_leaves_the_rest_to_the_others() {
        let pool = Pool::new(8, 2, 2);
        let a = pool.take(Some(1));
        assert_eq!(a.count(), 1);
        assert_eq!(pool.take(None).count(), 7);
    }

    #[test]
    fn more_jobs_than_workers_give_each_check_one() {
        let pool = Pool::new(2, 4, 4);
        let shares: Vec<_> = (0..4).map(|_| pool.take(None)).collect();
        assert!(shares.iter().all(|s| s.count() == 1));
        drop(shares);
        assert_eq!(pool.lock().free, 2);
    }
}
