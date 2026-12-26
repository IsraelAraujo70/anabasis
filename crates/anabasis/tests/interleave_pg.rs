//! `interleave:` against a real Postgres: planted races, their correct versions, and the cases in
//! which the proxy has to say that it did not control the order.
//!
//! Activated by `ANABASIS_TEST_PG_ADMIN_URL`, like `live_pg_redis.rs`.

#[path = "support/live_env.rs"]
mod live_env;

#[path = "support/ports.rs"]
mod ports;

#[path = "support/pg_service.rs"]
mod pg_service;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use postgres::config::Host;
use postgres::{Client, NoTls};
use serde_json::Value;

/// Not a test: the process that `services.api.start` runs.
#[test]
#[ignore = "the service the other tests start"]
fn service_process() {
    pg_service::run();
}

/// A database of its own, dropped at the end.
struct Db {
    admin: String,
    name: String,
    url: String,
}

impl Db {
    fn create() -> Option<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let admin = std::env::var("ANABASIS_TEST_PG_ADMIN_URL").unwrap_or_default();
        if admin.trim().is_empty() {
            live_env::skip_or_fail(
                &["postgres"],
                "set ANABASIS_TEST_PG_ADMIN_URL to run interleave_pg",
            );
            return None;
        }
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("anabasis_interleave_{}_{n}", std::process::id());
        let mut client = Client::connect(&admin, NoTls).unwrap();
        client
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .unwrap();
        let config: postgres::Config = admin.parse().unwrap();
        let Some(Host::Tcp(host)) = config.get_hosts().first() else {
            panic!("the admin URL needs a TCP host");
        };
        let url = format!(
            "postgres://{}:{}@{host}:{}/{name}",
            config.get_user().unwrap_or("postgres"),
            String::from_utf8_lossy(config.get_password().unwrap_or_default()),
            config.get_ports().first().unwrap_or(&5432),
        );
        let db = Self { admin, name, url };
        db.client().batch_execute(pg_service::SCHEMA).unwrap();
        Some(db)
    }

    fn client(&self) -> Client {
        Client::connect(&self.url, NoTls).unwrap()
    }

    fn client_port(&self) -> u16 {
        let config: postgres::Config = self.url.parse().unwrap();
        config.get_ports()[0]
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        if let Ok(mut client) = Client::connect(&self.admin, NoTls) {
            let _ = client.batch_execute(&format!("DROP DATABASE {} WITH (FORCE)", self.name));
        }
    }
}

struct Outcome {
    exit: i32,
    json: Value,
    log: String,
    dir: PathBuf,
}

/// A project folder with the service of `pg_service.rs`.
struct Project<'a> {
    db: &'a Db,
    dir: tempfile::TempDir,
    port: u16,
}

impl<'a> Project<'a> {
    fn new(db: &'a Db, service_env: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port = ports::free_port();
        let project = Self { db, dir, port };
        project.configure(service_env);
        project
    }

