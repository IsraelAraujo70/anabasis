//! Soundness fixes for v0.8: a lock statement outside a transaction waits
//! for the lock (only when the model has transactions) and holds nothing
//! once its step ends (#162, #163). Each test checks everystate and, when
//! TLC is configured (or `ANABASIS_REQUIRE_TLC` is set), requires TLC to
//! return the same verdicts, findings and state counts.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::check::report::PlaceFinding;
use anabasis::check::{self, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::Ir;
use common::{BIN, TempDir, copy_project, edit, edits};
use serde_json::{Value, json};

fn at(line: u32) -> String {
    format!("src/app.ts:{line}:1")
}

fn run(ir: &Ir, checker: Checker) -> Report {
    check::check(
        ir,
        &Options {
            checker,
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

/// The verdict and violation lines of the one user promise; TLC, when
/// configured, must agree, with the same state count.
fn user_verdict(ir: &Ir) -> (Verdict, Vec<u32>) {
    let summary = |r: &Report| {
        let p = r.promises.first().expect("one user promise");
        (
            p.verdict,
            p.per_place().map(|f| f.at.line).collect::<Vec<_>>(),
            p.states,
        )
    };
    let report = summary(&run(ir, Checker::everystate()));
    match Checker::tlc() {
        Ok(tlc) => {
            let reference = summary(&run(ir, tlc));
            assert_eq!(
                reference, report,
                "TLC (left) and everystate (right) disagree"
            );
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    (report.0, report.1)
}

/// The report from everystate, after checking that TLC (when configured)
/// returns the same built-in verdicts, findings and state counts.
fn check_builtin(ir: &Ir) -> Report {
    let report = run(ir, Checker::everystate());
    match Checker::tlc() {
        Ok(tlc) => {
            let reference = run(ir, tlc);
            for promise in Promise::ALL {
                assert_eq!(
                    (reference.verdict(promise), offending(&reference, promise)),
                    (report.verdict(promise), offending(&report, promise)),
                    "{promise}: TLC (left) and everystate (right) disagree"
                );
            }
            let states = |r: &Report| r.entities.iter().map(|e| e.states).collect::<Vec<_>>();
            assert_eq!(states(&reference), states(&report), "state counts differ");
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    report
}

/// `(line, "FROM -> TO")` (or `(0, state)` for dead states) of each finding
/// of `promise`.
fn offending(report: &Report, promise: Promise) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for e in &report.entities {
        for p in e.promises.iter().filter(|p| p.promise == promise) {
            for f in p.per_place() {
                match f {
                    PlaceFinding::Write {
                        at, transitions, ..
                    } => {
                        for t in transitions {
                            out.push((at.line, format!("{} -> {}", t.from, t.to)));
                        }
                    }
                    PlaceFinding::Unguarded { at, .. } => out.push((at.line, String::new())),
                    PlaceFinding::State { state, .. } => out.push((0, state.to_owned())),
                }
            }
        }
    }
    out.sort();
    out
}

fn process(id: &str, line: u32, body: Vec<Value>) -> Value {
    json!({"id": id, "trigger": {"kind": "http", "route": format!("POST /{id}")},
           "at": at(line), "body": body})
}

fn tx(line: u32, body: Vec<Value>) -> Value {
    json!({"op": "transaction", "isolation": "read_committed", "at": at(line), "body": body})
}

fn throw_unless(bind: &str, line: u32) -> Value {
    json!({"op": "if", "cond": {"not": {"matched": bind}}, "at": at(line),
           "then": [{"op": "throw", "at": at(line + 1)}]})
}

// --- #162: row lock outside a transaction (Queue/Job, hand-written IR) ----

fn queues(promise: Value, processes: Vec<Value>) -> Ir {
    let value = json!({
        "ir": anabasis::ir::VERSION,
        "entities": [{
            "name": "Queue",
            "status": {"field": "status", "enum": "QueueStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "ACTIVE", "terminal": [], "generated": ["id"],
            "states": [
                {"name": "ACTIVE", "at": "prisma/schema.prisma:2:3"},
                {"name": "PAUSED", "at": "prisma/schema.prisma:3:3"},
            ],
        }, {
            "name": "Job",
            "status": {"field": "status", "enum": "JobStatus", "at": "prisma/schema.prisma:30:3"},
            "default": "PENDING", "terminal": ["DONE"], "generated": ["id"],
            "states": [
                {"name": "PENDING", "at": "prisma/schema.prisma:6:3"},
                {"name": "RUNNING", "at": "prisma/schema.prisma:7:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:8:3"},
            ],
            "relations": [{"field": "queueId", "entity": "Queue", "references": "id",
                           "at": "prisma/schema.prisma:31:3"}],
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": [promise],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn no_job_runs_paused() -> Value {
    json!({"name": "no-job-runs-in-a-paused-queue", "entity": "Job", "at": "anabasis.promises.ts:1:1",
           "holds": {"or": [{"cmp": [{"field": "status"}, "!=", "RUNNING"]},
                            {"cmp": [{"field": "status", "via": "queueId"}, "!=", "PAUSED"]}]}})
}

fn pause_in_tx() -> Value {
    process(
        "pause",
        20,
        vec![tx(
            20,
            vec![
                json!({"op": "write", "entity": "Queue", "row": {"id": "queueId"},
                       "where": {"in": ["ACTIVE"]}, "to": "PAUSED", "on_no_match": "noop",
                       "bind": "paused", "at": at(21)}),
                throw_unless("paused", 22),
                json!({"op": "read_many", "entity": "Job", "where": "any",
                       "match": [{"field": "queueId", "op": "=", "value": "queueId"}],
                       "exact": true, "bind": "jobs", "at": at(24)}),
                json!({"op": "if", "cond": {"some": "jobs", "in": ["RUNNING"]}, "at": at(25),
                       "then": [{"op": "throw", "at": at(26)}]}),
            ],
        )],
    )
}

fn related_processes(claim: Value) -> Vec<Value> {
    let create_queue = process(
        "createQueue",
        1,
        vec![json!({"op": "create", "entity": "Queue", "status": {"default": true}, "at": at(1)})],
    );
    let resume = process(
        "resume",
        60,
        vec![
            json!({"op": "write", "entity": "Queue", "row": {"id": "queueId"},
                    "where": {"in": ["PAUSED"]}, "to": "ACTIVE", "on_no_match": "noop",
                    "at": at(60)}),
        ],
    );
    let enqueue = process(
        "enqueue",
        10,
        vec![
            json!({"op": "create", "entity": "Job", "status": {"default": true},
                    "set": {"queueId": "queueId"}, "at": at(10)}),
        ],
    );
    let finish = process(
        "finish",
        50,
        vec![
            json!({"op": "write", "entity": "Job", "row": {"id": "jobId"},
                    "where": {"in": ["RUNNING"]}, "to": "DONE", "on_no_match": "noop",
                    "at": at(50)}),
        ],
    );
    vec![create_queue, pause_in_tx(), resume, enqueue, claim, finish]
}

/// A row lock on the queue protects the claim only inside a transaction:
/// outside one, Postgres releases the row lock when the statement ends, so
/// the claim and the pause form a write skew again (#162).
#[test]
fn a_row_lock_outside_a_transaction_holds_nothing_after_its_step() {
    let claim = |in_tx: bool| {
        let body = vec![
            json!({"op": "lock", "kind": "row", "entity": "Queue", "row": {"id": "queueId"},
                   "throws": true, "at": at(40)}),
            json!({"op": "write", "entity": "Job", "row": {"id": "jobId"},
                   "where": {"in": ["PENDING"]}, "to": "RUNNING",
                   "related": [{"entity": "Queue", "fk": "queueId", "row": {"id": "queueId"},
                                "where": {"in": ["ACTIVE"]}}],
                   "on_no_match": "noop", "bind": "claimed", "at": at(41)}),
            throw_unless("claimed", 42),
        ];
        process("claim", 39, if in_tx { vec![tx(39, body)] } else { body })
    };
    let inside = queues(no_job_runs_paused(), related_processes(claim(true)));
    assert_eq!(user_verdict(&inside), (Verdict::Holds, vec![]));
    let outside = queues(no_job_runs_paused(), related_processes(claim(false)));
    assert_eq!(user_verdict(&outside), (Verdict::Violated, vec![41]));
}

// --- Doc IR helpers (for #162 key lock and #163 no-transaction IRs) -------

/// One entity `Doc`: NEW, OPEN, DONE, VOID; DONE and VOID are terminal.
fn doc_ir(processes: Vec<Value>) -> Ir {
    let states: Vec<Value> = ["NEW", "OPEN", "DONE", "VOID"]
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"name": s, "at": format!("prisma/schema.prisma:{}:3", i + 2)}))
        .collect();
    let value = json!({
        "ir": anabasis::ir::VERSION,
        "entities": [{
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "NEW",
            "terminal": ["DONE", "VOID"],
            "generated": ["id"],
            "states": states,
        }],
        "processes": processes,
        "transition_tables": [],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn create_doc() -> Value {
    process(
        "Doc.create",
        1,
        vec![json!({"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)})],
    )
}

fn doc_key() -> Value {
    json!({"fn": "hashtext", "parts": ["doc:", {"row": "Doc", "field": "id", "value": "id"}]})
}

fn key_locked_transition(name: &str, line: u32, to: &str, in_tx: bool) -> Value {
    let body = vec![
        json!({"op": "lock", "kind": "key", "key": doc_key(), "at": at(line + 2)}),
        json!({"op": "read", "entity": "Doc", "row": {"id": "id"}, "where": "any",
               "bind": "doc", "on_no_match": "throw", "at": at(line + 3)}),
        json!({"op": "if", "cond": {"status": "doc", "not_in": ["NEW"]}, "at": at(line + 4),
               "then": [{"op": "throw", "at": at(line + 5)}]}),
        json!({"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
               "to": to, "on_no_match": "noop", "at": at(line + 6)}),
    ];
    process(
        name,
        line,
        if in_tx {
            vec![tx(line + 1, body)]
        } else {
            body
        },
    )
}

/// A key lock excludes concurrent writers only inside a transaction: when
/// one writer takes the key lock outside a transaction while another runs
/// inside a transaction (so the model has transactions), the lock outside
/// holds nothing after its step and the two writers race (#162).
#[test]
fn a_key_lock_outside_a_transaction_holds_nothing_after_its_step() {
    let inside = doc_ir(vec![
        create_doc(),
        key_locked_transition("Doc.finish", 10, "DONE", true),
        key_locked_transition("Doc.void", 20, "VOID", true),
    ]);
    let report = check_builtin(&inside);
    assert_eq!(report.verdict(Promise::NoStaleTransition), Verdict::Holds);
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Holds);

    let outside = doc_ir(vec![
        create_doc(),
        key_locked_transition("Doc.finish", 10, "DONE", true),
        key_locked_transition("Doc.void", 20, "VOID", false),
    ]);
    let report = check_builtin(&outside);
    let expected = vec![(16, "VOID -> DONE".into()), (26, "DONE -> VOID".into())];
    assert_eq!(
        report.verdict(Promise::NoStaleTransition),
        Verdict::Violated
    );
    assert_eq!(offending(&report, Promise::NoStaleTransition), expected);
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Violated);
    assert_eq!(offending(&report, Promise::TerminalIsFinal), expected);
}

// --- #163: locks outside a transaction with no transaction anywhere -------

/// A throwing row lock outside a transaction in an IR with no transaction
/// anywhere produces the entity's verdicts instead of a checker error for
/// undeclared `Free` or `rowLock` (#163).
#[test]
fn a_throwing_row_lock_with_no_transaction_anywhere_gives_verdicts() {
    let ir = doc_ir(vec![
        create_doc(),
        process(
            "Doc.touch",
            10,
            vec![
                json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "id"},
                       "throws": true, "at": at(10)}),
            ],
        ),
        process(
            "Doc.finish",
            20,
            vec![json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                        "where": {"in": ["NEW"]}, "to": "DONE", "on_no_match": "noop",
                        "at": at(20)})],
        ),
    ]);
    let report = check_builtin(&ir);
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Holds);
    assert_eq!(report.verdict(Promise::TransitionIsGuarded), Verdict::Holds);
    assert_eq!(report.verdict(Promise::NoStaleTransition), Verdict::Holds);
    assert_eq!(report.verdict(Promise::NoDeadState), Verdict::Violated);
    assert_eq!(
        offending(&report, Promise::NoDeadState),
        vec![(0, "OPEN".into()), (0, "VOID".into())]
    );
    assert_eq!(
        report.verdict(Promise::FollowsTransitionTable),
        Verdict::NotApplicable
    );
}

/// A non-throwing row lock outside a transaction in an IR with no
/// transaction anywhere produces the entity's verdicts instead of failing
/// on undeclared `Free` or `rowLock` (#163).
#[test]
fn a_non_throwing_row_lock_with_no_transaction_anywhere_gives_verdicts() {
    let ir = doc_ir(vec![
        create_doc(),
        process(
            "Doc.touch",
            10,
            vec![
                json!({"op": "lock", "kind": "row", "entity": "Doc", "row": {"id": "id"},
                       "throws": false, "at": at(10)}),
                json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                       "where": {"in": ["NEW"]}, "to": "OPEN", "on_no_match": "noop",
                       "at": at(12)}),
            ],
        ),
        process(
            "Doc.finish",
            20,
            vec![json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                        "where": {"in": ["OPEN"]}, "to": "DONE", "on_no_match": "noop",
                        "at": at(20)})],
        ),
    ]);
    let report = check_builtin(&ir);
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Holds);
    assert_eq!(report.verdict(Promise::TransitionIsGuarded), Verdict::Holds);
    assert_eq!(report.verdict(Promise::NoStaleTransition), Verdict::Holds);
    assert_eq!(report.verdict(Promise::NoDeadState), Verdict::Violated);
    assert_eq!(
        offending(&report, Promise::NoDeadState),
        vec![(0, "VOID".into())]
    );
    assert_eq!(
        report.verdict(Promise::FollowsTransitionTable),
        Verdict::NotApplicable
    );
}

/// A key lock outside a transaction in an IR with no transaction anywhere
/// does nothing (no undeclared `adv` error) and lets the unguarded writers
/// race (#163).
#[test]
fn a_key_lock_with_no_transaction_anywhere_gives_verdicts() {
    let ir = doc_ir(vec![
        create_doc(),
        key_locked_transition("Doc.finish", 10, "DONE", false),
        key_locked_transition("Doc.void", 20, "VOID", false),
    ]);
    let report = check_builtin(&ir);
    let expected = vec![(16, "VOID -> DONE".into()), (26, "DONE -> VOID".into())];
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Violated);
    assert_eq!(offending(&report, Promise::TerminalIsFinal), expected);
    assert_eq!(
        report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
    assert_eq!(
        offending(&report, Promise::TransitionIsGuarded),
        vec![(16, String::new()), (26, String::new())]
    );
    assert_eq!(
        report.verdict(Promise::NoStaleTransition),
        Verdict::Violated
    );
    assert_eq!(offending(&report, Promise::NoStaleTransition), expected);
    assert_eq!(report.verdict(Promise::NoDeadState), Verdict::Violated);
    assert_eq!(
        offending(&report, Promise::NoDeadState),
        vec![(0, "OPEN".into())]
    );
    assert_eq!(
        report.verdict(Promise::FollowsTransitionTable),
        Verdict::NotApplicable
    );
}

// --- Whole projects: corpus twins edited into #162 and #163 ---------------

fn corpus_twin(case_name: &str, twin: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(case_name)
        .join(twin)
}

/// Runs `anabasis check --format json` on `dir` with `checker` and returns
/// `(exit code, parsed JSON report)`.
fn run_bin(dir: &Path, checker: Option<&str>) -> (Option<i32>, Value) {
    let mut cmd = Command::new(BIN);
    cmd.args(["check", "--format", "json"]);
    if let Some(c) = checker {
        cmd.args(["--checker", c]);
    }
    let out = cmd.arg(dir).output().expect("run anabasis");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "exit={:?}: {e}: stderr={}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code(), report)
}

/// Summaries of all built-in entity verdicts and user-promise verdicts (plus
/// state counts) so everystate and TLC can be compared directly.
#[allow(clippy::type_complexity)]
fn report_summary(
    report: &Value,
) -> (
    Vec<(String, Option<u64>, Vec<(String, String)>)>,
    Vec<(String, String, Option<u64>, Vec<String>)>,
) {
    let entities = report["entities"]
        .as_array()
        .expect("entities")
        .iter()
        .map(|e| {
            let name = e["entity"].as_str().expect("entity name").to_owned();
            let states = e["states"].as_u64();
            let promises = e["promises"]
                .as_array()
                .expect("entity promises")
                .iter()
                .map(|p| {
                    (
                        p["promise"].as_str().expect("promise").to_owned(),
                        p["verdict"].as_str().expect("verdict").to_owned(),
                    )
                })
                .collect();
            (name, states, promises)
        })
        .collect();
    let promises = report["promises"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|p| {
                    let name = p["promise"].as_str().expect("promise").to_owned();
                    let verdict = p["verdict"].as_str().expect("verdict").to_owned();
                    let states = p["states"].as_u64();
                    let ats = p["findings"]
                        .as_array()
                        .map(|fs| {
                            fs.iter()
                                .map(|f| f["at"].as_str().unwrap_or_default().to_owned())
                                .collect()
                        })
                        .unwrap_or_default();
                    (name, verdict, states, ats)
                })
                .collect()
        })
        .unwrap_or_default();
    (entities, promises)
}

