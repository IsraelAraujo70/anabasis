//! Bounded retry of transient environment errors (a port still held by the previous owner,
//! a service that is slow to come up) so a recoverable hiccup is not reported as a failure.

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};

/// Default total wait budget when `lifecycle.transient_retry_s` is not set.
pub(super) const DEFAULT_TRANSIENT_RETRY: Duration = Duration::from_secs(20);

/// First pause between attempts; doubles up to [`MAX_DELAY`].
const BASE_DELAY: Duration = Duration::from_millis(250);
const MAX_DELAY: Duration = Duration::from_secs(2);

/// Operating-system level "port already taken" failures, as printed by hooks and services.
/// Deliberately not matching anabasis' own "already in use (still busy after waiting ...)"
/// errors, which already waited their full budget.
pub(super) fn is_port_conflict(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("eaddrinuse") || m.contains("address already in use")
}

pub(super) struct Retried<T> {
    pub result: Result<T>,
    /// How many times `op` ran (1 = no retry happened).
    pub attempts: u32,
}

/// Runs `op`; while it fails with an error `is_transient` accepts and the wait `budget` has not
/// run out, calls `between` (clean up the partial attempt), sleeps with exponential backoff,
/// and tries again. The final error mentions the attempts and the time spent.
pub(super) fn retry_transient<T>(
    budget: Duration,
    base_delay: Duration,
    is_transient: impl Fn(&str) -> bool,
    mut op: impl FnMut() -> Result<T>,
    mut between: impl FnMut(),
) -> Retried<T> {
    let started = Instant::now();
    let mut delay = base_delay.min(MAX_DELAY);
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match op() {
            Ok(value) => {
                return Retried {
                    result: Ok(value),
                    attempts,
                };
            }
            Err(err) => {
                let text = format!("{err:#}");
                let can_retry = is_transient(&text) && started.elapsed() + delay <= budget;
                if !can_retry {
                    let result = if attempts > 1 {
                        Err(anyhow!(
                            "{text} (still failing after {attempts} attempts over {:.1}s)",
                            started.elapsed().as_secs_f32()
                        ))
                    } else {
                        Err(err)
                    };
                    return Retried { result, attempts };
                }
                between();
                std::thread::sleep(delay);
                delay = (delay * 2).min(MAX_DELAY);
            }
        }
    }
}

pub(super) fn retry_default<T>(
    budget: Duration,
    is_transient: impl Fn(&str) -> bool,
    op: impl FnMut() -> Result<T>,
    between: impl FnMut(),
) -> Retried<T> {
    retry_transient(budget, BASE_DELAY, is_transient, op, between)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const FAST: Duration = Duration::from_millis(5);

    #[test]
    fn port_conflicts_are_transient_and_budget_exhaustion_is_not() {
        assert!(is_port_conflict(
            "Error: listen EADDRINUSE: address already in use :::4010"
        ));
        assert!(is_port_conflict(
            "bind: Address already in use (os error 98)"
        ));
        assert!(!is_port_conflict(
            "provider 'x' loopback port 127.0.0.1:1 is already in use (still busy after waiting 10s)"
        ));
        assert!(!is_port_conflict("exit status 1: boom"));
    }

    #[test]
    fn retries_a_transient_error_until_it_passes() {
        let calls = Cell::new(0);
        let cleaned = Cell::new(0);
        let out = retry_transient(
            Duration::from_secs(5),
            FAST,
            is_port_conflict,
            || {
                calls.set(calls.get() + 1);
                if calls.get() < 3 {
                    Err(anyhow!("listen EADDRINUSE :::4010"))
                } else {
                    Ok("up")
                }
            },
            || cleaned.set(cleaned.get() + 1),
        );
        assert_eq!(out.result.unwrap(), "up");
        assert_eq!(out.attempts, 3);
        assert_eq!(
            cleaned.get(),
            2,
            "partial attempts are cleaned before each retry"
        );
    }

    #[test]
    fn gives_up_inside_the_budget_and_says_how_hard_it_tried() {
        let started = Instant::now();
        let out: Retried<()> = retry_transient(
            Duration::from_millis(120),
            FAST,
            is_port_conflict,
            || Err(anyhow!("EADDRINUSE")),
            || {},
        );
        let msg = format!("{:#}", out.result.unwrap_err());
        assert!(msg.contains("EADDRINUSE"), "{msg}");
        assert!(msg.contains("still failing after"), "{msg}");
        assert!(out.attempts > 1);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "retry must stay bounded"
        );
    }

    #[test]
    fn a_non_transient_error_is_not_retried() {
        let calls = Cell::new(0);
        let out: Retried<()> = retry_transient(
            Duration::from_secs(5),
            FAST,
            is_port_conflict,
            || {
                calls.set(calls.get() + 1);
                Err(anyhow!("env refused by up"))
            },
            || {},
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(out.attempts, 1);
        assert_eq!(
            format!("{:#}", out.result.unwrap_err()),
            "env refused by up"
        );
    }

    #[test]
    fn zero_budget_never_retries() {
        let calls = Cell::new(0);
        let out: Retried<()> = retry_transient(
            Duration::ZERO,
            FAST,
            |_| true,
            || {
                calls.set(calls.get() + 1);
                Err(anyhow!("slow"))
            },
            || {},
        );
        assert_eq!(calls.get(), 1);
        assert!(out.result.is_err());
    }
}