    fn configure(&self, service_env: &str) {
        let exe = std::env::current_exe().unwrap();
        let config = format!(
            "version: 2
services:
  api:
    start: \"{} service_process --exact --ignored --nocapture\"
    port: {}
    healthcheck: {{ path: /health, interval_ms: 20 }}
    env: {{ DATABASE_URL: \"{}\", {service_env} }}
database:
  url: \"{}\"
",
            exe.display(),
            self.port,
            self.db.url,
            self.db.url,
        );
        std::fs::write(self.dir.path().join("anabasis.yaml"), config).unwrap();
    }

    fn write(&self, name: &str, content: &str) {
        std::fs::write(self.dir.path().join(name), content).unwrap();
    }

    fn anabasis(&self, args: &[&str]) -> Outcome {
        anabasis(self.dir.path(), args)
    }

    fn run(&self, race: &Race, interleave: &str) -> Outcome {
        self.write("race.yaml", &race.spec(interleave));
        self.anabasis(&["run", "race.yaml"])
    }
}

fn anabasis(dir: &Path, args: &[&str]) -> Outcome {
    let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    Outcome {
        exit: out.status.code().unwrap_or(-1),
        json: serde_json::from_slice(&out.stdout).unwrap_or(Value::Null),
        log: format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
        dir: dir.to_path_buf(),
    }
}

impl Outcome {
    /// The specs of a suite.
    fn items(&self) -> &[Value] {
        let items = self.json["items"].as_array();
        items.map(Vec::as_slice).expect("items")
    }

    fn burst(&self) -> &Value {
        &self.json["interleave"]["bursts"][0]
    }

    fn order(&self) -> String {
        self.burst()["order"].to_string()
    }

    fn expect(&self, exit: i32, what: &str) {
        assert_eq!(self.exit, exit, "{what}\n{}", self.log);
    }
}

/// Two requests, and what has to be true after them whatever their order.
struct Race {
    paths: [&'static str; 2],
    statuses: &'static str,
    /// Gives one boolean.
    invariant: &'static str,
}

const CHARGE: Race = Race {
    paths: ["/charge", "/charge"],
    statuses: "[201, 409]",
    invariant: "SELECT count(*) <= 1 AS ok FROM charges",
};
/// Like `CHARGE`, but it answers with the transaction still open, and reads the database six
/// times more.
const AUDIT: Race = Race {
    paths: ["/charge-audit", "/charge-audit"],
    statuses: "[201, 409]",
    invariant: "SELECT count(*) <= 1 AS ok FROM charges",
};
const DEPOSIT: Race = Race {
    paths: ["/deposit", "/deposit"],
    statuses: "[201]",
    invariant: "SELECT balance = 20 AS ok FROM accounts WHERE id = 1",
};
const LEAVE: Race = Race {
    paths: ["/leave/1", "/leave/2"],
    statuses: "[201, 409]",
    invariant: "SELECT count(*) >= 1 AS ok FROM doctors WHERE on_call",
};
/// Only one of them may be answered 201, which the step itself checks.
const SHIP: Race = Race {
    paths: ["/cancel", "/ship"],
    statuses: "[201, 409]",
    invariant: "SELECT true AS ok",
};

/// The database ends a deadlock with an error, which the service answers with a 500.
const TRANSFER: Race = Race {
    paths: ["/transfer/1/2", "/transfer/2/1"],
    statuses: "[201]",
    invariant: "SELECT sum(balance) = 0 AS ok FROM accounts",
};

impl Race {
    fn spec(&self, interleave: &str) -> String {
        let interleave = match interleave {
            "" => String::new(),
            text => format!("    interleave: {text}\n"),
        };
        let counts = if self.paths == SHIP.paths {
            ", counts: { 201: 1 }"
        } else {
            ""
        };
        format!(
            "id: race
title: Two requests at once
source: interleave corpus
requires:
  fixtures:
    - name: seed
      sql: \"{}\"
steps:
  - type: http_concurrent
    name: both
{interleave}    requests:
      - {{ service: api, method: POST, path: {} }}
      - {{ service: api, method: POST, path: {} }}
    expect: {{ status: {{ one_of: {} }}{counts} }}
  - type: sql
    name: invariant
    query: \"{}\"
    expect: [{{ path: 0.ok, equals: true }}]
",
            pg_service::SEED,
            self.paths[0],
            self.paths[1],
            self.statuses,
            self.invariant,
        )
    }
}

/// Every race is found and repeated, and no correct version raises an alarm.
fn corpus(rounds: usize) {
    let Some(db) = Db::create() else { return };
    for race in [CHARGE, DEPOSIT, LEAVE, SHIP, TRANSFER] {
        for round in 0..rounds {
            let project = Project::new(&db, "FIXED: '0'");
            let what = format!("{} with the bug, round {round}", race.paths[1]);
            let found = project.run(&race, "{ schedules: 8 }");
            found.expect(1, &what);
            assert_eq!(found.burst()["uncontrolled"], Value::Null, "{}", found.log);
            assert_eq!(found.json["cause"], "product", "{}", found.log);

            let again = project.run(&race, &format!("{{ order: {} }}", found.order()));
            again.expect(1, &format!("{what}, repeated"));
            assert_eq!(again.order(), found.order(), "{}", again.log);

            // The spec that repeats the bug passes once it is fixed.
            project.configure("FIXED: '1'");
            let what = format!("{} fixed, round {round}", race.paths[1]);
            let repeated = project.run(&race, &format!("{{ order: {} }}", found.order()));
            repeated.expect(0, &format!("{what}, repeated"));
            let searched = project.run(&race, "{ schedules: 8 }");
            searched.expect(0, &what);
            assert_eq!(searched.json["interleave"]["schedules"], 8);
        }
    }
}

#[test]
fn planted_races_are_found_and_correct_versions_pass() {
    corpus(1);
}

/// Slow, so not part of the suite: `cargo test --test interleave_pg -- --ignored twenty`.
#[test]
#[ignore = "the corpus 20 times over"]
fn planted_races_are_found_twenty_times_out_of_twenty() {
    corpus(20);
}

/// How often the same races show up by chance: `cargo test --test interleave_pg -- --ignored
/// chance --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn rate_by_chance() {
    let Some(db) = Db::create() else { return };
    for race in [CHARGE, DEPOSIT, LEAVE, SHIP, TRANSFER] {
        let project = Project::new(&db, "FIXED: '0'");
        let exits: Vec<i32> = (0..20).map(|_| project.run(&race, "").exit).collect();
        let hits = exits.iter().filter(|e| **e == 1).count();
        println!("{} by chance: {hits}/20 {exits:?}", race.paths[1]);
    }
}

/// A green that did not switch at every command says so, and one that did says nothing.
#[test]
fn a_pass_that_did_not_try_every_single_switch_says_so() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '1'");

    let small = project.run(&CHARGE, "{ schedules: 2 }");
    small.expect(0, "a small budget on the fixed version");
    let reach = &small.json["interleave"]["reach"][0];
    let (tried, total) = (&reach["switches_tried"], &reach["switches_total"]);
    assert_eq!(reach["step"], "both", "{}", small.log);
    assert_eq!(tried, 1, "{}", small.log);
    let total = total.as_u64().expect("total");
    assert!(total > 1, "{}", small.log);
    assert_eq!(reach["total_at_least"], Value::Null, "{}", small.log);
    let note = format!("only 1 of {total} single switches were tried");
    for text in ["warning", "summary"] {
        let text = small.json[text].as_str().unwrap_or_default();
        assert!(text.contains(&note), "{note}: {}", small.log);
        assert!(text.contains("raise schedules to"), "{}", small.log);
    }

    // As many schedules as it takes: the one that runs a request alone, and every switch.
    let all = project.run(&CHARGE, &format!("{{ schedules: {} }}", total + 1));
    all.expect(0, "a budget that covers every single switch");
    let reach = &all.json["interleave"]["reach"][0];
    assert_eq!(reach["switches_tried"], total, "{}", all.log);
    assert_eq!(reach["switches_total"], total, "{}", all.log);
    assert_eq!(all.json["warning"], Value::Null, "{}", all.log);
    let summary = all.json["summary"].as_str().unwrap_or_default();
    assert!(!summary.contains("single switch"), "{}", all.log);
}

/// What the service sends after it answered is in the order, but is not a switch to count: the
/// request is already done when the other one is let go.
#[test]
fn commands_after_the_answer_are_not_counted_as_switches() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '1'");
    let out = project.run(&AUDIT, "{ schedules: 30 }");
    out.expect(0, "the fixed version, searched");
    // The service reads six times after it answered: those commands are in `order`, and the
    // request answers after 3 commands of its own (a read, an insert, an update).
    let burst = out.burst();
    let order: Vec<u64> = serde_json::from_value(burst["order"].clone()).unwrap();
    let before: Vec<u64> = serde_json::from_value(burst["before_answer"].clone()).unwrap();
    assert_eq!(before.len(), 2, "{}", out.log);
    assert!(
        before.iter().sum::<u64>() < order.len() as u64,
        "{order:?} {before:?}"
    );
    // 3 commands before the answer give 2 single switches, not the 8 that `order` would give.
    let reach = &out.json["interleave"]["reach"][0];
    assert_eq!(reach["switches_total"], 2, "{}", out.log);
    assert_eq!(reach["switches_tried"], 2, "{}", out.log);
    assert_eq!(out.json["warning"], Value::Null, "{}", out.log);
}

/// An order that asks to interrupt a request that is already answered passes without testing what
/// it was written for.
#[test]
fn an_interruption_that_could_not_happen_passes_with_a_warning() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '1'");
    // Request 1 is asked to stop after its tenth command, and has answered long before.
    let late = "{ order: [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1] }";
    let out = project.run(&CHARGE, late);
    out.expect(0, "an interruption of a request that is answered");
    assert_eq!(out.burst()["lock_waits"], 0, "{}", out.log);
    let warning = out.json["warning"].as_str().unwrap_or_default();
    assert!(
        warning.contains("the order interrupts request 1 after its command 10"),
        "{}",
        out.log
    );
    assert!(warning.contains("write down the new order"), "{}", out.log);

    // Commands left over at the end of a stretch are not that: request 1 is never asked for again.
    let long = "{ order: [1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2] }";
    let out = project.run(&CHARGE, long);
    out.expect(0, "an order with left over commands");
    assert!(out.burst()["unmatched"].as_u64() > Some(0), "{}", out.log);
    assert_eq!(out.json["warning"], Value::Null, "{}", out.log);
}

#[test]
fn a_pool_of_one_connection_is_not_controlled() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '0', POOL: '1'");
    let out = project.run(&CHARGE, "{ schedules: 8 }");
    out.expect(2, "pool of 1");
    let why = out.burst()["uncontrolled"].as_str().unwrap_or_default();
    assert!(why.contains("only 1 connection"), "{}", out.log);
    assert_eq!(out.json["cause"], "spec", "{}", out.log);
    let summary = out.json["summary"].as_str().unwrap_or_default();
    assert!(summary.contains("not controlled"), "{}", out.log);
}

