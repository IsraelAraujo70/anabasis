//! Write filters on a related row, promises read through a relation, and
//! `findMany` rows aggregated in memory (#42). The first tests are rules of
//! the model on hand-written IR (`docs/model.md`, "A related row"); each
//! asserts a verdict the rule decides, and was seen failing with the rule
//! mutated. The last ones edit the fixed twins of corpus cases 33 and 34 into
//! code with a real race or bug: the promise must break again, or the model
//! missed what the code does (a false pass).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::check::{self, Checker, Options, Report, Verdict};
use anabasis::ir::Ir;
use common::{BIN, TempDir, copy_project, edit, require_everystate};
use serde_json::{Value, json};

fn at(line: u32) -> String {
    format!("src/q.ts:{line}:1")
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
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

/// The verdict and violation lines of the one user promise; TLC, when
/// configured, must agree, with the same state count.
fn verdict(ir: &Ir) -> (Verdict, Vec<u32>) {
    let summary = |r: &Report| {
        let p = r.promises.first().expect("one user promise");
        (
            p.verdict,
            p.findings.iter().map(|f| f.at.line).collect::<Vec<_>>(),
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

/// Queue (ACTIVE, PAUSED; `running` when `counted`) and Job (PENDING,
/// RUNNING, DONE), Job relating to Queue by `queueId`.
fn queues(counted: bool, promise: Value, processes: Vec<Value>) -> Ir {
    let mut queue = json!({
        "name": "Queue",
        "status": {"field": "status", "enum": "QueueStatus", "at": "prisma/schema.prisma:20:3"},
        "default": "ACTIVE", "terminal": [], "generated": ["id"],
        "states": [
            {"name": "ACTIVE", "at": "prisma/schema.prisma:2:3"},
            {"name": "PAUSED", "at": "prisma/schema.prisma:3:3"},
        ],
    });
    if counted {
        queue["fields"] = json!([{"name": "running", "at": "prisma/schema.prisma:21:3"}]);
    }
    let value = json!({
        "ir": 12,
        "entities": [queue, {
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

/// `queue: { status: ACTIVE }` on the queue `queueId` names.
fn active_queue() -> Value {
    json!([{"entity": "Queue", "fk": "queueId", "row": {"id": "queueId"}, "where": {"in": ["ACTIVE"]}}])
}

/// The claim of a pending job, `related` its relation filters.
fn claim_job(related: Value, line: u32) -> Value {
    json!({"op": "write", "entity": "Job", "row": {"id": "jobId"}, "where": {"in": ["PENDING"]},
           "to": "RUNNING", "related": related, "on_no_match": "noop", "bind": "claimed",
           "at": at(line)})
}

fn create_queue(counted: bool) -> Value {
    let mut c =
        json!({"op": "create", "entity": "Queue", "status": {"default": true}, "at": at(1)});
    if counted {
        c["set"] = json!({"running": 0});
    }
    process("createQueue", 1, vec![c])
}

fn resume() -> Value {
    process(
        "resume",
        60,
        vec![
            json!({"op": "write", "entity": "Queue", "row": {"id": "queueId"},
        "where": {"in": ["PAUSED"]}, "to": "ACTIVE", "on_no_match": "noop", "at": at(60)}),
        ],
    )
}

// --- A write of another entity filtering on the tracked row (case 33) -----

/// `status !== PAUSED || running === 0` on Queue.
fn runs_nothing() -> Value {
    json!({"name": "paused-queue-runs-nothing", "entity": "Queue", "at": "anabasis.promises.ts:1:1",
           "holds": {"or": [{"cmp": [{"field": "status"}, "!=", "PAUSED"]},
                            {"cmp": [{"field": "running"}, "=", 0]}]}})
}

/// The claim counts its run on the queue (`count_first`: before claiming the
/// job, which takes the queue's lock first), then claims the job with
/// `related`, and rolls back when that matched nothing.
fn counted_claim(related: Value, count_first: bool) -> Value {
    let count = json!({"op": "write", "entity": "Queue", "row": {"id": "queueId"}, "where": "any",
                       "set": {"running": {"add": 1}}, "on_no_match": "throw", "at": at(40)});
    let mut body = vec![claim_job(related, 41), throw_unless("claimed", 42)];
    if count_first {
        body.insert(0, count);
    } else {
        body.push(count);
    }
    process("claim", 39, vec![tx(39, body)])
}

fn counted_processes(claim: Value) -> Vec<Value> {
    let pause = process(
        "pause",
        20,
        vec![json!({"op": "write", "entity": "Queue",
        "row": {"id": "queueId"}, "where": {"in": ["ACTIVE"]},
        "match": [{"field": "running", "op": "=", "value": 0}], "to": "PAUSED",
        "on_no_match": "noop", "at": at(20)})],
    );
    // A gauge that never goes below zero: the jobs it counts are not in
    // this model.
    let finish = process(
        "finish",
        50,
        vec![json!({"op": "write", "entity": "Queue",
        "row": {"id": "queueId"}, "where": "any", "match": [{"field": "running", "op": ">", "value": 0}],
        "set": {"running": {"sub": 1}}, "on_no_match": "noop", "at": at(50)})],
    );
    vec![create_queue(true), pause, resume(), claim, finish]
}

/// A claim that holds the queue's lock rolls back when the queue it saw is
/// paused: its write of a job matched nothing. Without the filter (or with
/// the filter read as opaque) the paused queue counts a run.
#[test]
fn a_write_of_another_entity_matches_only_while_the_related_row_passes() {
    let with = queues(
        true,
        runs_nothing(),
        counted_processes(counted_claim(active_queue(), true)),
    );
    assert_eq!(verdict(&with), (Verdict::Holds, vec![]));
    let without = queues(
        true,
        runs_nothing(),
        counted_processes(counted_claim(json!([]), true)),
    );
    assert_eq!(verdict(&without), (Verdict::Violated, vec![40]));
}

/// Postgres reads the related row at the statement's snapshot, without a
/// lock: a claim that counts its run only after the job's write saw an
/// ACTIVE queue races with the pause, which commits in between.
#[test]
fn a_relation_filter_reads_the_related_row_without_locking_it() {
    let late = queues(
        true,
        runs_nothing(),
        counted_processes(counted_claim(active_queue(), false)),
    );
    assert_eq!(verdict(&late), (Verdict::Violated, vec![40]));
}

// --- A promise read through a relation (case 34) --------------------------

/// `status !== RUNNING || queue.status !== PAUSED` on Job.
fn no_job_runs_paused() -> Value {
    json!({"name": "no-job-runs-in-a-paused-queue", "entity": "Job", "at": "anabasis.promises.ts:1:1",
           "holds": {"or": [{"cmp": [{"field": "status"}, "!=", "RUNNING"]},
                            {"cmp": [{"field": "status", "via": "queueId"}, "!=", "PAUSED"]}]}})
}

/// The pause: PAUSED, then the queue's jobs listed and, with `checks`,
/// rolled back when one of them runs.
fn pause(checks: bool, exact: bool) -> Value {
    let mut body = vec![
        json!({"op": "write", "entity": "Queue", "row": {"id": "queueId"}, "where": {"in": ["ACTIVE"]},
               "to": "PAUSED", "on_no_match": "noop", "bind": "paused", "at": at(21)}),
        throw_unless("paused", 22),
        json!({"op": "read_many", "entity": "Job", "where": "any",
               "match": [{"field": "queueId", "op": "=", "value": "queueId"}], "exact": exact,
               "bind": "jobs", "at": at(24)}),
    ];
    if checks {
        body.push(
            json!({"op": "if", "cond": {"some": "jobs", "in": ["RUNNING"]}, "at": at(25),
                         "then": [{"op": "throw", "at": at(26)}]}),
        );
    }
    process("pause", 20, vec![tx(20, body)])
}

/// The claim: the queue's lock first (`locks`; a lock that throws on no row
/// when `throws`), then the job's write with `related`.
fn locked_claim(related: Value, locks: bool, throws: bool) -> Value {
    let mut body = vec![claim_job(related, 41), throw_unless("claimed", 42)];
    if locks {
        body.insert(
            0,
            json!({"op": "lock", "kind": "row", "entity": "Queue", "row": {"id": "queueId"},
                              "throws": throws, "at": at(40)}),
        );
    }
    process("claim", 39, vec![tx(39, body)])
}

fn related_processes(pause: Value, claim: Value) -> Vec<Value> {
    let enqueue = process(
        "enqueue",
        10,
        vec![json!({"op": "create", "entity": "Job",
        "status": {"default": true}, "set": {"queueId": "queueId"}, "at": at(10)})],
    );
    let finish = process(
        "finish",
        50,
        vec![json!({"op": "write", "entity": "Job",
        "row": {"id": "jobId"}, "where": {"in": ["RUNNING"]}, "to": "DONE", "on_no_match": "noop",
        "at": at(50)})],
    );
    vec![create_queue(false), pause, resume(), enqueue, claim, finish]
}

/// The model holds the job's own queue next to it: a claim whose write asks
/// for an ACTIVE queue, under the queue's lock, never runs a job in a paused
/// queue; one that does not ask does.
#[test]
fn a_promise_reads_the_status_of_the_related_row() {
    let fixed = queues(
        false,
        no_job_runs_paused(),
        related_processes(pause(true, true), locked_claim(active_queue(), true, true)),
    );
    assert_eq!(verdict(&fixed), (Verdict::Holds, vec![]));
    let buggy = queues(
        false,
        no_job_runs_paused(),
        related_processes(pause(true, true), locked_claim(json!([]), true, true)),
    );
    assert_eq!(verdict(&buggy), (Verdict::Violated, vec![41]));
}

/// Without the queue's lock, the filter's look at the queue and the pause's
/// look at the jobs both pass, and both commit: a write skew.
#[test]
fn a_relation_filter_without_the_related_rows_lock_is_a_write_skew() {
    let skew = queues(
        false,
        no_job_runs_paused(),
        related_processes(pause(true, true), locked_claim(active_queue(), false, true)),
    );
    assert_eq!(verdict(&skew), (Verdict::Violated, vec![41]));
}

/// A `findMany` filtered on the foreign key alone lists the tracked row
/// whenever it is the queue's: the pause sees the running job. Not exact,
/// it may miss it, and the pause lands on a running job.
#[test]
fn an_exact_list_of_the_related_rows_children_holds_the_tracked_row() {
    let exact = queues(
        false,
        no_job_runs_paused(),
        related_processes(pause(true, true), locked_claim(active_queue(), true, true)),
    );
    assert_eq!(verdict(&exact), (Verdict::Holds, vec![]));
    let inexact = queues(
        false,
        no_job_runs_paused(),
        related_processes(pause(true, false), locked_claim(active_queue(), true, true)),
    );
    assert_eq!(verdict(&inexact), (Verdict::Violated, vec![24]));
    let unchecked = queues(
        false,
        no_job_runs_paused(),
        related_processes(pause(false, true), locked_claim(active_queue(), true, true)),
    );
    assert_eq!(verdict(&unchecked), (Verdict::Violated, vec![24]));
}

/// The foreign key: a job exists only once its queue does. A claim that
/// reads its job first (and throws when there is none) then always finds
/// the queue its lock names, even with a lock that finds nothing quietly
/// (an `updateMany` of the queue by id). Without the rule the job could
/// exist before its queue, the lock take nothing, and the claim race with
/// the pause.
#[test]
fn a_row_is_made_only_once_its_related_row_exists() {
    let read_job = json!({"op": "read", "entity": "Job", "row": {"id": "jobId"}, "where": "any",
                          "bind": "job", "on_no_match": "throw", "at": at(38)});
    let claim = process(
        "claim",
        37,
        vec![tx(
            37,
            vec![
                read_job,
                json!({"op": "lock", "kind": "row", "entity": "Queue", "row": {"id": "queueId"}, "at": at(40)}),
                claim_job(active_queue(), 41),
                throw_unless("claimed", 42),
            ],
        )],
    );
    let fk = queues(
        false,
        no_job_runs_paused(),
        related_processes(pause(true, true), claim),
    );
    assert_eq!(verdict(&fk), (Verdict::Holds, vec![]));
}

/// Only a filter through the foreign key that names the related row reads
/// it: a claim that asks its queue for nothing and its `origin` (another
/// relation to Queue) to be ACTIVE runs a job in a paused queue.
#[test]
fn a_filter_through_another_foreign_key_reads_another_row() {
    let related = json!([
        {"entity": "Queue", "fk": "queueId", "row": {"id": "queueId"}, "where": "any"},
        {"entity": "Queue", "fk": "originId", "row": {"id": "?"}, "where": {"in": ["ACTIVE"]}},
    ]);
    let other = queues(
        false,
        no_job_runs_paused(),
        related_processes(pause(true, true), locked_claim(related, true, true)),
    );
    assert_eq!(verdict(&other), (Verdict::Violated, vec![41]));
}

// --- Writes of no one row commit only the rows they wrote (#39) -----------

/// A bulk write outside a transaction commits the rows it wrote, not
/// another transaction's uncommitted write to another row: a row that is
/// DONE only inside a transaction never commits as DONE.
#[test]
fn a_bulk_write_commits_only_its_own_rows() {
    let value = json!({
        "ir": 12,
        "entities": [{
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:20:3"},
            "default": "NEW", "terminal": [], "generated": ["id"],
            "states": [
                {"name": "NEW", "at": "prisma/schema.prisma:2:3"},
                {"name": "OPEN", "at": "prisma/schema.prisma:3:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:4:3"},
            ],
        }],
        "processes": [
            // DONE for a moment, inside a transaction that ends with the
            // row back to NEW, or rolls back.
            process("tryDone", 10, vec![tx(10, vec![
                json!({"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["NEW"]},
                       "to": "DONE", "on_no_match": "noop", "at": at(11)}),
                json!({"op": "if", "cond": "opaque", "at": at(12),
                       "then": [{"op": "throw", "at": at(13)}]}),
                json!({"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["DONE"]},
                       "to": "NEW", "on_no_match": "noop", "bind": "back", "at": at(14)}),
                throw_unless("back", 15),
            ])]),
            process("openAll", 20, vec![json!({"op": "write", "entity": "Doc", "row": "*",
                "where": {"in": ["NEW"]}, "to": "OPEN", "on_no_match": "noop", "at": at(20)})]),
        ],
        "transition_tables": [],
        "promises": [{"name": "never-done", "entity": "Doc", "rows": ["a", "b"],
                      "at": "anabasis.promises.ts:1:1",
                      "holds": {"and": [{"cmp": [{"field": "status", "row": "a"}, "!=", "DONE"]},
                                        {"cmp": [{"field": "status", "row": "b"}, "!=", "DONE"]}]}}],
        "uncovered": [],
    });
    let ir: Ir = serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"));
    assert_eq!(verdict(&ir), (Verdict::Holds, vec![]));
}

// --- The fixed twins of cases 33 and 34, edited into real bugs ------------

fn case(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(name)
        .join("fixed")
}

const SERVICE: &str = "src/jobs/jobs.service.ts";

/// The verdict of `promise` after `change` edits a copy of `case`'s fixed
/// twin.
fn verdict_after(case_name: &str, promise: &str, name: &str, change: impl FnOnce(&Path)) -> String {
    require_everystate();
    let dir = TempDir::new(name);
    copy_project(&case(case_name), &dir.0);
    change(&dir.0);
    let out = Command::new(BIN)
        .args(["check", "--format", "json"])
        .arg(&dir.0)
        .output()
        .expect("run anabasis");
    let report: Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stderr)));
    report["promises"]
        .as_array()
        .expect("promises")
        .iter()
        .find(|p| p["promise"] == promise)
        .unwrap_or_else(|| panic!("no {promise} in {report}"))["verdict"]
        .as_str()
        .expect("a verdict")
        .to_owned()
}

const Q33: &str = "33-job-queue-paused";
const P33: &str = "paused-queue-runs-nothing";
const Q34: &str = "34-job-claim-parent-filter";
const P34: &str = "no-job-runs-in-a-paused-queue";
const FILTER: &str = "status: JobStatus.PENDING, queue: { status: QueueStatus.ACTIVE } },";

#[test]
fn the_fixed_twins_hold() {
    assert_eq!(verdict_after(Q33, P33, "rel-33", |_| {}), "holds");
    assert_eq!(verdict_after(Q34, P34, "rel-34", |_| {}), "holds");
}

/// The claim counts its run after the job's write: the pause commits in
/// between, over a queue whose count it read as 0.
#[test]
fn counting_the_run_after_the_claim_races_with_the_pause() {
    let v = verdict_after(Q33, P33, "rel-33-late-count", |d| {
        let count = "      await tx.queue.update({ where: { id: queueId }, data: { running: { increment: 1 } } });\n";
        edit(&d.join(SERVICE), count, "");
        edit(
            &d.join(SERVICE),
            "      return claimed;\n    });\n  }\n\n  finish",
            &format!("{count}      return claimed;\n    }});\n  }}\n\n  finish"),
        );
    });
    assert_eq!(v, "violated");
}

/// `isNot` is not the filter `is`: it matches every queue that is not
/// ACTIVE, and must not count as asking for one.
#[test]
fn is_not_is_no_filter_for_an_active_queue() {
    let v = verdict_after(Q33, P33, "rel-33-is-not", |d| {
        edit(
            &d.join(SERVICE),
            FILTER,
            "status: JobStatus.PENDING, queue: { isNot: { status: QueueStatus.ACTIVE } } },",
        );
    });
    assert_eq!(v, "violated");
}

/// `is` is the same filter as the bare object.
#[test]
fn is_is_the_filter_on_the_related_row() {
    let v = verdict_after(Q33, P33, "rel-33-is", |d| {
        edit(
            &d.join(SERVICE),
            FILTER,
            "status: JobStatus.PENDING, queue: { is: { status: QueueStatus.ACTIVE } } },",
        );
    });
    assert_eq!(v, "holds");
}

/// A filter that only matches more queues (any status but one nobody has)
/// does not keep a paused queue out.
#[test]
fn a_filter_a_paused_queue_passes_keeps_nothing_out() {
    let v = verdict_after(Q33, P33, "rel-33-not-in", |d| {
        edit(
            &d.join(SERVICE),
            FILTER,
            "status: JobStatus.PENDING, queue: { status: { not: QueueStatus.ACTIVE } } },",
        );
    });
    assert_eq!(v, "violated");
}

/// The claim without the queue's lock: a write skew with the pause.
#[test]
fn a_claim_without_the_queues_lock_races_with_the_pause() {
    let v = verdict_after(Q34, P34, "rel-34-no-lock", |d| {
        edit(
            &d.join(SERVICE),
            "      await tx.queue.update({ where: { id: queueId }, data: { lastClaimAt: new Date() } });\n",
            "",
        );
    });
    assert_eq!(v, "violated");
}

/// The pause tests every job but the running ones.
#[test]
fn a_pause_that_counts_other_jobs_misses_the_running_one() {
    let v = verdict_after(Q34, P34, "rel-34-pending", |d| {
        edit(
            &d.join(SERVICE),
            "job.status === JobStatus.RUNNING",
            "job.status === JobStatus.PENDING",
        );
    });
    assert_eq!(v, "violated");
}

/// `every` is the opposite test: the pause goes ahead when every job runs.
#[test]
fn every_is_not_some() {
    let v = verdict_after(Q34, P34, "rel-34-every", |d| {
        edit(
            &d.join(SERVICE),
            "const running = jobs.filter((job) => job.status === JobStatus.RUNNING).length;\n      if (running > 0) {",
            "const running = jobs.length;\n      if (jobs.every((job) => job.status === JobStatus.RUNNING) && running > 0) {",
        );
    });
    assert_eq!(v, "violated");
}

/// A list cut by `take` may leave the running job out.
#[test]
fn a_list_cut_by_take_may_miss_the_running_job() {
    let v = verdict_after(Q34, P34, "rel-34-take", |d| {
        edit(
            &d.join(SERVICE),
            "{ where: { queueId }, select: { status: true } }",
            "{ where: { queueId }, select: { status: true }, take: 10 }",
        );
    });
    assert_eq!(v, "violated");
}

/// A list of another queue's jobs says nothing about this queue's.
#[test]
fn a_list_of_another_queues_jobs_is_not_this_queues() {
    let v = verdict_after(Q34, P34, "rel-34-other", |d| {
        edit(
            &d.join(SERVICE),
            "{ where: { queueId }, select: { status: true } }",
            "{ where: { queueId: `${queueId}-next` }, select: { status: true } }",
        );
    });
    assert_eq!(v, "violated");
}

// --- From the cross-review: each was a false pass -------------------------

const SCHEMA: &str = "prisma/schema.prisma";
const CONTROLLER: &str = "src/jobs/jobs.controller.ts";

/// A filter through another relation to the same entity (`origin`) asks
/// another row: it does not keep a paused queue out.
#[test]
fn a_filter_through_another_relation_is_not_on_the_related_row() {
    let v = verdict_after(Q34, P34, "rel-34-origin", |d| {
        edit(
            &d.join(SCHEMA),
            "  queue     Queue     @relation(fields: [queueId], references: [id])",
            "  queue     Queue     @relation(\"queue\", fields: [queueId], references: [id])\n  originId  String\n  origin    Queue     @relation(\"origin\", fields: [originId], references: [id])",
        );
        edit(
            &d.join(SCHEMA),
            "  jobs        Job[]",
            "  jobs        Job[]       @relation(\"queue\")\n  origins     Job[]       @relation(\"origin\")",
        );
        edit(
            &d.join(SERVICE),
            "data: { queueId, payload }",
            "data: { queueId, originId: queueId, payload }",
        );
        edit(
            &d.join(SERVICE),
            FILTER,
            "status: JobStatus.PENDING, origin: { status: QueueStatus.ACTIVE } },",
        );
    });
    assert_eq!(v, "violated");
}

/// A running job moved into a paused queue runs in it.
#[test]
fn a_job_moved_to_another_queue_relates_to_another_row() {
    let v = verdict_after(Q34, P34, "rel-34-move", |d| {
        edit(
            &d.join(CONTROLLER),
            "  @Post(':queueId/jobs/:jobId/finish')",
            "  @Post(':queueId/jobs/:jobId/move')\n  move(@Param('queueId') queueId: string, @Param('jobId') jobId: string) {\n    return this.jobs.move(jobId, queueId);\n  }\n\n  @Post(':queueId/jobs/:jobId/finish')",
        );
        edit(
            &d.join(SERVICE),
            "  async finish(",
            "  move(jobId: string, toQueueId: string) {\n    return this.prisma.job.update({ where: { id: jobId }, data: { queueId: toQueueId } });\n  }\n\n  async finish(",
        );
    });
    assert_eq!(v, "violated");
}

/// Prisma sends no `UPDATE`, and takes no lock, for a `data` that sets no
/// column: the claim races with the pause again.
#[test]
fn an_update_that_sets_nothing_locks_nothing() {
    for (name, data) in [
        ("rel-34-empty", "{}"),
        ("rel-34-undefined", "{ lastClaimAt: undefined }"),
        (
            "rel-34-set-undefined",
            "{ lastClaimAt: { set: undefined } }",
        ),
    ] {
        let v = verdict_after(Q34, P34, name, |d| {
            edit(
                &d.join(SERVICE),
                "data: { lastClaimAt: new Date() }",
                &format!("data: {data}"),
            );
        });
        assert_eq!(v, "violated", "{name}");
    }
}
