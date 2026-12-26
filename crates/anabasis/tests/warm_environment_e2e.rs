//! End-to-end tests for the cause of a non-passing result, per-phase timings, bounded retry of
//! transient environment errors, and `lifecycle.reuse_environment`, all against the
//! `examples/warm-environment` service (a real node process that takes seconds to boot).
//!
//! The tests that need a real database and Redis (state must not leak between reused specs)
//! run only when `ANABASIS_TEST_PG_ADMIN_URL` and `ANABASIS_TEST_REDIS_PORT` are set, like
//! `live_pg_redis`; the CI `integration` job sets both.

#[path = "support/live_env.rs"]
mod live_env;
#[path = "support/ports.rs"]
mod ports;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use anabasis::cause::Cause;
use anabasis::config::ProjectConfig;
use anabasis::lifecycle::Workbench;
use anabasis::suite::{SuiteOptions, SuiteOutput, SuiteStatus, run_suite};

const BOOT_MS: u64 = 1200;

fn example_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("examples")
        .join("warm-environment")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.email=ci@example.test", "-c", "user.name=ci"])
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    specs: PathBuf,
    workbench: Workbench,
}

impl Fixture {
    /// Copies the example, applies `config_edit` to its `anabasis.yaml`, and loads it.
    /// With `git: true` the copy becomes a repository (`repo: .`) so a database template
    /// can be stamped with a commit.
    fn new(config_edit: impl FnOnce(String) -> String, git_repo: bool) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("project");
        copy_dir(&example_dir(), &root);
        std::fs::remove_dir_all(root.join("specs")).unwrap();
        let specs = root.join("specs");
        std::fs::create_dir_all(&specs).unwrap();

        let port = ports::free_ports(50);
        let mut yaml = std::fs::read_to_string(root.join("anabasis.yaml"))
            .unwrap()
            .replace("18110", &port.to_string())
            .replace("18111", &(port + 1).to_string())
            // Boot delay for the service, and a short transient-retry wait for the give-up tests.
            .replace(
                "  env:\n    API_PORT",
                &format!("  env:\n    API_BOOT_MS: \"{BOOT_MS}\"\n    API_PORT"),
            )
            .replace("lifecycle:\n", "lifecycle:\n  transient_retry_s: 3\n");
        if git_repo {
            yaml = format!("repo: .\n{yaml}");
        }
        let yaml = config_edit(yaml);
        std::fs::write(root.join("anabasis.yaml"), &yaml).unwrap();

        if git_repo {
            git(&root, &["init", "-q"]);
            git(&root, &["add", "."]);
            git(&root, &["commit", "-q", "-m", "fixture"]);
        }