#[test]
fn a_command_that_waits_for_a_lock_lets_the_other_request_go() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '1'");
    // Request 2 is asked to go through while request 1 holds the row.
    let out = project.run(&CHARGE, "{ order: [1, 2, 2, 2, 2, 1, 1, 1] }");
    out.expect(0, "lock");
    assert_eq!(out.burst()["lock_waits"], 1, "{}", out.log);
    assert_eq!(out.burst()["uncontrolled"], Value::Null, "{}", out.log);
}

/// Holding request 1 makes request 2 reach its own lock timeout. The 500 that follows is not a bug
/// of the service.
#[test]
fn a_timeout_the_hold_causes_is_not_a_failure() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '1'");
    let race = Race {
        paths: ["/charge-impatient", "/charge-impatient"],
        ..CHARGE
    };
    let out = project.run(&race, "{ order: [1, 2, 1, 1, 1] }");
    out.expect(2, "lock timeout");
    assert_eq!(out.burst()["disturbed"], true, "{}", out.log);
    assert_eq!(out.json["cause"], "environment", "{}", out.log);

    // A search tries that schedule once more, and says so.
    let out = project.run(&race, "{ schedules: 2 }");
    out.expect(2, "lock timeout in a search");
    assert_eq!(out.json["cause"], "environment", "{}", out.log);
    let warning = out.json["warning"].as_str().unwrap_or_default();
    assert!(
        warning.contains("schedule 2 was tried twice"),
        "{}",
        out.log
    );
}

/// The second request waits for a lock inside the process, so the order cannot be followed.
#[test]
fn an_order_the_service_does_not_allow_is_not_controlled() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '0'");
    let race = Race {
        paths: ["/charge-alone", "/charge-alone"],
        ..CHARGE
    };
    let out = project.run(&race, "{ order: [1, 2, 2, 2, 2, 1, 1, 1] }");
    out.expect(2, "a lock in the process");
    assert!(out.log.contains("could not be followed"), "{}", out.log);
    assert_eq!(out.json["cause"], "spec", "{}", out.log);
}

/// A schedule that takes the service down is the product's, and the schedules that go well do not
/// hide it.
#[test]
fn a_schedule_that_takes_the_service_down_blames_the_product() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '0'");
    let race = Race {
        paths: ["/charge-crash", "/charge-crash"],
        ..CHARGE
    };
    let out = project.run(&race, "{ schedules: 4 }");
    out.expect(2, "crash");
    assert_eq!(out.json["cause"], "product", "{}", out.log);
    assert!(out.log.contains("went down"), "{}", out.log);
}

/// The suite runs a spec that did not pass once more, and the search finds the race again.
#[test]
fn a_race_fails_both_attempts_of_a_suite() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '0'");
    std::fs::create_dir(project.dir.path().join("specs")).unwrap();
    project.write("specs/race.yaml", &CHARGE.spec("{ schedules: 8 }"));
    let out = project.anabasis(&["run", "specs"]);
    out.expect(1, "suite with a race");
    let item = &out.items()[0];
    assert_eq!(item["status"], "Fail", "{}", out.log);
    assert_eq!(item["attempts"], 2, "{}", out.log);
    assert_eq!(item["cause"], "product", "{}", out.log);
    let summary = item["summary"].as_str().unwrap_or_default();
    assert!(summary.contains("[1, 2, 2, 2, 2, 1, 1, 1]"), "{}", out.log);
}

#[test]
fn a_worker_of_the_service_does_not_take_part() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '0', WORKER: '1'");
    let first = project.run(&CHARGE, "{ schedules: 8 }");
    first.expect(1, "with a worker");
    assert_eq!(first.order(), "[1,2,2,2,2,1,1,1]", "{}", first.log);
    let background = first.burst()["background"].to_string();
    assert!(background.contains("FROM jobs"), "{}", first.log);
}

/// A cron that sends the same words as a request must not let the request pass unheld: with the bug
/// the race is found in the same schedule and the same order as without the cron.
///
/// `/charge-audited` uses two connections at once, and which one comes first is up to the service. A
/// search may then end without control, with the reason, but never gives the wrong answer. Its order
/// is not repeated here, because the same numbers may stand for other commands (Section 4.7).
#[test]
fn a_service_that_sends_the_words_of_a_request_by_itself_changes_nothing() {
    let Some(db) = Db::create() else { return };
    for path in ["/charge-session", "/charge-loose", "/charge-audited"] {
        let race = Race {
            paths: [path, path],
            ..CHARGE
        };
        let mut orders = Vec::new();
        for boot in ["", "check", "charge", "everything"] {
            let project = Project::new(&db, &format!("FIXED: '0', BOOT: '{boot}'"));
            let what = format!("{path}, boot '{boot}'");
            let parallel = path == "/charge-audited";
            let expect = |out: &Outcome, exit: i32, what: &str| {
                if !(parallel && out.exit == 2 && out.burst()["uncontrolled"].is_string()) {
                    out.expect(exit, what);
                }
            };
            let out = project.run(&race, "{ schedules: 8 }");
            expect(&out, 1, &what);
            // The boot sends the same words, and the requests are held all the same.
            let held = |out: &Outcome| {
                let background = out.burst()["background"].to_string();
                assert!(!background.contains("INTO charges"), "{what}: {}", out.log);
            };
            held(&out);
            if !parallel {
                assert_eq!(out.burst()["uncontrolled"], Value::Null, "{}", out.log);
                let order = out.order();
                let again = project.run(&race, &format!("{{ order: {order} }}"));
                again.expect(1, &format!("{what}, repeated"));
                orders.push(order);
            }

            project.configure(&format!("FIXED: '1', BOOT: '{boot}'"));
            let fixed = project.run(&race, "{ schedules: 8 }");
            expect(&fixed, 0, &format!("{what}, fixed"));
            held(&fixed);
        }
        orders.dedup();
        assert!(orders.len() <= 1, "{path}: {orders:?}");
    }
}

/// Work of the service itself goes on during a race. It neither stops the race from being found nor
/// makes the correct version fail or inconclusive.
#[test]
fn work_in_the_background_does_not_disturb_a_race() {
    let Some(db) = Db::create() else { return };
    for (worker, path) in [
        ("poll", "/charge-session"),
        ("poll", "/charge"),
        ("poll", "/charge-loose"),
        ("outbox", "/charge-outbox"),
        ("1", "/charge-outbox"),
        ("open", "/charge-session"),
    ] {
        let race = Race {
            paths: [path, path],
            ..CHARGE
        };
        let project = Project::new(&db, &format!("FIXED: '0', WORKER: '{worker}'"));
        let what = format!("worker '{worker}'");
        let out = project.run(&race, "{ schedules: 10 }");
        out.expect(1, &what);
        // It adds nothing to the commands of the requests: as many switches as without it.
        let switches = ["", worker].map(|worker| {
            project.configure(&format!("FIXED: '1', WORKER: '{worker}'"));
            let fixed = project.run(&race, "{ schedules: 10 }");
            fixed.expect(0, &format!("{what}, fixed"));
            assert_eq!(fixed.json["warning"], Value::Null, "{}", fixed.log);
            fixed.json["interleave"]["reach"][0]["switches_total"].clone()
        });
        assert_eq!(switches[0], switches[1], "{what}");
    }
}