/// Runs `check --format json` on `dir` with everystate and, when TLC is
/// configured (or required), with `--checker tlc`, asserting identical exit
/// code, verdicts, findings and state counts.
fn check_project_both(dir: &Path) -> (Option<i32>, Value) {
    let (code, report) = run_bin(dir, None);
    match Checker::tlc() {
        Ok(_) => {
            let (tlc_code, tlc_report) = run_bin(dir, Some("tlc"));
            assert_eq!(
                tlc_code, code,
                "TLC (left) and everystate (right) exit code"
            );
            assert_eq!(
                report_summary(&tlc_report),
                report_summary(&report),
                "TLC (left) and everystate (right) disagree"
            );
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    (code, report)
}

/// Taking the transaction off `claim` in `34-job-claim-parent-filter/fixed`
/// leaves `queue.update` as a row lock outside a transaction: on Postgres it
/// holds nothing after its statement, so `no-job-runs-in-a-paused-queue` is
/// violated on both checkers (#162).
#[test]
fn a_row_lock_outside_a_transaction_breaks_case_34() {
    let dir = TempDir::new("v08-162-case34");
    copy_project(&corpus_twin("34-job-claim-parent-filter", "fixed"), &dir.0);
    edits(
        &dir.0.join("src/jobs/jobs.service.ts"),
        &[
            (
                "  claim(queueId: string, jobId: string) {\n    return this.prisma.$transaction(async (tx) => {\n",
                "  async claim(queueId: string, jobId: string) {\n",
            ),
            ("await tx.queue.update(", "await this.prisma.queue.update("),
            (
                "await tx.job.updateMany({\n        where: { id: jobId,",
                "await this.prisma.job.updateMany({\n        where: { id: jobId,",
            ),
            (
                "      return claimed;\n    });\n  }",
                "      return claimed;\n  }",
            ),
        ],
    );
    let (code, report) = check_project_both(&dir.0);
    assert_eq!(code, Some(1));
    let promise = report["promises"]
        .as_array()
        .expect("promises")
        .iter()
        .find(|p| p["promise"] == "no-job-runs-in-a-paused-queue")
        .expect("no-job-runs-in-a-paused-queue");
    assert_eq!(promise["verdict"], "violated");
    let ats: Vec<&str> = promise["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .map(|f| f["at"].as_str().expect("at"))
        .collect();
    assert!(
        ats.iter()
            .any(|loc| loc.starts_with("src/jobs/jobs.service.ts:")),
        "expected finding in jobs.service.ts, got {ats:?}"
    );
    assert!(
        report["uncovered"].as_array().is_some_and(Vec::is_empty),
        "unexpected uncovered: {}",
        report["uncovered"]
    );
}

/// Removing `status: 'ACTIVE'` from `pause` in `07-subscription-pause/buggy`
/// turns `pause` into a row lock in a project with no transactions: `check`
/// produces a report on both checkers with every built-in promise verdict
/// for `Subscription` (#163).
#[test]
fn a_row_lock_with_no_transactions_gets_verdicts_in_case_07() {
    let dir = TempDir::new("v08-163-case07");
    copy_project(&corpus_twin("07-subscription-pause", "buggy"), &dir.0);
    edit(
        &dir.0.join("src/subscriptions/subscriptions.service.ts"),
        "where: { id, status: 'ACTIVE' },",
        "where: { id },",
    );
    let (code, report) = check_project_both(&dir.0);
    assert_eq!(code, Some(1));
    assert_eq!(
        common::verdict(&report, "Subscription", "terminal-is-final"),
        "holds"
    );
    assert_eq!(
        common::verdict(&report, "Subscription", "transition-is-guarded"),
        "holds"
    );
    assert_eq!(
        common::verdict(&report, "Subscription", "no-stale-transition"),
        "holds"
    );
    assert_eq!(
        common::verdict(&report, "Subscription", "no-dead-state"),
        "violated"
    );
    assert_eq!(
        common::verdict(&report, "Subscription", "follows-transition-table"),
        "n/a"
    );
    let dead_states: Vec<&str> = report["entities"]
        .as_array()
        .expect("entities")
        .iter()
        .find(|e| e["entity"] == "Subscription")
        .expect("Subscription")["promises"]
        .as_array()
        .expect("promises")
        .iter()
        .find(|p| p["promise"] == "no-dead-state")
        .expect("no-dead-state")["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .map(|f| f["state"].as_str().expect("state"))
        .collect();
    assert_eq!(dead_states, vec!["PAUSED"]);
    assert!(
        report["uncovered"].as_array().is_some_and(Vec::is_empty),
        "unexpected uncovered: {}",
        report["uncovered"]
    );
}