        let config = ProjectConfig::parse_str(&yaml).expect("valid fixture config");
        let workbench = Workbench::from_config(config, root.clone(), None, None, None).unwrap();
        Self {
            _tmp: tmp,
            root,
            specs,
            workbench,
        }
    }

    fn spec(&self, file: &str, body: &str) {
        std::fs::write(self.specs.join(file), body).unwrap();
    }

    fn starts(&self) -> usize {
        std::fs::read_to_string(self.root.join(".anabasis/starts.log"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    fn suite(&self) -> SuiteOutput {
        self.suite_with(SuiteOptions::default())
    }

    fn suite_with(&self, opts: SuiteOptions<'_>) -> SuiteOutput {
        run_suite(
            &self.workbench,
            &self.specs,
            SuiteOptions {
                parallel: 1,
                skip_formal: true,
                ..opts
            },
        )
        .expect("suite runs")
    }
}

fn reuse_off(yaml: String) -> String {
    yaml.replace("reuse_environment: true", "reuse_environment: false")
}

const MARKER_SPEC: &str = r#"id: ID
title: leaves a marker and checks it is the only one
source: warm-e2e
requires: { services: [api] }
steps:
  - type: http
    name: leave marker
    service: api
    method: GET
    path: /mark/ID
    expect: { status: 200 }
  - type: log
    name: own marker is logged
    role: proof
    service: api
    contains: "marker:ID"
  - type: log
    name: the other marker is not
    role: proof
    service: api
    not_contains: "marker:OTHER"
"#;

fn marker_spec(id: &str, other: &str) -> String {
    MARKER_SPEC.replace("OTHER", other).replace("ID", id)
}

const PRISTINE_SPEC: &str = r#"id: c-pristine
title: expects a service whose memory was never used
source: warm-e2e
requires: { services: [api] }
steps:
  - type: http
    name: first ever hit
    role: proof
    service: api
    method: GET
    path: /hits
    expect:
      status: 200
      body:
        - { path: hits, equals: 1 }
"#;

const HITS_SPEC: &str = r#"id: a-hits
title: uses the service memory
source: warm-e2e
requires: { services: [api] }
steps:
  - type: http
    name: hit
    role: proof
    service: api
    method: GET
    path: /hits
    expect: { status: 200 }
"#;

// -----------------------------------------------------------------------------
// Cause of a non-passing result
// -----------------------------------------------------------------------------

#[test]
fn every_cause_is_reported_and_exit_codes_do_not_move() {
    let fx = Fixture::new(reuse_off, false);
    fx.spec(
        "1-product.yaml",
        r#"id: product
title: proof assertion fails
source: warm-e2e
requires: { services: [api] }
steps:
  - type: http
    name: wrong status expected
    role: proof
    service: api
    method: GET
    path: /info
    expect: { status: 418 }
"#,
    );
    fx.spec(
        "2-spec.yaml",
        r#"id: stale-spec
title: references a variable nothing defines
source: warm-e2e
requires: { services: [api] }
steps:
  - type: http
    name: undefined variable
    service: api
    method: GET
    path: "/mark/{{nobody_saved_this}}"
    expect: { status: 200 }
"#,
    );
    fx.spec("3-pass.yaml", &marker_spec("fine", "nothing"));

    let out = fx.suite();
    let by_id = |id: &str| out.items.iter().find(|i| i.id == id).unwrap();
    assert_eq!(by_id("product").status, SuiteStatus::Fail);
    assert_eq!(by_id("product").cause, Some(Cause::Product));
    assert_eq!(by_id("stale-spec").status, SuiteStatus::Inconclusive);
    assert_eq!(by_id("stale-spec").cause, Some(Cause::Spec));
    assert_eq!(by_id("fine").status, SuiteStatus::Pass);
    assert_eq!(by_id("fine").cause, None, "a pass has no cause");
    assert_eq!((out.causes.product, out.causes.spec), (1, 1));
    assert_eq!(out.exit_code(), 1, "a failed spec still exits 1");

    let md = std::fs::read_to_string(out.out_dir.join("suite.md")).unwrap();
    assert!(
        md.contains("Not passed, by cause: **1 product, 1 spec**"),
        "suite.md opens with the count by cause:\n{md}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(out.out_dir.join("suite.json")).unwrap())
            .unwrap();
    assert_eq!(json["causes"]["product"], 1);
    assert_eq!(json["items"][0]["cause"], "product");
    assert!(json["phase_totals"]["startup_ms"].as_u64().unwrap() >= BOOT_MS);
    assert!(json["items"][0]["phases"]["startup_ms"].as_u64().unwrap() >= BOOT_MS);

    // The replay of a non-passing spec carries the cause too.
    let replay_dir = by_id("product")
        .evidence
        .as_ref()
        .and_then(|p| p.parent())
        .expect("cited evidence dir");
    let replay: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(replay_dir.join("replay.json")).unwrap())
            .unwrap();
    assert_eq!(replay["executions"][0]["cause"], "product");
}

#[test]
fn an_environment_that_never_comes_up_is_blamed_on_the_environment_not_the_product() {
    let fx = Fixture::new(reuse_off, false);
    fx.spec("1-env.yaml", &marker_spec("env", "none"));
    // `up` keeps failing with a port conflict: retried inside the budget, then given up.
    std::fs::create_dir_all(fx.root.join(".anabasis")).unwrap();
    std::fs::write(fx.root.join(".anabasis/fail-up"), "1000").unwrap();

    let started = std::time::Instant::now();
    let out = fx.suite();
    let item = &out.items[0];
    assert_eq!(item.status, SuiteStatus::Inconclusive, "never a Pass");
    assert_eq!(item.cause, Some(Cause::Environment));
    assert!(
        item.summary.contains("still failing after"),
        "the give-up message says it retried: {}",
        item.summary
    );
    assert!(
        started.elapsed() < Duration::from_secs(40),
        "the retry wait stays bounded"
    );
    assert_eq!(out.exit_code(), 2);
}

#[test]
fn a_transient_port_error_is_retried_and_the_spec_passes_with_a_note() {
    let fx = Fixture::new(reuse_off, false);
    fx.spec("1-flaky-env.yaml", &marker_spec("recovers", "none"));
    std::fs::create_dir_all(fx.root.join(".anabasis")).unwrap();
    std::fs::write(fx.root.join(".anabasis/fail-up"), "2").unwrap();

    let out = fx.suite();
    let item = &out.items[0];
    assert_eq!(item.status, SuiteStatus::Pass, "{}", item.summary);
    assert_eq!(item.attempts, 1, "recovered inside the run, no suite retry");
    assert!(
        item.warning
            .as_deref()
            .is_some_and(|w| w.contains("succeeded on attempt 3")),
        "the recovered error is not hidden: {:?}",
        item.warning
    );
}

fn get_spec(id: &str, role: &str, path: &str, persona: Option<&str>) -> String {
    let persona = persona.map_or(String::new(), |p| format!("    persona: {p}\n"));
    format!(
        r#"id: {id}
title: {id}
source: warm-e2e
requires: {{ services: [api] }}
steps:
  - type: http
    name: the request
    role: {role}
    service: api
    method: GET
    path: {path}
{persona}    expect: {{ status: 200 }}
  - type: http
    name: proof
    role: proof
    service: api
    method: GET
    path: /info
    expect: {{ status: 200 }}
"#
    )
}

#[test]
fn the_service_dying_in_a_step_is_the_products_fault_but_the_verdict_does_not_move() {
    let fx = Fixture::new(
        |y| {
            reuse_off(y)
                + "personas:\n  boom:\n    service: api\n    auth: { type: http_login, path: /boom, token_path: token }\n  hangup:\n    service: api\n    auth: { type: http_login, path: /hangup, token_path: token }\n"
        },
        false,
    );
    // The request takes the service down.
    fx.spec(
        "1.yaml",
        &get_spec("kills-service", "setup", "/crash", None),
    );
    // The connection is dropped but the service stays healthy.
    fx.spec(
        "2.yaml",
        &get_spec("drops-connection", "setup", "/hangup", None),
    );
    // Setup answered with a 5xx / with a 404.
    fx.spec("3.yaml", &get_spec("setup-5xx", "setup", "/boom", None));
    fx.spec("4.yaml", &get_spec("setup-404", "setup", "/missing", None));
    // Persona login: 5xx from the service, and a dropped connection.
    fx.spec(
        "5.yaml",
        &get_spec("login-5xx", "proof", "/info", Some("boom")),
    );
    fx.spec(
        "6.yaml",
        &get_spec("login-dropped", "proof", "/info", Some("hangup")),
    );

    let out = fx.suite();
    let item = |id: &str| out.items.iter().find(|i| i.id == id).unwrap();
    for id in [
        "kills-service",
        "drops-connection",
        "setup-5xx",
        "setup-404",
        "login-5xx",
        "login-dropped",
    ] {
        assert_eq!(
            item(id).status,
            SuiteStatus::Inconclusive,
            "{id}: verdict stays Inconclusive"
        );
    }
    assert_eq!(
        item("kills-service").cause,
        Some(Cause::Product),
        "{}",
        item("kills-service").summary
    );
    assert!(
        item("kills-service")
            .summary
            .contains("went down during step 'the request' (GET /crash)"),
        "{}",
        item("kills-service").summary
    );
    assert_eq!(
        item("drops-connection").cause,
        Some(Cause::Environment),
        "{}",
        item("drops-connection").summary
    );
    assert!(!item("drops-connection").summary.contains("went down"));
    assert_eq!(item("setup-5xx").cause, Some(Cause::Product));
    assert_eq!(item("setup-404").cause, Some(Cause::Spec));
    assert_eq!(
        item("login-5xx").cause,
        Some(Cause::Product),
        "{}",
        item("login-5xx").summary
    );
    assert_eq!(
        item("login-dropped").cause,
        Some(Cause::Environment),
        "{}",
        item("login-dropped").summary
    );
    assert_eq!(
        out.exit_code(),
        2,
        "exit code unchanged: only inconclusive results"
    );
}

#[test]
fn the_time_budget_is_a_limit() {
    let fx = Fixture::new(reuse_off, false);
    fx.spec("1.yaml", &marker_spec("late", "none"));
    let out = fx.suite_with(SuiteOptions {
        budget_override: Some(Duration::ZERO),
        ..SuiteOptions::default()
    });
    assert_eq!(out.items[0].status, SuiteStatus::NotRun);
    assert_eq!(out.items[0].cause, Some(Cause::Limit));
    assert_eq!(out.causes.limit, 1);
}

// -----------------------------------------------------------------------------
// Reuse
// -----------------------------------------------------------------------------

#[test]
fn reuse_starts_the_service_once_and_every_spec_still_sees_clean_logs() {
    let fx = Fixture::new(|y| y, false);
    for (i, other) in [(1, "spec-2"), (2, "spec-1"), (3, "spec-1")] {
        fx.spec(
            &format!("{i}.yaml"),
            &marker_spec(&format!("spec-{i}"), other),
        );
    }
    let out = fx.suite();
    assert!(
        out.items.iter().all(|i| i.status == SuiteStatus::Pass),
        "{:#?}",
        out.items.iter().map(|i| &i.summary).collect::<Vec<_>>()
    );
    assert_eq!(fx.starts(), 1, "three specs, one environment started");
    // Spec 2 and 3 must not see spec 1's marker even though the service kept running.
    assert!(out.phase_totals.startup_ms >= BOOT_MS);
}

#[test]
fn without_reuse_every_spec_starts_its_own_environment() {
    let fx = Fixture::new(reuse_off, false);
    for i in 1..=3 {
        fx.spec(
            &format!("{i}.yaml"),
            &marker_spec(&format!("spec-{i}"), "none"),
        );
    }
    let out = fx.suite();
    assert!(out.items.iter().all(|i| i.status == SuiteStatus::Pass));
    assert_eq!(fx.starts(), 3);
    assert!(
        out.phase_totals.startup_ms >= 3 * BOOT_MS,
        "cold starts cost {} ms of startup",
        out.phase_totals.startup_ms
    );
}

#[test]
fn a_spec_that_only_fails_because_of_reuse_is_repeated_fresh_and_reported_flaky() {
    let fx = Fixture::new(|y| y, false);
    fx.spec("a-hits.yaml", HITS_SPEC);
    fx.spec("c-pristine.yaml", PRISTINE_SPEC);

    let out = fx.suite();
    let c = out.items.iter().find(|i| i.id == "c-pristine").unwrap();
    // Reuse never turns a failure into a pass: it failed in the reused environment, passed
    // in the fresh one, and that is Flaky, exit 1, with the failure's evidence cited.
    assert_eq!(c.status, SuiteStatus::Flaky, "{}", c.summary);
    assert_eq!(c.cause, Some(Cause::Product));
    assert_eq!(
        c.attempts, 2,
        "the reused run and the fresh one, nothing more"
    );
    assert_eq!(out.exit_code(), 1);
    for hint in [
        "reused environment",
        "intermittent",
        "another spec",
        "requires.fresh_environment: true",
    ] {
        assert!(c.summary.contains(hint), "{hint}: {}", c.summary);
    }
    assert_eq!(fx.starts(), 2, "first environment, then the fresh repeat");
    assert!(out.items.iter().find(|i| i.id == "a-hits").unwrap().status == SuiteStatus::Pass);

    // The spec's own remedy works: asking for a fresh environment makes it pass for real.
    let fixed = Fixture::new(|y| y, false);
    fixed.spec("a-hits.yaml", HITS_SPEC);
    fixed.spec(
        "c-pristine.yaml",
        &PRISTINE_SPEC.replace(
            "requires: { services: [api] }",
            "requires: { services: [api], fresh_environment: true }",
        ),
    );
    let fixed_out = fixed.suite();
    assert!(
        fixed_out
            .items
            .iter()
            .all(|i| i.status == SuiteStatus::Pass)
    );
    assert_eq!(fixed_out.exit_code(), 0);
}

const COIN_SPEC: &str = r#"id: ID
title: an endpoint that fails once and then works
source: warm-e2e
requires: { services: [api] }
steps:
  - type: http
    name: flip
    role: proof
    service: api
    method: GET
    path: PATH
    expect: { status: 200 }
"#;

fn coin_spec(id: &str, path: &str) -> String {
    COIN_SPEC.replace("ID", id).replace("PATH", path)
}

#[test]
fn an_intermittent_product_bug_is_flaky_with_and_without_reuse() {
    let run = |config: fn(String) -> String| {
        let fx = Fixture::new(config, false);
        fx.spec("s0.yaml", &get_spec("s0", "proof", "/info", None));
        fx.spec("s1.yaml", &coin_spec("s1", "/coin"));
        let out = fx.suite();
        let s1 = out.items.iter().find(|i| i.id == "s1").unwrap().clone();
        let s0 = out.items.iter().find(|i| i.id == "s0").unwrap().clone();
        (s0, s1, out.exit_code())
    };
    let (on_s0, on_s1, on_exit) = run(|y| y);
    let (off_s0, off_s1, off_exit) = run(reuse_off);

    for (label, s0, s1, exit) in [
        ("reuse on", on_s0, on_s1.clone(), on_exit),
        ("reuse off", off_s0, off_s1.clone(), off_exit),
    ] {
        assert_eq!(s0.status, SuiteStatus::Pass, "{label}");
        assert_eq!(s1.status, SuiteStatus::Flaky, "{label}: {}", s1.summary);
        assert_eq!(s1.cause, Some(Cause::Product), "{label}");
        assert_eq!(s1.attempts, 2, "{label}");
        assert_eq!(exit, 1, "{label}");
        assert!(s1.summary.contains("500"), "{label}: {}", s1.summary);
    }
    // Only the reused run can wonder whether leftover state is to blame.
    assert!(on_s1_mentions_reuse(&on_s1), "{}", on_s1.summary);
    assert!(!off_s1.summary.contains("reused environment"));
}

fn on_s1_mentions_reuse(item: &anabasis::suite::SuiteItem) -> bool {
    item.summary.contains("reused environment")
        && item.summary.contains("requires.fresh_environment: true")
}

#[test]
fn a_service_that_dies_once_is_flaky_not_green_with_and_without_reuse() {
    for config in [(|y| y) as fn(String) -> String, reuse_off] {
        let fx = Fixture::new(config, false);
        fx.spec("s0.yaml", &get_spec("s0", "proof", "/info", None));
        fx.spec("s1.yaml", &get_spec("s1", "setup", "/crash-once", None));
        let out = fx.suite();
        let s1 = out.items.iter().find(|i| i.id == "s1").unwrap();
        assert_eq!(s1.status, SuiteStatus::Flaky, "{}", s1.summary);
        assert_eq!(s1.cause, Some(Cause::Product), "{}", s1.summary);
        assert!(!s1.retried_after_inconclusive);
        assert_eq!(s1.attempts, 2);
        assert!(s1.summary.contains("went down"), "{}", s1.summary);
        assert_eq!(out.exit_code(), 1);
    }
}

#[test]
fn a_real_product_failure_stays_a_failure_after_the_fresh_repeat() {
    let fx = Fixture::new(|y| y, false);
    fx.spec("a-hits.yaml", HITS_SPEC);
    fx.spec(
        "b-broken.yaml",
        r#"id: b-broken
title: fails everywhere
source: warm-e2e
requires: { services: [api] }
steps:
  - type: http
    name: wrong status
    role: proof
    service: api
    method: GET
    path: /info
    expect: { status: 500 }
"#,
    );
    let out = fx.suite();
    let b = out.items.iter().find(|i| i.id == "b-broken").unwrap();
    assert_ne!(
        b.status,
        SuiteStatus::Pass,
        "reuse never turns a failure into a pass"
    );
    assert_eq!(b.cause, Some(Cause::Product));
    assert!(
        b.warning.is_none(),
        "both environments agree, nothing to warn about: {:?}",
        b.warning
    );
}

#[test]
fn a_spec_can_ask_for_a_fresh_environment_and_nothing_reuses_it() {
    let fx = Fixture::new(|y| y, false);
    fx.spec("a-hits.yaml", HITS_SPEC);
    fx.spec(
        "b-fresh.yaml",
        &PRISTINE_SPEC.replace("c-pristine", "b-fresh").replace(
            "requires: { services: [api] }",
            "requires: { services: [api], fresh_environment: true }",
        ),
    );
    fx.spec(
        "c-after.yaml",
        &PRISTINE_SPEC.replace("c-pristine", "c-after"),
    );
    let out = fx.suite();
    let by_id = |id: &str| out.items.iter().find(|i| i.id == id).unwrap();
    assert_eq!(by_id("b-fresh").status, SuiteStatus::Pass);
    assert!(
        by_id("b-fresh").warning.is_none(),
        "it never ran on a reused one"
    );
    // c-after starts a new environment because b-fresh's was not kept; pristine memory passes.
    assert_eq!(by_id("c-after").status, SuiteStatus::Pass);
    assert!(by_id("c-after").warning.is_none());
    assert_eq!(fx.starts(), 3);
}

#[test]
fn specs_with_different_environments_never_share_one() {
    let fx = Fixture::new(|y| y, false);
    // Same services, different env: different environment, started separately.
    fx.spec("a.yaml", &marker_spec("one", "two"));
    fx.spec(
        "b.yaml",
        &marker_spec("two", "one").replace(
            "requires: { services: [api] }",
            "requires: { services: [api], env: { FEATURE_X: \"on\" } }",
        ),
    );
    fx.spec("c.yaml", &marker_spec("three", "one"));
    let out = fx.suite();
    assert!(out.items.iter().all(|i| i.status == SuiteStatus::Pass));
    // Report order is file order; a and c share one environment (grouped), b has its own.
    assert_eq!(
        out.items.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        ["one", "two", "three"]
    );
    assert_eq!(fx.starts(), 2);
}

// -----------------------------------------------------------------------------
// A message broker the kept service is connected to
// -----------------------------------------------------------------------------

/// Sends the message `id`, and passes once the consumer of the service took it.
fn message_spec(id: &str) -> String {
    format!(
        r#"id: {id}
title: a message reaches the consumer
source: warm-e2e
requires: {{ services: [api] }}
steps:
  - {{ type: http, name: push, service: api, method: GET, path: /push/{id}, expect: {{ status: 202 }} }}
  - type: wait_until
    name: consumed
    role: proof
    timeout_s: 3
    interval_s: 1
    step: {{ type: log, name: consumed, service: api, contains: "consumed:{id}" }}
"#
    )
}

/// Leaves a message in the broker, which the consumer did not take.
const LEAVES_A_MESSAGE: &str = r#"id: a-leaves
title: leaves a message behind
source: warm-e2e
requires: { services: [api] }
steps:
  - { type: http, name: pause, service: api, method: GET, path: /pause, expect: { status: 200 } }
  - { type: http, name: push, service: api, method: GET, path: /push/leftover, role: proof, expect: { status: 202 } }
"#;

/// Lets the consumer go on, and waits for a message of its own. `check` is about the leftover.
fn after_leftover_spec(id: &str, check: &str) -> String {
    format!(
        r#"id: {id}
title: looks for the message of the other spec
source: warm-e2e
requires: {{ services: [api] }}
steps:
  - {{ type: http, name: resume, service: api, method: GET, path: /resume, expect: {{ status: 200 }} }}
  - {{ type: http, name: push, service: api, method: GET, path: /push/{id}, expect: {{ status: 202 }} }}
  - type: wait_until
    name: own message
    timeout_s: 5
    interval_s: 1
    step: {{ type: log, name: own message, service: api, contains: "consumed:{id}" }}
  - {{ type: log, name: leftover, role: proof, service: api, {check}: "consumed:leftover" }}
"#
    )
}

/// The trap `reset_reused` is for: `reset` throws the broker away for `up` to start a new one, and
/// `up` does not run for a kept service, which stays healthy and consumes nothing.
#[test]
fn a_reset_that_removes_the_broker_leaves_a_kept_service_without_one() {
    let fx = Fixture::new(|y| y.replace("  reset_reused:", "  # reset_reused:"), false);
    fx.spec("1.yaml", &message_spec("one"));
    fx.spec("2.yaml", &message_spec("two"));
    let out = fx.suite();
    let two = &out.items[1];
    assert_eq!((out.items[0].attempts, two.attempts), (1, 2));
    assert!(two.summary.contains("push"), "{}", two.summary);
}

#[test]
fn a_broker_that_is_emptied_goes_on_serving_the_kept_service() {
    let fx = Fixture::new(|y| y, false);
    for id in ["one", "two", "three"] {
        fx.spec(&format!("{id}.yaml"), &message_spec(id));
    }
    let out = fx.suite();
    for item in &out.items {
        assert_eq!(item.status, SuiteStatus::Pass, "{}", item.summary);
        assert_eq!((item.attempts, &item.warning), (1, &None));
    }
    assert_eq!(fx.starts(), 1);
}

/// One spec leaves a message that the next one would take for its own result: green for the one that
/// wants it, red for the one that must not see it.
#[test]
fn a_message_left_behind_changes_no_verdict() {
    let leftover = |hook: &str| {
        let hook = format!("reset_reused: {hook}");
        let edit = |y: String| {
            y.replace(
                r#"reset_reused: 'node "{{worktree}}/hooks/queue.mjs" purge'"#,
                &hook,
            )
        };
        let fx = Fixture::new(edit, false);
        fx.spec("1.yaml", LEAVES_A_MESSAGE);
        fx.spec("2.yaml", &after_leftover_spec("b-wants", "contains"));
        fx.spec(
            "3.yaml",
            LEAVES_A_MESSAGE.replace("a-leaves", "c-leaves").as_str(),
        );
        fx.spec("4.yaml", &after_leftover_spec("d-refuses", "not_contains"));
        let out = fx.suite();
        let verdicts = out.items.iter().map(|i| (i.status, i.attempts));
        verdicts.collect::<Vec<_>>()
    };
    use SuiteStatus::{Fail, Flaky, Pass};
    assert_eq!(
        leftover(r#"'node "{{worktree}}/hooks/queue.mjs" purge'"#),
        [(Pass, 1), (Fail, 2), (Pass, 1), (Pass, 1)]
    );
    // The same specs with a hook that empties nothing: both verdicts are wrong, so the ones above
    // are the work of the hook.
    assert_eq!(
        leftover("'true'"),
        [(Pass, 1), (Pass, 1), (Pass, 1), (Flaky, 2)]
    );
}

#[test]
fn an_environment_that_cannot_be_emptied_is_replaced() {
    let fx = Fixture::new(
        |y| y.replace("queue.mjs\" purge", "queue.mjs\" purge; exit 7"),
        false,
    );
    fx.spec("1.yaml", &message_spec("one"));
    fx.spec("2.yaml", &message_spec("two"));
    let out = fx.suite();
    let two = &out.items[1];
    assert_eq!((two.status, two.attempts), (SuiteStatus::Pass, 1));
    let warning = two.warning.as_deref().unwrap_or_default();
    assert!(warning.contains("could not be emptied"), "{warning}");
    assert_eq!(fx.starts(), 2);
}

// -----------------------------------------------------------------------------
// Database and Redis state must not leak between reused specs (real services)
// -----------------------------------------------------------------------------

struct LiveEnv {
    pg_admin_url: String,
    pg_port: u16,
    redis_port: u16,
}

fn load_live_env(context: &str) -> Option<LiveEnv> {
    let pg_admin_url = std::env::var("ANABASIS_TEST_PG_ADMIN_URL")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let pg_port = pg_admin_url.as_deref().and_then(|url| {
        url.split_whitespace()
            .find_map(|t| t.strip_prefix("port=")?.parse().ok())
    });
    let redis_port = std::env::var("ANABASIS_TEST_REDIS_PORT")
        .ok()
        .and_then(|s| s.trim().parse().ok());

    match (pg_admin_url, pg_port, redis_port) {
        (Some(pg_admin_url), Some(pg_port), Some(redis_port)) => Some(LiveEnv {
            pg_admin_url,
            pg_port,
            redis_port,
        }),
        (pg_url, pg_port, redis) => {
            let mut missing = Vec::new();
            if pg_url.is_none() || pg_port.is_none() {
                missing.push("postgres");
            }
            if redis.is_none() {
                missing.push("redis");
            }
            let hint = if pg_url.is_some() && pg_port.is_none() {
                "ANABASIS_TEST_PG_ADMIN_URL must include port=N, and set ANABASIS_TEST_REDIS_PORT"
            } else {
                "set ANABASIS_TEST_PG_ADMIN_URL (with port=N) and ANABASIS_TEST_REDIS_PORT"
            };
            live_env::skip_or_fail(&missing, &format!("{context}: {hint}"));
            None
        }
    }
}

struct DropDb {
    admin_url: String,
    names: Vec<String>,
    role: String,
}

impl Drop for DropDb {
    fn drop(&mut self) {
        if let Ok(mut admin) = postgres::Client::connect(&self.admin_url, postgres::NoTls) {
            for name in &self.names {
                let _ =
                    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"));
            }
            let _ = admin.batch_execute(&format!("DROP ROLE IF EXISTS {}", self.role));
        }
    }
}

/// A project wired to a real Postgres (template cut from a one-row table) and Redis.
fn live_fixture(env: &LiveEnv) -> (Fixture, DropDb) {
    static LIVE_COUNT: AtomicU16 = AtomicU16::new(0);
    // Unique per fixture: live tests run in parallel against one server.
    let suffix = format!(
        "{}_{}",
        std::process::id(),
        LIVE_COUNT.fetch_add(1, Ordering::SeqCst)
    );
    let db = format!("warm_db_{suffix}");
    let tpl = format!("warm_tpl_{suffix}");
    let role = format!("warm_role_{suffix}");
    let cleanup = DropDb {
        admin_url: env.pg_admin_url.clone(),
        names: vec![db.clone(), tpl.clone()],
        role: role.clone(),
    };

    // Source database the template is cut from.
    {
        let mut admin = postgres::Client::connect(&env.pg_admin_url, postgres::NoTls).unwrap();
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {db} WITH (FORCE)"))
            .unwrap();
        admin
            .batch_execute(&format!("DROP DATABASE IF EXISTS {tpl} WITH (FORCE)"))
            .unwrap();
        admin
            .batch_execute(&format!("DROP ROLE IF EXISTS {role}"))
            .unwrap();
        admin
            .batch_execute(&format!("CREATE DATABASE {db}"))
            .unwrap();
        let src_url = env
            .pg_admin_url
            .split_whitespace()
            .map(|t| {
                if t.starts_with("dbname=") {
                    format!("dbname={db}")
                } else {
                    t.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let mut src = postgres::Client::connect(&src_url, postgres::NoTls).unwrap();
        src.batch_execute(
            "CREATE TABLE ledger_items (id INT PRIMARY KEY, label TEXT NOT NULL);
             INSERT INTO ledger_items VALUES (1, 'from-template');",
        )
        .unwrap();
    }

    let admin_url = env.pg_admin_url.replace('"', "\\\"");
    let (pg_port, redis_port) = (env.pg_port, env.redis_port);
    let fx = Fixture::new(
        move |y| {
            format!(
                "{y}\ndatabase:\n  kind: postgres\n  host: 127.0.0.1\n  port: {pg_port}\n  database: {db}\n  template: {tpl}\n  admin_url: \"{admin_url}\"\n  role:\n    name: {role}\n    password: warm-role-pw\nredis:\n  port: {redis_port}\n  flush_on_reset: true\n"
            )
        },
        true,
    );
    (fx, cleanup)
}

#[test]
fn reused_environment_never_shows_the_previous_specs_database_redis_or_log_state() {
    let Some(env) = load_live_env("live reuse test") else {
        return;
    };
    let (fx, _cleanup) = live_fixture(&env);

    // Spec A dirties the database, Redis, and the service log. Spec B proves none of it is
    // visible even though the very same service process is still running.
    fx.spec(
        "a-dirty.yaml",
        r#"id: a-dirty
title: writes state in the database, Redis, and the service log
source: warm-e2e
requires: { services: [api] }
steps:
  - type: sql_write
    name: dirty the database
    role: setup
    statement: "INSERT INTO ledger_items VALUES (2, 'leak-probe')"
    rows: 1
  - type: redis_write
    name: dirty redis
    role: setup
    set: { key: "warm:leak", value: "from-a", ttl_ms: 60000 }
  - type: http
    name: dirty the log
    service: api
    method: GET
    path: /mark/a-dirty
    expect: { status: 200 }
  - type: sql
    name: the row is there
    role: proof
    query: "SELECT count(*)::int AS n FROM ledger_items"
    expect: [ { path: 0.n, equals: 2 } ]
"#,
    );
    fx.spec(
        "b-clean.yaml",
        r#"id: b-clean
title: sees none of spec A's state
source: warm-e2e
requires: { services: [api] }
steps:
  - type: sql
    name: only the template row is left
    role: proof
    query: "SELECT count(*)::int AS n FROM ledger_items"
    expect: [ { path: 0.n, equals: 1 } ]
  - type: redis
    name: redis key is gone
    role: proof
    key: "warm:leak"
    expect: [ { path: exists, equals: false } ]
  - type: log
    name: spec A's log line is gone
    role: proof
    service: api
    not_contains: "marker:a-dirty"
"#,
    );

    // First run creates the template (which itself starts and stops the service once).
    fx.spec("0-warmup.yaml", &marker_spec("warmup", "none"));
    let warmup = fx.suite();
    assert!(
        warmup.items.iter().all(|i| i.status == SuiteStatus::Pass),
        "{:#?}",
        warmup.items.iter().map(|i| &i.summary).collect::<Vec<_>>()
    );
    std::fs::remove_file(fx.root.join(".anabasis/starts.log")).ok();

    let out = fx.suite();
    let by_id = |id: &str| out.items.iter().find(|i| i.id == id).unwrap();
    assert_eq!(
        by_id("a-dirty").status,
        SuiteStatus::Pass,
        "{}",
        by_id("a-dirty").summary
    );
    assert_eq!(
        by_id("b-clean").status,
        SuiteStatus::Pass,
        "{}",
        by_id("b-clean").summary
    );
    assert!(
        by_id("b-clean").warning.is_none(),
        "B passed on the reused environment itself, not after a fresh repeat: {:?}",
        by_id("b-clean").warning
    );
    assert_eq!(
        fx.starts(),
        1,
        "warmup, a-dirty, and b-clean shared one environment"
    );
}

#[test]
fn a_database_that_rejects_the_spec_blames_the_spec_not_the_environment() {
    let Some(env) = load_live_env("live cause test") else {
        return;
    };
    let (fx, _cleanup) = live_fixture(&env);
    // A fixture that violates the table's primary key (a constraint the spec no longer honors).
    fx.spec(
        "1-fixture.yaml",
        r#"id: stale-fixture
title: fixture collides with the template row
source: warm-e2e
requires:
  services: [api]
  fixtures:
    - name: duplicate id
      sql: "INSERT INTO ledger_items VALUES (1, 'again')"
steps:
  - type: http
    name: never reached
    role: proof
    service: api
    method: GET
    path: /info
    expect: { status: 200 }
"#,
    );
    // SQL that does not parse against the schema.
    fx.spec(
        "2-sql.yaml",
        r#"id: stale-sql
title: queries a column that was dropped
source: warm-e2e
requires: { services: [api] }
steps:
  - type: sql
    name: dropped column
    role: proof
    query: "SELECT removed_column FROM ledger_items"
    expect: [ { path: 0.n, equals: 1 } ]
"#,
    );
    let out = fx.suite();
    for id in ["stale-fixture", "stale-sql"] {
        let item = out.items.iter().find(|i| i.id == id).unwrap();
        assert_eq!(
            item.status,
            SuiteStatus::Inconclusive,
            "{id}: {}",
            item.summary
        );
        assert_eq!(item.cause, Some(Cause::Spec), "{id}: {}", item.summary);
    }
    assert_eq!(out.causes.spec, 2);
}

/// A walk on kept services that the environment cut short is repeated by the run itself. The report
/// of `explore` says so, and does not repeat it a third time.
#[test]
fn explore_counts_the_repeat_of_a_walk_on_kept_services_and_makes_no_other() {
    use anabasis::explore::{AllowUnanswered, ExploreOptions, run_explore};

    // The second request to one process is dropped, or every one after the first ever.
    for (drops, answered, exit) in [("(hits += 1) > 1", 1, 0), ("!firstTime('ping')", 0, 2)] {
        let fx = Fixture::new(|y| y, false);
        let service = fx.root.join("service/server.mjs");
        let code = std::fs::read_to_string(&service).unwrap();
        let ping = format!(
            "if (req.url === '/ping') {{ if ({drops}) req.socket.destroy(); else res.end('{{}}'); }} else if (req.url === '/health') {{"
        );
        let edited = code.replacen("if (req.url === '/health') {", &ping, 1);
        assert_ne!(code, edited);
        std::fs::write(&service, edited).unwrap();
        let (tla, map) = (fx.root.join("Ping.tla"), fx.root.join("map.yaml"));
        let model = "---- MODULE Ping ----\nEXTENDS Integers\nVARIABLES name, n\n\
            Init == name = \"warm-example\" /\\ n = 0\n\
            Ping == n < 9 /\\ n' = n + 1 /\\ UNCHANGED name\n\
            Spec == Init /\\ [][Ping]_<<name, n>>\n====\n";
        std::fs::write(&tla, model).unwrap();
        std::fs::write(fx.root.join("Ping.cfg"), "SPECIFICATION Spec\n").unwrap();
        let actions = r#"requires: { services: [api] }
formal:
  probes: { info: { type: http, service: api, method: GET, path: /info } }
  observe_defaults: { probes: [info], state: { name: { from: probe.info.service } } }
  initial: {}
calls:
  Ping: { GET: api/ping, expect: 200, has_effect: true }
"#;
        std::fs::write(&map, actions).unwrap();
        let report = run_explore(
            &fx.workbench,
            ExploreOptions {
                spec: &tla,
                cfg: None,
                map: &map,
                sha: None,
                iterations: 2,
                max_depth: 1,
                seed: 7,
                concurrency: 0.0,
                max_bugs: 1,
                shrink_budget: 0,
                interleave: 0,
                swarm: false,
                require: &[],
                budget_min: None,
                allow_unanswered: AllowUnanswered::default(),
                out_dir: None,
            },
        )
        .unwrap();
        let md = report.render_markdown();
        let repeated = report.repeated_walks.as_ref().expect("a repeat");
        assert_eq!((repeated.walks, repeated.answered), (1, answered), "{md}");
        assert_eq!(report.exit_code(), exit, "{md}");
        assert_eq!(fx.starts(), 2, "{md}");
    }
}