/// A cron that takes a connection of the requests and sends their words cannot always be told from
/// them, so it may add to the order, and a search may end without control, with the reason, when it
/// stands in for a request that computes (Section 4.7). It never hides the race, and the correct
/// version never fails.
#[test]
fn a_cron_on_the_pool_of_the_requests_does_not_stop_the_search() {
    let Some(db) = Db::create() else { return };
    for path in ["/charge", "/charge-session", "/charge-slow"] {
        let race = Race {
            paths: [path, path],
            ..CHARGE
        };
        let project = Project::new(&db, "FIXED: '0', WORKER: 'pool'");
        project.run(&race, "{ schedules: 10 }").expect(1, path);
        project.configure("FIXED: '1', WORKER: 'pool'");
        for _ in 0..3 {
            let fixed = project.run(&race, "{ schedules: 6 }");
            if !(fixed.exit == 2 && fixed.burst()["uncontrolled"].is_string()) {
                fixed.expect(0, &format!("{path}, fixed"));
            }
        }
    }
}

/// Request 2 waits for the row of request 1 while the worker marks a job for the first time, which
/// is held as of request 2. The burst goes on.
#[test]
fn a_worker_that_is_held_next_to_a_blocked_request_does_not_stop_the_burst() {
    let Some(db) = Db::create() else { return };
    let race = Race {
        paths: ["/charge-outbox", "/charge-outbox"],
        ..CHARGE
    };
    let project = Project::new(&db, "FIXED: '1', WORKER: '1'");
    db.client()
        .batch_execute("INSERT INTO jobs DEFAULT VALUES")
        .unwrap();
    let out = project.run(&race, "{ order: [1, 2, 2, 1, 2, 1, 1, 2] }");
    out.expect(0, "blocked, with a worker");
}

/// While request 2 waits for a lock inside the process or for the only connection, a worker is not
/// taken for it: nothing was controlled.
#[test]
fn a_worker_is_not_taken_for_a_request_that_never_came() {
    let Some(db) = Db::create() else { return };
    let race = Race {
        paths: ["/charge-alone", "/charge-alone"],
        ..CHARGE
    };
    for (race, pool) in [(race, 10), (CHARGE, 1)] {
        for worker in ["poll", "outbox", "1"] {
            let env = format!("FIXED: '0', WORKER: '{worker}', POOL: '{pool}'");
            let project = Project::new(&db, &env);
            let out = project.run(&race, "{ schedules: 8 }");
            out.expect(2, &env);
            assert_eq!(out.json["cause"], "spec", "{}", out.log);
        }
    }
}

/// A service that puts the address together by itself gets the port of the proxy, and of the database
/// when nothing is ordered.
#[test]
fn a_service_may_take_the_port_by_itself() {
    let Some(db) = Db::create() else { return };
    let port = format!(":{}/", db.client_port());
    let url = db.url.replace(&port, ":{{interleave.port}}/");
    let project = Project::new(&db, "FIXED: '0'");
    let config = project.dir.path().join("anabasis.yaml");
    let yaml = std::fs::read_to_string(&config).unwrap();
    let yaml = yaml.replacen(&db.url, &url, 1);
    std::fs::write(config, yaml).unwrap();
    let out = project.run(&CHARGE, "{ schedules: 8 }");
    out.expect(1, "the race, by its order");
    assert_eq!(out.burst()["uncontrolled"], Value::Null, "{}", out.log);
    // By chance it may show up or not, but the service reaches the database.
    let out = project.run(&CHARGE, "");
    assert!([0, 1].contains(&out.exit), "{}", out.log);
}

#[test]
fn a_service_that_does_not_use_the_database_url_is_refused() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '0'");
    let file = project.dir.path().join("anabasis.yaml");
    let text = std::fs::read_to_string(&file).unwrap();
    // The service connects all the same, but not by a URL.
    let config: postgres::Config = db.url.parse().unwrap();
    let dsn = format!(
        "host=127.0.0.1 port={} user={} password={} dbname={}",
        config.get_ports()[0],
        config.get_user().unwrap(),
        String::from_utf8_lossy(config.get_password().unwrap()),
        db.name
    );
    let text = text.replacen(&db.url, &dsn, 1);
    std::fs::write(&file, text).unwrap();
    let out = project.run(&CHARGE, "{ schedules: 8 }");
    out.expect(2, "no variable to point at the proxy");
    assert!(out.log.contains("postgres:// URL"), "{}", out.log);
    assert_eq!(out.json["cause"], "spec", "{}", out.log);
}

const ORDER_TLA: &str = "---- MODULE Order ----
EXTENDS Integers
VARIABLES status, charges
vars == <<status, charges>>
Init == status = \"open\" /\\ charges = 0
Charge == /\\ status = \"open\"
          /\\ status' = \"paid\"
          /\\ charges' = charges + 1
Next == Charge
Spec == Init /\\ [][Next]_vars
ChargedOnce == charges <= 1
====
";

fn action_map() -> String {
    format!(
        "id_prefix: order
requires:
  services: [api]
  fixtures:
    - name: seed
      sql: \"{}\"
formal:
  spec: Order.tla
  cfg: Order.cfg
  probes:
    order: {{ type: http, service: api, method: GET, path: /order }}
  observe_defaults:
    probes: [order]
    state:
      status: {{ from: probe.order.status }}
      charges: {{ from: probe.order.charges, as: int }}
  initial: {{}}
concurrency:
  enabled: true
  same_action_groups: [Charge]
calls:
  Charge: {{ POST: api/charge, expect: 201 }}
",
        pg_service::SEED
    )
}

const EXPLORE: [&str; 13] = [
    "explore",
    "--spec",
    "Order.tla",
    "--map",
    "action-map.yaml",
    "--iterations",
    "4",
    "--concurrency",
    "1",
    "--interleave",
    "6",
    "--out",
    "out",
];

fn explore_project<'a>(db: &'a Db, service_env: &str) -> Project<'a> {
    let project = Project::new(db, service_env);
    project.write("Order.tla", ORDER_TLA);
    project.write("Order.cfg", "SPECIFICATION Spec\nINVARIANT ChargedOnce\n");
    project.write("action-map.yaml", &action_map());
    project
}

