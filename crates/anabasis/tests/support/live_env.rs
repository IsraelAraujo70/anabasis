//! Gate that turns silent skips for missing live test dependencies
//! (`postgres`, `mysql`, `redis`, `python3`) into hard failures when
//! `ANABASIS_TEST_REQUIRE_LIVE` is set.
//!
//! Accepted values of `ANABASIS_TEST_REQUIRE_LIVE`:
//! - unset, empty, `0`, `false`: missing dependencies skip with a note on stderr.
//! - `1`, `true`, `all`: any missing live dependency fails the test.
//! - comma-separated list of `postgres`, `mysql`, `redis`, `python3`: fails when any listed
//!   dependency is missing; unknown tokens fail to catch typos.

#![allow(dead_code)]

use std::process::Command;
use std::sync::{Mutex, MutexGuard, PoisonError};

pub const REQUIRE_LIVE_ENV: &str = "ANABASIS_TEST_REQUIRE_LIVE";

const KNOWN_DEPS: &[&str] = &["postgres", "mysql", "redis", "python3"];

pub fn require_live_from(raw: Option<&str>, dep: &str) -> bool {
    assert!(
        KNOWN_DEPS.contains(&dep),
        "unknown live test dependency '{dep}'; expected one of {KNOWN_DEPS:?}"
    );
    let Some(raw) = raw else {
        return false;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
    {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("all")
    {
        return true;
    }
    let mut required = false;
    for token in trimmed.split(',') {
        let tok = token.trim().to_ascii_lowercase();
        assert!(
            KNOWN_DEPS.contains(&tok.as_str()),
            "invalid {REQUIRE_LIVE_ENV}={raw:?}: unknown token {token:?}; \
             expected 1, true, all, 0, false, or a comma-separated list of {KNOWN_DEPS:?}"
        );
        if tok == dep {
            required = true;
        }
    }
    required
}

pub fn require_live(dep: &str) -> bool {
    let raw = std::env::var(REQUIRE_LIVE_ENV).ok();
    require_live_from(raw.as_deref(), dep)
}

pub fn skip_or_fail(missing_deps: &[&str], detail: &str) {
    assert!(
        !missing_deps.is_empty(),
        "skip_or_fail requires at least one missing dependency"
    );
    let required: Vec<&str> = missing_deps
        .iter()
        .copied()
        .filter(|dep| require_live(dep))
        .collect();
    if !required.is_empty() {
        let raw = std::env::var(REQUIRE_LIVE_ENV).unwrap_or_default();
        panic!(
            "missing required live test dependency [{}] ({REQUIRE_LIVE_ENV}={raw:?}): {detail}",
            required.join(", ")
        );
    }
    eprintln!("skipping: {detail}");
}

pub fn has_python3() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

pub fn require_python3(context: &str) -> bool {
    if has_python3() {
        return true;
    }
    skip_or_fail(
        &["python3"],
        &format!("{context}: python3 not found on PATH"),
    );
    false
}

/// The server, for one test at a time. MySQL 5.7 may keep a connection that is killed at the instant
/// that another one comes, with the locks of its transaction, so the connections of one test would
/// now and then stop another.
pub fn require_mysql_admin_url(context: &str) -> Option<(String, MutexGuard<'static, ()>)> {
    static ALONE: Mutex<()> = Mutex::new(());
    let url = std::env::var("ANABASIS_TEST_MYSQL_ADMIN_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    if url.is_none() {
        skip_or_fail(
            &["mysql"],
            &format!("{context}: set ANABASIS_TEST_MYSQL_ADMIN_URL to run it"),
        );
    }
    let alone = ALONE.lock().unwrap_or_else(PoisonError::into_inner);
    url.map(|url| (url, alone))
}
