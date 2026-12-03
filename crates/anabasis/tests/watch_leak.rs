//! Regression test for issue #141: repeated in-process `everystate` checks
//! (as `anabasis watch` runs on every save) must keep resident memory bounded
//! instead of leaking every parsed module, definition and evaluator.

#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::time::Instant;

use anabasis::check::{Checker, Promise, Verdict};
use anabasis_corpus::cases_dir;
use common::{TempDir, copy_project};

const ROUNDS: usize = 200;
const WARMUP: usize = 20;

// Measured on Cloud Run (x86_64 Linux, 200 rounds after 20-round warmup):
//   - unfixed (no `arena::run`): +99,208 KiB (~96.9 MiB; ~551 KiB/round)
//   - fixed (5 runs): +108, +144, +124, +120, +128 KiB (max 144 KiB)
// 4 MiB (4,096 KiB) is 24x below unfixed growth and 28x above the largest
// fixed growth.
const MAX_GROWTH_KIB: u64 = 4 * 1024;

/// Current resident set size (`VmRSS`) of this process in KiB, from `/proc/self/status`.
fn rss_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb = rest
                .split_whitespace()
                .next()
                .expect("VmRSS value in /proc/self/status");
            return kb.parse::<u64>().expect("parse VmRSS KiB");
        }
    }
    panic!("VmRSS line missing from /proc/self/status");
}

#[test]
fn repeated_in_process_checks_do_not_leak_resident_memory() {
    let dir = TempDir::new("watch-leak");
    copy_project(&cases_dir().join("02-order-ship-cancel/buggy"), &dir.0);

    let start = Instant::now();
    let mut rss_after_warmup = 0u64;
    let mut rss_end = 0u64;
    let mut rss_max_after_warmup = 0u64;
    let mut total_runs = 0usize;

    for round in 1..=ROUNDS {
        let report = anabasis::check_project(&dir.0, Checker::everystate(), None)
            .unwrap_or_else(|e| panic!("round {round}: {e:?}"));

        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "round {round}: expected terminal-is-final violated"
        );
        assert_eq!(
            report.verdict(Promise::TransitionIsGuarded),
            Verdict::Violated,
            "round {round}: expected transition-is-guarded violated"
        );
        assert_eq!(
            report.verdict(Promise::NoStaleTransition),
            Verdict::Violated,
            "round {round}: expected no-stale-transition violated"
        );
        assert_eq!(
            report.verdict(Promise::NoDeadState),
            Verdict::Holds,
            "round {round}: expected no-dead-state holds"
        );

        let runs: usize = report.entities.iter().map(|e| e.runs).sum();
        assert!(runs > 0, "round {round}: expected at least one checker run");
        total_runs += runs;

        let rss = rss_kib();
        if round == WARMUP {
            rss_after_warmup = rss;
            rss_max_after_warmup = rss;
        } else if round > WARMUP {
            rss_max_after_warmup = rss_max_after_warmup.max(rss);
        }
        if round == ROUNDS {
            rss_end = rss;
        }
    }

    let elapsed = start.elapsed();
    let growth_kib = rss_end.saturating_sub(rss_after_warmup);
    let peak_growth_kib = rss_max_after_warmup.saturating_sub(rss_after_warmup);

    eprintln!(
        "watch_leak: rounds={ROUNDS} warmup={WARMUP} checker_runs={total_runs} \
         rss_warmup={rss_after_warmup}KiB rss_end={rss_end}KiB \
         growth={growth_kib}KiB peak_growth={peak_growth_kib}KiB \
         elapsed={:.2}s",
        elapsed.as_secs_f64()
    );

    assert!(
        total_runs >= ROUNDS,
        "expected at least {ROUNDS} checker runs, got {total_runs}"
    );
    assert!(
        growth_kib <= MAX_GROWTH_KIB,
        "resident memory grew by {growth_kib} KiB from round {WARMUP} ({rss_after_warmup} KiB) \
         to round {ROUNDS} ({rss_end} KiB), exceeding bound {MAX_GROWTH_KIB} KiB \
         (checker_runs={total_runs}, elapsed={:.2}s)",
        elapsed.as_secs_f64()
    );
}