#[test]
fn explore_finds_the_race_and_writes_its_order() {
    let Some(db) = Db::create() else { return };
    let project = explore_project(&db, "FIXED: '0'");
    let out = project.anabasis(&EXPLORE);
    out.expect(1, "explore with the bug");
    let yaml = std::fs::read_to_string(out.dir.join("out/repro-1.yaml")).unwrap();
    assert!(yaml.contains("interleave:\n    order:"), "{yaml}");

    let repro = ["run", "out/repro-1.yaml"];
    project.anabasis(&repro).expect(1, "the repro");
    project.configure("FIXED: '1'");
    project.anabasis(&repro).expect(0, "the repro, fixed");

    let fixed = project.anabasis(&EXPLORE);
    fixed.expect(0, "explore, fixed");
    let totals = &fixed.json["interleave"];
    assert_eq!(totals["uncontrolled"], 0, "{}", fixed.log);
    assert_ne!(totals["controlled"], 0, "{}", fixed.log);

    // With a pool of 1 nothing was controlled, so nothing was verified.
    project.configure("FIXED: '1', POOL: '1'");
    project.anabasis(&EXPLORE).expect(2, "explore, pool of 1");
}

/// `Charge` is a `GET`, which `Expire` may disable, and a deposit does not get in its way: their burst
/// has to accept a refusal, and to control the order all the same.
#[test]
fn explore_controls_the_order_of_calls_an_internal_action_may_disable() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '0'");
    project.write(
        "Order.tla",
        "---- MODULE Order ----
EXTENDS Integers
VARIABLES status, charges, balance
Init == status = \"open\" /\\ charges = 0 /\\ balance = 0
Charge == status = \"open\" /\\ status' = \"paid\" /\\ charges' = charges + 1 /\\ UNCHANGED balance
Expire == status = \"open\" /\\ status' = \"expired\" /\\ UNCHANGED <<charges, balance>>
Deposit == balance < 100 /\\ balance' = balance + 10 /\\ UNCHANGED <<status, charges>>
Next == Charge \\/ Expire \\/ Deposit
Spec == Init /\\ [][Next]_<<status, charges, balance>>
====
",
    );
    project.write("Order.cfg", "SPECIFICATION Spec\n");
    let map = format!(
        "requires:
  services: [api]
  fixtures: [{{ name: seed, sql: \"{}\" }}]
formal:
  probes:
    order: {{ type: http, service: api, method: GET, path: /order }}
    account: {{ type: sql, query: SELECT balance FROM accounts WHERE id = 1 }}
  initial:
    probes: [order, account]
    state:
      status: {{ from: probe.order.status }}
      charges: {{ from: probe.order.charges, as: int }}
      balance: {{ from: probe.account.0.balance, as: int }}
calls:
  Charge: {{ GET: api/charge, expect: 201, has_effect: true }}
  Deposit: {{ POST: api/deposit, expect: 201, try_forbidden: false }}
internal: [Expire]
",
        pg_service::SEED
    );
    project.write("action-map.yaml", &map);
    let explore = |seed: &str| {
        let mut args = EXPLORE.to_vec();
        args.extend(["--max-depth", "2", "--seed", seed]);
        project.anabasis(&args)
    };
    let out = explore("1");
    out.expect(1, "explore with the bug");
    project
        .anabasis(&["run", "out/repro-1.yaml"])
        .expect(1, "the repro");

    project.configure("FIXED: '1'");
    for seed in ["1", "2", "3"] {
        let fixed = explore(seed);
        fixed.expect(0, "explore, fixed");
        assert_eq!(fixed.json["interleave"]["uncontrolled"], 0, "{}", fixed.log);
        assert!(fixed.json["covered_actions"].to_string().contains("Charge"));
    }
    assert!(contested_bursts(project.dir.path()) > 0);
}

/// The recorded traces with a burst of two requests that `Expire` may have disabled.
fn contested_bursts(dir: &Path) -> usize {
    let entries = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path());
    entries
        .map(|path| {
            if path.is_dir() {
                return contested_bursts(&path);
            }
            let is_trace = path.file_name().is_some_and(|n| n == "formal.json");
            let text = is_trace.then(|| std::fs::read_to_string(&path).unwrap());
            let lines = text.iter().flat_map(|t| t.lines());
            lines
                .filter(|l| l.matches("when_disabled").count() == 2)
                .count()
        })
        .sum()
}

#[test]
fn a_service_that_asks_for_tls_is_told_what_to_do() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "TLS: '1'");
    let out = project.run(&CHARGE, "{ schedules: 8 }");
    out.expect(2, "sslmode=require");
    assert!(out.log.contains("use sslmode=disable"), "{}", out.log);
    assert_eq!(out.json["cause"], "spec", "{}", out.log);
}

/// A Level 2 project: `lifecycle.up` starts the service, and each run gets a database cloned from
/// the template. `ups` has a line for each start, with the port of the database it was given.
struct Level2<'a> {
    db: &'a Db,
    dir: tempfile::TempDir,
}

impl<'a> Level2<'a> {
    fn new(db: &'a Db, fixed: u8, lifecycle: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("app")).unwrap();
        std::fs::write(repo.join("app/README"), "service").unwrap();
        let commit = "git init -q && git add . && git -c user.name=t -c user.email=t@example.test commit -qm one";
        let git = Command::new("sh")
            .current_dir(&repo)
            .args(["-c", commit])
            .status();
        assert!(git.unwrap().success());
        let admin: postgres::Config = db.admin.parse().unwrap();
        let config = format!(
            "version: 2
repo: repo
services:
  api:
    port: {port}
    healthcheck: {{ path: /health, interval_ms: 20 }}
database:
  port: {pg_port}
  database: {name}
  template: {name}_tpl
  admin_url: \"{admin}\"
  role: {{ name: {name}_role, password: verify-role }}
slots:
  env:
    DATABASE_URL: \"{url}\"
    SERVICE_PORT: \"{{{{services.api.port}}}}\"
lifecycle:
  up: \"sh {dir}/up.sh\"
  down: \"if [ -f {dir}/pid ]; then kill $(cat {dir}/pid); rm {dir}/pid; fi\"
{lifecycle}",
            port = ports::free_port(),
            pg_port = admin.get_ports()[0],
            name = db.name,
            admin = db.admin,
            url = db.url,
            dir = dir.path().display(),
        );
        let up = format!(
            "cd {}
echo $DATABASE_URL | sed 's/.*:\\([0-9]*\\).*/\\1/' >> ups
PORT=$SERVICE_PORT FIXED={fixed} nohup {} service_process --exact --ignored --nocapture > service.log 2>&1 &
echo $! > pid
",
            dir.path().display(),
            std::env::current_exe().unwrap().display(),
        );
        std::fs::write(dir.path().join("up.sh"), up).unwrap();
        std::fs::write(dir.path().join("anabasis.yaml"), config).unwrap();
        std::fs::create_dir(dir.path().join("specs")).unwrap();
        Self { db, dir }
    }

    fn write(&self, name: &str, spec: &str) {
        let path = self.dir.path().join("specs").join(format!("{name}.yaml"));
        std::fs::write(path, spec.replacen("id: race", &format!("id: {name}"), 1)).unwrap();
    }

    fn anabasis(&self, args: &[&str]) -> Outcome {
        anabasis(self.dir.path(), args)
    }

    /// For each start since the last call, whether the service was given the proxy.
    fn starts_with_proxy(&self) -> Vec<bool> {
        let file = self.dir.path().join("ups");
        let ups = std::fs::read_to_string(&file).unwrap_or_default();
        let _ = std::fs::remove_file(file);
        let config: postgres::Config = self.db.url.parse().unwrap();
        let own = config.get_ports()[0].to_string();
        ups.lines().map(|port| port != own).collect()
    }
}

impl Drop for Level2<'_> {
    fn drop(&mut self) {
        let name = &self.db.name;
        let mut admin = Client::connect(&self.db.admin, NoTls).unwrap();
        for sql in [
            format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"),
            format!("DROP DATABASE IF EXISTS {name}_tpl WITH (FORCE)"),
            format!("DROP ROLE IF EXISTS {name}_role"),
            // Empty: `Db` drops it again.
            format!("CREATE DATABASE {name}"),
        ] {
            let _ = admin.batch_execute(&sql);
        }
    }
}

#[test]
fn a_service_started_by_a_hook_is_controlled_too() {
    let Some(db) = Db::create() else { return };
    let project = Level2::new(&db, 0, "");
    project.write("race", &CHARGE.spec("{ schedules: 8 }"));
    let out = project.anabasis(&["run", "specs/race.yaml"]);
    out.expect(1, "Level 2");
    assert_eq!(out.burst()["uncontrolled"], Value::Null, "{}", out.log);
    assert_eq!(out.order(), "[1,2,2,2,2,1,1,1]", "{}", out.log);
}

/// The services of a spec with `interleave` talk to its proxy, and the others must not.
#[test]
fn a_reused_environment_is_never_shared_with_interleave() {
    // Without `interleave`: one charge, and the answer the second one gets.
    let plain = "id: race
title: One charge after the other
source: interleave corpus
requires:
  fixtures:
    - { name: seed, sql: \"SEED\" }
steps:
  - { type: http, name: first, service: api, method: POST, path: /charge, expect: { status: 201 } }
  - { type: http, name: second, service: api, method: POST, path: /charge, expect: { status: 409 } }
"
    .replace("SEED", pg_service::SEED);
    let raced = CHARGE.spec("{ schedules: 3 }");

    // In the order the suite gives them: the largest group that can share goes first.
    for (names, starts) in [
        // The first start is the one that builds the database template.
        // The schedules of one search share theirs, and no search starts on what another left.
        (
            [("a", &plain), ("b", &plain), ("c", &raced)],
            vec![false, false, true],
        ),
        (
            [("a", &raced), ("b", &raced), ("c", &plain)],
            vec![false, true, true, false],
        ),
    ] {
        let Some(db) = Db::create() else { return };
        let project = Level2::new(&db, 1, "  reuse_environment: true\n");
        for (name, spec) in names {
            project.write(name, spec);
        }
        let out = project.anabasis(&["run", "specs"]);
        out.expect(0, "suite");
        assert_eq!(out.json["passed"], 3, "{}", out.log);
        assert_eq!(project.starts_with_proxy(), starts, "{}", out.log);
        for item in out.items() {
            assert_eq!(item["attempts"], 1, "{}", out.log);
        }
    }
}

const REUSE: &str = "  reuse_environment: true\n";

const fn charge_at(path: &'static str) -> Race {
    Race {
        paths: [path, path],
        ..CHARGE
    }
}

/// With the services kept between schedules, a search finds the same race in the same order, and
/// tries as much, as when each schedule starts its own.
#[test]
fn a_search_on_kept_services_says_the_same_as_on_new_ones() {
    for race in [CHARGE, DEPOSIT, LEAVE, SHIP] {
        for fixed in [0, 1] {
            let results = [("", false), (REUSE, true)].map(|(lifecycle, reuses)| {
                let db = Db::create()?;
                let project = Level2::new(&db, fixed, lifecycle);
                project.write("race", &race.spec("{ schedules: 12 }"));
                let out = project.anabasis(&["run", "specs/race.yaml"]);
                let what = format!("{} fixed={fixed} {lifecycle}", race.paths[1]);
                out.expect(i32::from(fixed == 0), &what);
                let starts = project.starts_with_proxy();
                let schedules = out.json["interleave"]["schedules"].as_u64().unwrap();
                if !reuses {
                    // The first start is for the template.
                    assert_eq!(starts.len() as u64, 1 + schedules, "{what}");
                } else if fixed == 1 {
                    assert_eq!(starts, [false, true], "{what}\n{}", out.log);
                } else {
                    // The one that fails is repeated on new services.
                    assert!(starts.len() <= 3, "{what}: {starts:?}\n{}", out.log);
                }
                let interleave = &out.json["interleave"];
                Some((schedules, out.order(), interleave["reach"].clone()))
            });
            assert_eq!(results[0], results[1], "{} fixed={fixed}", race.paths[1]);
        }
    }
}

/// A service that remembers something sends other commands the second time, and the plans were made
/// from what it sent the first time. Every schedule then starts its own, as without reuse.
#[test]
fn a_service_that_remembers_is_not_kept_between_schedules() {
    let race = charge_at("/charge-cached");
    let Some(db) = Db::create() else { return };
    let project = Level2::new(&db, 1, REUSE);
    project.write("race", &race.spec("{ schedules: 4 }"));
    let out = project.anabasis(&["run", "specs/race.yaml"]);
    out.expect(0, "cached");
    assert!(out.log.contains("it remembers something"), "{}", out.log);
    let first = out.json["interleave"]["schedules"].as_u64();
    assert_eq!(first, Some(4), "{}", out.log);
    // The template, the first schedule, which is repeated on its services, and three more.
    assert_eq!(project.starts_with_proxy().len(), 5, "{}", out.log);
}

/// What the process remembers of the run before is neither a failure nor a pass.
#[test]
fn a_failure_only_kept_services_show_is_no_verdict() {
    let race = charge_at("/charge-once");
    let run = |lifecycle: &str, spec: &str, target: &str| {
        let db = Db::create()?;
        let project = Level2::new(&db, 1, lifecycle);
        project.write("race", spec);
        Some(project.anabasis(&["run", target]))
    };
    let spec = race.spec("{ schedules: 4 }");
    let Some(cold) = run("", &spec, "specs/race.yaml") else {
        return;
    };
    cold.expect(0, "without reuse");
    let kept = run(REUSE, &spec, "specs/race.yaml").unwrap();
    kept.expect(2, "with reuse");
    assert_eq!(kept.json["cause"], "product", "{}", kept.log);
    assert!(
        kept.log.contains("requires.fresh_environment"),
        "{}",
        kept.log
    );
    let suite = run(REUSE, &spec, "specs").unwrap();
    assert_eq!(suite.items()[0]["status"], "Flaky", "{}", suite.log);

    // Each failure keeps its evidence and its replay, and the files of the user stay where they are.
    assert!(suite.items()[0]["replay"].is_string(), "{}", suite.log);
    let Some(db) = Db::create() else { return };
    let project = Level2::new(&db, 1, REUSE);
    project.write("race", &spec);
    let out = project.dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("notes.txt"), "mine").unwrap();
    let result = project.anabasis(&["run", "specs/race.yaml", "--out", "out"]);
    result.expect(2, "with --out");
    assert!(out.join("notes.txt").is_file());
    let steps = result.json["steps_file"].as_str().unwrap();
    let steps = std::fs::read_to_string(project.dir.path().join(steps)).unwrap();
    assert!(steps.contains("\"mismatch\""), "{steps}");

    // The remedy the message names.
    let opted_out = spec.replacen("requires:\n", "requires:\n  fresh_environment: true\n", 1);
    let opted_out = run(REUSE, &opted_out, "specs/race.yaml").unwrap();
    opted_out.expect(0, "fresh_environment");
}

/// `explore` keeps its services too: same bugs, same walks, and one start.
#[test]
fn explore_on_kept_services_says_the_same_as_on_new_ones() {
    for (fixed, exit) in [(1, 0), (0, 1)] {
        for args in [&EXPLORE[..], &["--interleave", "0"]] {
            let results = ["", REUSE].map(|lifecycle| {
                let db = Db::create()?;
                let project = Level2::new(&db, fixed, lifecycle);
                std::fs::write(project.dir.path().join("Order.tla"), ORDER_TLA).unwrap();
                let cfg = "SPECIFICATION Spec\nINVARIANT ChargedOnce\n";
                std::fs::write(project.dir.path().join("Order.cfg"), cfg).unwrap();
                std::fs::write(project.dir.path().join("action-map.yaml"), action_map()).unwrap();
                let mut all = EXPLORE.to_vec();
                if args.len() == 2 {
                    // Without control the race shows up by chance, so only the correct version runs.
                    if fixed == 0 {
                        return None;
                    }
                    all[10] = args[1];
                }
                let out = project.anabasis(&all);
                out.expect(exit, &format!("fixed={fixed} {lifecycle}"));
                let starts = project.starts_with_proxy().len();
                let said = [
                    "passed_runs",
                    "inconclusive_runs",
                    "covered_actions",
                    "interleave",
                ]
                .map(|key| out.json[key].clone());
                Some((starts, said))
            });
            let [Some((cold, said)), Some((kept, said_kept))] = results else {
                continue;
            };
            assert_eq!(said, said_kept);
            // With the bug every run fails, and what failed is never kept.
            assert!(
                kept < cold || fixed == 0,
                "{kept} starts, and {cold} without reuse"
            );
        }
    }
}

/// The proxy between a client and a server, without a burst: whatever a driver may use.
#[test]
fn the_proxy_carries_the_whole_protocol() {
    use anabasis::interleave::PgProxy;
    use std::io::{Read, Write};
    use std::time::Duration;

    let Some(db) = Db::create() else { return };
    let config: postgres::Config = db.url.parse().unwrap();
    let port = config.get_ports()[0];
    let proxy = PgProxy::start("127.0.0.1", port).unwrap();
    let url = db
        .url
        .replace(&format!(":{port}/"), &format!(":{}/", proxy.port()));
    let mut client = Client::connect(&url, NoTls).unwrap();

    // Extended protocol, with a named statement used twice.
    let statement = client.prepare("SELECT $1::int4 + 1").unwrap();
    for n in [1, 41] {
        let sum: i32 = client.query_one(&statement, &[&n]).unwrap().get(0);
        assert_eq!(sum, n + 1);
    }
    // Simple protocol, several commands at once, and an error in the middle.
    client.batch_execute("SELECT 1; SELECT 2").unwrap();
    assert!(client.batch_execute("SELECT 1; SELECT nothing").is_err());
    // An answer larger than any buffer.
    let big: String = client
        .query_one("SELECT repeat('x', 3000000)", &[])
        .unwrap()
        .get(0);
    assert_eq!(big.len(), 3_000_000);

    // COPY, both ways.
    let mut copy = client.copy_in("COPY jobs (done) FROM STDIN").unwrap();
    copy.write_all(b"t\nf\nt\n").unwrap();
    assert_eq!(copy.finish().unwrap(), 3);
    let mut rows = String::new();
    client
        .copy_out("COPY (SELECT done FROM jobs ORDER BY id) TO STDOUT")
        .unwrap()
        .read_to_string(&mut rows)
        .unwrap();
    assert_eq!(rows, "t\nf\nt\n");

    // A notification comes while nothing is asked.
    client.batch_execute("LISTEN news").unwrap();
    db.client().batch_execute("NOTIFY news, 'hello'").unwrap();
    let notification = {
        use postgres::fallible_iterator::FallibleIterator;
        let mut notifications = client.notifications();
        let mut wait = notifications.timeout_iter(Duration::from_secs(5));
        wait.next().unwrap().expect("a notification")
    };
    assert_eq!(notification.payload(), "hello");

    // CancelRequest, on a connection of its own.
    let cancel = client.cancel_token();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        cancel.cancel_query(NoTls).unwrap();
    });
    let error = client.batch_execute("SELECT pg_sleep(20)").unwrap_err();
    assert_eq!(
        error.code(),
        Some(&postgres::error::SqlState::QUERY_CANCELED)
    );
    canceller.join().unwrap();

    // Without FORCE, which would hide a connection the proxy left open.
    let name = format!("{}_copy", db.name);
    let mut admin = Client::connect(&db.admin, NoTls).unwrap();
    admin
        .batch_execute(&format!("CREATE DATABASE {name}"))
        .unwrap();
    let other = Client::connect(&url.replace(&db.name, &name), NoTls).unwrap();
    drop(other);
    let dropped = admin.batch_execute(&format!("DROP DATABASE {name}"));
    dropped.expect("no connection is left behind");
    drop(client);
    drop(proxy);
}

/// `interleave` reads the plan of the step and nothing else, so a wrong one is refused before
/// anything starts.
#[test]
fn a_wrong_interleave_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let base = "version: 2\nservices:\n  api: { url: \"http://127.0.0.1:9\" }\n";
    let database = "database: { url: \"postgres://u:p@127.0.0.1:1/x\" }\n";
    for (config, interleave, message) in [
        (base.to_string(), "{ schedules: 4 }", "needs 'database'"),
        (format!("{base}{database}"), "{}", "exactly one of"),
        (
            format!("{base}{database}"),
            "{ schedules: 4, order: [1, 2] }",
            "exactly one of",
        ),
        (
            format!("{base}{database}"),
            "{ order: [1, 3] }",
            "names request 3",
        ),
        (
            format!("{base}{database}"),
            "{ schedules: 0 }",
            "must be 1..=",
        ),
        (
            format!("{base}{database}"),
            "{ order: [1, 2], seed: 1 }",
            "only goes with",
        ),
    ] {
        validate(dir.path(), &config, &CHARGE.spec(interleave), message);
    }
}

fn validate(dir: &Path, config: &str, spec: &str, message: &str) {
    std::fs::write(dir.join("anabasis.yaml"), config).unwrap();
    std::fs::write(dir.join("race.yaml"), spec).unwrap();
    let out = anabasis(dir, &["run", "race.yaml"]);
    out.expect(3, message);
    assert!(out.log.contains(message), "{message}: {}", out.log);
}

/// `/charge` as a flow file, read from the tables.
const CHARGE_TS: &str = "import { flow, many, never, one, POST, readFrom, refused, regression, service, setup, table, together } from 'anabasis'
const accounts = many('Account', ['1', '2'], { balance: 0 })
const order = one('Order', { status: ['open', 'paid'], charges: 0 })
const charge = flow('charge', async () => {
  await POST('/charge')
  if (order.status !== 'open') return refused()
  order.status = 'paid'
  order.charges += 1
})
never('charged twice', () => order.charges > 1)
never('below zero', () => accounts.some((a) => a.balance < 0))
regression('a double click charges once', async () => {
  await together(charge(), charge())
})
service('api')
setup('seed.yaml')
readFrom(order, table('orders', 'id = 1'))
readFrom(accounts, table('accounts', 'id = {id}'))
readFrom(order, table('charges', 'true'), { charges: 'count(*)' })
";

fn charge_flow(db: &Db, service_env: &str, args: &[&str]) -> Outcome {
    let project = Project::new(db, service_env);
    charge_flow_in(project.dir.path(), args)
}

fn charge_flow_in(dir: &Path, args: &[&str]) -> Outcome {
    std::fs::write(dir.join("charge.ts"), CHARGE_TS).unwrap();
    let seed = format!(
        "requires:\n  fixtures:\n    - name: seed\n      sql: \"{}\"\n",
        pg_service::SEED
    );
    std::fs::write(dir.join("seed.yaml"), seed).unwrap();
    let mut out = anabasis(dir, &[&["run", "charge.ts"], args].concat());
    out.json = out.json["scenarios"][0].take();
    out
}

#[test]
fn a_flow_file_runs_on_a_commit_and_keeps_its_services() {
    for (fixed, exit) in [(0, 1), (1, 0)] {
        let Some(db) = Db::create() else { return };
        let project = Level2::new(&db, fixed, REUSE);
        let out = charge_flow_in(project.dir.path(), &["--sha", "HEAD"]);
        out.expect(exit, "Level 2");
        assert_eq!(out.json["order"]["by"], "postgres", "{}", out.log);
        if fixed == 1 {
            // One start to build the template, and one for all the orders.
            assert_eq!(project.starts_with_proxy(), [false, true], "{}", out.log);
        }
    }
}

#[test]
fn a_flow_file_finds_the_race_by_the_order_and_not_by_luck() {
    let Some(db) = Db::create() else { return };
    let out = charge_flow(&db, "FIXED: '0'", &[]);
    out.expect(1, "the race");
    assert_eq!(out.json["order"]["by"], "postgres", "{}", out.log);
    assert!(out.log.contains("never 'charged twice'"), "{}", out.log);
    let read = "order.charges = 2  ← table charges → count(*)";
    assert!(out.log.contains(read), "{}", out.log);
    let calls = "of these 2 calls the design accepts 1, and the service answered 201, 201";
    let message = out.json["message"].as_str().unwrap();
    assert!(message.contains(calls), "{message}");

    let out = charge_flow(&db, "FIXED: '1'", &[]);
    out.expect(0, "the lock");
    assert_eq!(out.json["order"]["by"], "postgres", "{}", out.log);
    assert_eq!(out.json["order"]["every_switch"], true, "{}", out.log);
    assert_eq!(out.json["warnings"], serde_json::json!([]), "{}", out.log);
}

#[test]
fn a_flow_file_leaves_to_chance_what_it_cannot_order() {
    let Some(db) = Db::create() else { return };
    let out = charge_flow(&db, "FIXED: '1', POOL: '1'", &["--tries", "2"]);
    out.expect(0, "a pool of 1");
    assert_eq!(out.json["order"]["by"], "chance", "{}", out.log);
    assert_eq!(out.json["order"]["times"], 2, "{}", out.log);
    let why = out.json["order"]["why"].as_str().unwrap();
    assert!(why.contains("only 1 connection"), "{why}");
}

#[test]
fn a_seed_that_fails_is_not_a_matter_of_order() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '1'");
    project.write("charge.ts", CHARGE_TS);
    let seed = "requires: { fixtures: [{ name: seed, sql: 'INSERT INTO nowhere VALUES (1)' }] }";
    project.write("seed.yaml", seed);
    let out = project.anabasis(&["run", "charge.ts"]);
    out.expect(2, "a broken seed");
    let scenario = &out.json["scenarios"][0];
    assert_eq!(scenario["cause"], "spec", "{}", out.log);
    assert_ne!(scenario["order"]["by"], "chance", "{}", out.log);
}

/// An operation that writes in the database, with an id that would end a text of SQL.
#[test]
fn a_flow_begins_with_a_statement() {
    let Some(db) = Db::create() else { return };
    let project = Project::new(&db, "FIXED: '1'");
    let flow = "import { expect, flow, many, never, readFrom, scenario, service, setup, someone, sql, table, trigger } from 'anabasis'
const notes = many('Note', [\"it's; --\", 'b'], { done: false })
const close = flow('close', notes, async (note) => {
  await someone('an operator')
  note.done = true
})
never('both', () => notes.every((n) => n.done))
scenario('one is closed', async () => {
  await close(\"it's; --\")
  expect(notes.filter((n) => n.done).length).toBe(1)
})
scenario('a wrong statement', async () => {
  await close('b')
})
service('api')
setup('seed.yaml')
readFrom(notes, table('orders', \"status = 'closed ' || {id}\"), { done: 'id > 0' })
trigger(close, sql(\"INSERT INTO orders SELECT 7, 'closed ' || {id} WHERE 1 / (length({id}) - 1) >= 0\"))
";
    project.write("notes.ts", flow);
    let seed = "requires: { fixtures: [{ name: seed, sql: 'DELETE FROM orders' }] }";
    project.write("seed.yaml", seed);
    let out = project.anabasis(&["run", "notes.ts"]);
    out.expect(2, "one is right and one fails");
    let all = &out.json["scenarios"];
    assert_eq!(all[0]["status"], "passed", "{}", out.log);
    let call = &all[0]["steps"][0]["calls"][0];
    assert_eq!(call["by"], "sql");
    assert_eq!(call["with"][0], "it's; --");
    assert_eq!(all[1]["status"], "inconclusive", "{}", out.log);
    let why = all[1]["message"].as_str().unwrap();
    assert!(
        why.contains("the SQL failed") && why.contains("division by zero"),
        "{why}"
    );
}
