//! The declared scope (#102, `[scope]` in `anabasis.toml`): a check about
//! some entry points only. It is applied before slicing; every verdict
//! says what it covers, and an entry point out of scope that a model would
//! keep is listed, never dropped in silence. No scope, or an empty one,
//! changes nothing.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::check::{
    self, Checker, Options, Pattern, Promise, Report, Scope, TriggerKind, Verdict,
};
use anabasis::ir::Ir;
use common::{BIN, TempDir};
use serde_json::{Value, json};

fn case(name: &str, variant: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(name)
        .join(variant)
}

fn ir_of(dir: &Path) -> Ir {
    let path = dir.join("expected-ir.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn run(ir: &Ir, scope: Scope) -> Report {
    common::require_everystate();
    check::check(
        ir,
        &Options {
            checker: Checker::everystate(),
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope,
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

fn admin_out() -> Scope {
    Scope {
        include: vec![],
        exclude: vec![Pattern::Class("Admin*Controller".into())],
    }
}

/// The scope of case 52 is the one its `anabasis.toml` declares.
#[test]
fn case_52_declares_the_scope_these_tests_use() {
    let text = fs::read_to_string(case("52-payment-admin-scope", "fixed").join("anabasis.toml"))
        .expect("anabasis.toml");
    let table: toml::Table = toml::from_str(&text).expect("TOML");
    let scope: Scope = table["scope"].clone().try_into().expect("a scope");
    assert_eq!(scope, admin_out());
}

#[test]
fn the_back_office_breaks_the_fixed_twin_unless_the_scope_leaves_it_out() {
    let ir = ir_of(&case("52-payment-admin-scope", "fixed"));
    let whole = run(&ir, Scope::default());
    assert_eq!(whole.verdict(Promise::TerminalIsFinal), Verdict::Violated);
    assert_eq!(
        whole.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
    assert!(whole.entities.iter().all(|e| e.scope.is_none()));

    let scoped = run(&ir, admin_out());
    for promise in Promise::ALL {
        assert_ne!(scoped.verdict(promise), Verdict::Violated, "{promise}");
    }
    let scope = scoped.entities[0].scope.as_ref().expect("a scope report");
    assert_eq!((scope.in_scope, scope.out_of_scope), (4, 2));
    let excluded: Vec<(&str, bool, String)> = scope
        .excluded
        .iter()
        .map(|x| (x.process.as_str(), x.writes, x.at.to_string()))
        .collect();
    assert_eq!(
        excluded,
        [(
            "AdminPaymentsController.overrideStatus",
            true,
            "src/admin/admin-payments.controller.ts:18:3".to_owned()
        )]
    );
    let text = check::report::render(&scoped);
    for line in [
        "scope: the verdicts are for the 4 entry point(s) in scope; 2 are out of scope",
        "out of scope, changes what this model holds: AdminPaymentsController.overrideStatus (PATCH /admin/payments/:id/status) at src/admin/admin-payments.controller.ts:18:3",
    ] {
        assert!(text.contains(line), "missing `{line}` in\n{text}");
    }
}

/// The scope never hides a bug in scope: the buggy twin's webhook still
/// breaks the promise with the back office left out.
#[test]
fn a_bug_in_scope_is_still_found() {
    let report = run(
        &ir_of(&case("52-payment-admin-scope", "buggy")),
        admin_out(),
    );
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Violated);
}

/// A user promise's verdict says its scope too, and lists the writers of
/// the fields it names that the scope left out.
#[test]
fn a_user_promise_lists_the_writers_out_of_scope() {
    let ir = ir_of(&case("08-stock-oversell", "fixed"));
    let report = run(
        &ir,
        Scope {
            include: vec![],
            exclude: vec![Pattern::Method("ProductsController.restock".into())],
        },
    );
    let p = &report.promises[0];
    assert_eq!(p.verdict, Verdict::Holds);
    let scope = p.scope.as_ref().expect("a scope report");
    let excluded: Vec<(&str, bool)> = scope
        .excluded
        .iter()
        .map(|x| (x.process.as_str(), x.writes))
        .collect();
    assert_eq!(excluded, [("ProductsController.restock", true)]);
    assert_eq!(
        scope.in_scope + scope.out_of_scope,
        ir.processes.len(),
        "{scope:?}"
    );
}

fn at(line: u32) -> String {
    format!("src/app.ts:{line}:1")
}

/// `Doc` (OPEN, DONE), written by `close`; `peek` reads it, `report` runs
/// on a schedule and does nothing to it.
fn docs() -> Ir {
    let value = json!({
        "ir": 17,
        "entities": [{
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN", "terminal": ["DONE"], "generated": [],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
        }],
        "processes": [
            {"id": "DocsController.close", "trigger": {"kind": "http", "route": "POST /docs/:id/close"},
             "at": at(1), "body": [
                {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
                 "to": "DONE", "on_no_match": "noop", "at": at(2)}
             ]},
            {"id": "DocsController.peek", "trigger": {"kind": "http", "route": "GET /docs/:id"},
             "at": at(3), "body": [
                {"op": "read", "entity": "Doc", "row": {"id": "id"}, "where": "any", "bind": "doc",
                 "on_no_match": "throw", "at": at(4)}
             ]},
            {"id": "ReportJob.run", "trigger": {"kind": "cron", "schedule": "0 * * * *"},
             "at": at(5), "body": []},
        ],
        "transition_tables": [],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn excluded_of(ir: &Ir, scope: &Scope) -> Option<Vec<(String, bool)>> {
    let slices = check::slices_with(
        ir,
        check::DEFAULT_INSTANCES,
        check::DEFAULT_VALUES,
        check::DEFAULT_ROWS,
        check::DEFAULT_SYMMETRY,
        scope,
    );
    slices[0]
        .excluded()
        .map(|xs| xs.iter().map(|x| (x.process.clone(), x.writes)).collect())
}

/// An excluded entry point that only reads the rows is listed as a reader;
/// one the model would not keep anyway is only counted.
#[test]
fn an_excluded_reader_is_listed_and_one_that_touches_nothing_only_counted() {
    let ir = docs();
    let scope = Scope {
        include: vec![Pattern::Route("POST /docs/*".into())],
        exclude: vec![],
    };
    assert_eq!(
        excluded_of(&ir, &scope),
        Some(vec![("DocsController.peek".into(), false)])
    );
    let text = {
        let report = run(&ir, scope);
        let s = report.entities[0].scope.clone().expect("a scope report");
        assert_eq!((s.in_scope, s.out_of_scope), (1, 2));
        check::report::render(&report)
    };
    assert!(
        text.contains(
            "out of scope, reads or locks what this model holds: DocsController.peek (GET /docs/:id)"
        ),
        "{text}"
    );
}

/// Each kind of pattern selects what it names.
#[test]
fn patterns_match_by_class_method_route_and_trigger() {
    let ir = docs();
    let admitted = |pat: Pattern| -> Vec<String> {
        let scope = Scope {
            include: vec![pat],
            exclude: vec![],
        };
        ir.processes
            .iter()
            .filter(|p| scope.admits(p))
            .map(|p| p.id.clone())
            .collect()
    };
    let close = || vec!["DocsController.close".to_owned()];
    assert_eq!(
        admitted(Pattern::Class("DocsController".into())),
        ["DocsController.close", "DocsController.peek"]
    );
    assert_eq!(admitted(Pattern::Method("*.close".into())), close());
    assert_eq!(admitted(Pattern::Route("POST /docs/*".into())), close());
    // No method: the path alone.
    assert_eq!(
        admitted(Pattern::Route("/docs/:id".into())),
        ["DocsController.peek"]
    );
    assert_eq!(
        admitted(Pattern::Trigger(TriggerKind::Cron)),
        ["ReportJob.run"]
    );
    assert!(admitted(Pattern::Trigger(TriggerKind::Message)).is_empty());
    // Exclude wins over include.
    let scope = Scope {
        include: vec![Pattern::Class("DocsController".into())],
        exclude: vec![Pattern::Method("DocsController.peek".into())],
    };
    let ids: Vec<&str> = ir
        .processes
        .iter()
        .filter(|p| scope.admits(p))
        .map(|p| p.id.as_str())
        .collect();
    assert_eq!(ids, ["DocsController.close"]);
}

/// No scope and an empty one give the same slices, with nothing excluded
/// and no scope in the report; a scope that admits every entry point keeps
/// every process the unscoped slice keeps.
#[test]
fn no_scope_or_an_empty_one_changes_nothing() {
    let cases = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/cases");
    let mut names: Vec<PathBuf> = fs::read_dir(&cases)
        .expect("the corpus")
        .map(|e| e.expect("an entry").path())
        .collect();
    names.sort();
    let all = Scope {
        include: vec![
            Pattern::Trigger(TriggerKind::Http),
            Pattern::Trigger(TriggerKind::Message),
            Pattern::Trigger(TriggerKind::Cron),
            Pattern::Trigger(TriggerKind::Exported),
        ],
        exclude: vec![],
    };
    let empty: Scope = toml::from_str("include = []\nexclude = []").expect("a scope");
    assert_eq!(empty, Scope::default());
    for dir in names {
        for variant in ["buggy", "fixed"] {
            let ir = ir_of(&dir.join(variant));
            let slices = |scope: &Scope| {
                check::slices_with(
                    &ir,
                    check::DEFAULT_INSTANCES,
                    check::DEFAULT_VALUES,
                    check::DEFAULT_ROWS,
                    check::DEFAULT_SYMMETRY,
                    scope,
                )
            };
            let plain = check::slices(&ir, check::DEFAULT_INSTANCES, check::DEFAULT_VALUES);
            assert_eq!(slices(&empty), plain, "{}", dir.display());
            assert!(plain.iter().all(|s| s.excluded().is_none()));
            let everything = slices(&all);
            assert_eq!(everything.len(), plain.len());
            for (a, b) in everything.iter().zip(&plain) {
                assert_eq!(a.ir(), b.ir(), "{} {}", dir.display(), a.key());
                assert_eq!(a.excluded(), Some(&[][..]));
            }
        }
    }
}

/// The excluded list is read off each process's statements, with no model
/// of the processes out of scope (#116): it may list more than a model
/// would keep, never fewer. On every corpus IR, with one entry point in
/// scope and with one left out, every process out of scope that the
/// unscoped slice keeps is listed.
#[test]
fn the_excluded_list_names_every_process_out_of_scope_the_whole_slice_keeps() {
    let cases = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/cases");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&cases)
        .expect("the corpus")
        .map(|e| e.expect("an entry").path())
        .collect();
    dirs.sort();
    let mut listed = 0;
    for dir in dirs {
        for variant in ["buggy", "fixed"] {
            let ir = ir_of(&dir.join(variant));
            let whole = check::slices(&ir, check::DEFAULT_INSTANCES, check::DEFAULT_VALUES);
            for p in &ir.processes {
                let only = Pattern::Method(p.id.clone());
                for scope in [
                    Scope {
                        include: vec![only.clone()],
                        exclude: vec![],
                    },
                    Scope {
                        include: vec![],
                        exclude: vec![only],
                    },
                ] {
                    if scope.validate(&ir).is_err() {
                        continue;
                    }
                    let scoped = check::slices_with(
                        &ir,
                        check::DEFAULT_INSTANCES,
                        check::DEFAULT_VALUES,
                        check::DEFAULT_ROWS,
                        check::DEFAULT_SYMMETRY,
                        &scope,
                    );
                    assert_eq!(scoped.len(), whole.len());
                    for (s, w) in scoped.iter().zip(&whole) {
                        let excluded = s.excluded().expect("a scope");
                        for q in w.processes().iter().filter(|q| !scope.admits(q)) {
                            assert!(
                                excluded.iter().any(|x| x.process == q.id),
                                "{} {variant} {}: {} is out of scope and kept, not listed",
                                dir.display(),
                                s.key(),
                                q.id
                            );
                            listed += 1;
                        }
                    }
                }
            }
        }
    }
    assert!(
        listed > 100,
        "only {listed} processes listed: the corpus changed?"
    );
}

/// `ir` with `process` (JSON) added, out of a scope of `keep` alone: the
/// unscoped slice keeps it, and the scoped slice lists it.
fn assert_listed(ir: Ir, keep: &str, process: Value) {
    let mut value = serde_json::to_value(&ir).expect("JSON");
    let id = process["id"].as_str().expect("an id").to_owned();
    value["processes"]
        .as_array_mut()
        .expect("processes")
        .push(process);
    let ir: Ir = serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"));
    let scope = Scope {
        include: vec![Pattern::Method(keep.into())],
        exclude: vec![],
    };
    scope.validate(&ir).expect("a valid scope");
    let whole = check::slices(&ir, check::DEFAULT_INSTANCES, check::DEFAULT_VALUES);
    let scoped = check::slices_with(
        &ir,
        check::DEFAULT_INSTANCES,
        check::DEFAULT_VALUES,
        check::DEFAULT_ROWS,
        check::DEFAULT_SYMMETRY,
        &scope,
    );
    let mut kept = 0;
    for (s, w) in scoped.iter().zip(&whole) {
        if w.processes().iter().any(|p| p.id == id) {
            kept += 1;
            let excluded = s.excluded().expect("a scope");
            assert!(
                excluded.iter().any(|x| x.process == id),
                "{}: {id} is kept unscoped, not listed: {excluded:?}",
                s.key()
            );
        }
    }
    assert!(
        kept > 0,
        "no unscoped slice keeps {id}: the test proves nothing"
    );
}

/// An entry point whose only statement is a lock on a constant key may
/// block those who write the row: the model keeps it, so it is listed.
#[test]
fn an_excluded_lock_on_a_constant_key_is_listed() {
    assert_listed(
        docs(),
        "DocsController.close",
        json!({
            "id": "MaintenanceJob.run", "trigger": {"kind": "cron", "schedule": "0 * * * *"},
            "at": at(9), "body": [
                {"op": "transaction", "isolation": "read_committed", "at": at(10), "body": [
                    {"op": "lock", "kind": "key", "key": {"fn": "hashtext", "parts": ["maintenance"]},
                     "at": at(11)}
                ]}
            ],
        }),
    );
}

/// The same lock inside a block (a labeled block or a `try`, IR v15) is
/// listed too: nested statements are read wherever they are.
#[test]
fn an_excluded_lock_inside_a_block_is_listed() {
    assert_listed(
        docs(),
        "DocsController.close",
        json!({
            "id": "MaintenanceJob.run", "trigger": {"kind": "cron", "schedule": "0 * * * *"},
            "at": at(9), "body": [
                {"op": "block", "label": 1, "at": at(9), "body": [
                    {"op": "transaction", "isolation": "read_committed", "at": at(10), "body": [
                        {"op": "lock", "kind": "key",
                         "key": {"fn": "hashtext", "parts": ["maintenance"]}, "at": at(11)}
                    ]}
                ]}
            ],
        }),
    );
}

/// An entry point whose only look at a queue is the filter of a write of
/// a job (`queue: { status: ACTIVE }`) reads the queue: it is listed.
#[test]
fn an_excluded_write_whose_filter_reads_the_row_is_listed() {
    assert_listed(
        ir_of(&case("33-job-queue-paused", "fixed")),
        "JobsController.pause",
        json!({
            "id": "JobsController.retry", "trigger": {"kind": "http", "route": "POST /jobs/:id/retry"},
            "at": at(9), "body": [
                {"op": "write", "entity": "Job", "row": {"id": "jobId"}, "where": {"in": ["PENDING"]},
                 "to": "RUNNING", "on_no_match": "noop", "bind": "retried", "at": at(10),
                 "related": [{"entity": "Queue", "fk": "queueId", "row": {"id": "queueId"},
                              "where": {"in": ["ACTIVE"]}}]}
            ],
        }),
    );
}

/// A second consumer of an outbox whose only statement marks its message
/// in a table of its own is listed.
#[test]
fn an_excluded_consumer_that_only_marks_its_message_is_listed() {
    assert_listed(
        ir_of(&case("37-order-outbox-ship", "fixed")),
        "OrdersController.cancel",
        json!({
            "id": "AuditConsumer.onOrderPaid",
            "trigger": {"kind": "message", "transport": "kafka", "channel": "order.paid"},
            "at": at(9),
            "delivery": {"entity": "OutboxMessage", "param": "message", "filter": {"topic": "order.paid"},
                         "at": at(9)},
            "body": [
                {"op": "claim", "entity": "ProcessedMessage", "key": {"messageId": "message.id"},
                 "bind": "marked", "at": at(10)}
            ],
        }),
    );
}

/// An entry point that only makes the call a promise counts is listed.
#[test]
fn an_excluded_counted_call_is_listed() {
    assert_listed(
        ir_of(&case("38-job-paid-call", "fixed")),
        "JobsController.enqueue",
        json!({
            "id": "JobsController.retry", "trigger": {"kind": "http", "route": "POST /jobs/:id/retry"},
            "at": at(9), "body": [
                {"op": "call", "target": "GeocoderClient.geocode",
                 "args": {"jobId": "id", "attempt": "attempt"}, "at": at(10)}
            ],
        }),
    );
}

/// An entry point that only writes outbox rows a promise counts through
/// its consumer is listed, with the consumer out of scope too.
#[test]
fn an_excluded_outbox_writer_is_listed() {
    assert_listed(
        ir_of(&case("37-order-outbox-ship", "fixed")),
        "OrdersController.cancel",
        json!({
            "id": "OutboxController.replay", "trigger": {"kind": "http", "route": "POST /outbox/:id"},
            "at": at(9), "body": [
                {"op": "create", "entity": "OutboxMessage", "status": {"default": true},
                 "set": {"orderId": "id"}, "tags": {"topic": "order.paid"}, "at": at(10)}
            ],
        }),
    );
}

fn check_json(dir: &Path, code: i32) -> Value {
    let out = Command::new(BIN)
        .arg("check")
        .arg(dir)
        .args(["--format", "json"])
        .output()
        .expect("the binary runs");
    assert_eq!(
        out.status.code(),
        Some(code),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut json: Value = serde_json::from_slice(&out.stdout).expect("JSON");
    for e in json["entities"].as_array_mut().into_iter().flatten() {
        e["seconds"] = Value::Null;
    }
    json
}

/// On the CLI: case 52 without its `[scope]` fails on the back office; an
/// empty `[scope]` is the same check as none; a pattern that matches no
/// entry point is an error, never a scope of nothing.
#[test]
fn the_cli_reads_the_scope_from_anabasis_toml() {
    common::require_everystate();
    let tmp = TempDir::new("scope-cli");
    let app = tmp.0.join("app");
    common::copy_project(&case("52-payment-admin-scope", "fixed"), &app);
    let config = app.join("anabasis.toml");
    let text = fs::read_to_string(&config).expect("anabasis.toml");
    let base = &text[..text.find("[scope]").expect("a [scope]")];

    let scoped = check_json(&app, 0);
    assert_eq!(
        scoped["entities"][0]["scope"]["excluded"][0]["process"],
        "AdminPaymentsController.overrideStatus"
    );

    fs::write(&config, base).expect("write");
    let none = check_json(&app, 1);
    assert!(none["entities"][0].get("scope").is_none(), "{none}");
    fs::write(&config, format!("{base}[scope]\n")).expect("write");
    assert_eq!(check_json(&app, 1), none);

    fs::write(
        &config,
        format!("{base}[scope]\ninclude = [{{ route = \"POST /webhook/*\" }}]\n"),
    )
    .expect("write");
    let out = Command::new(BIN)
        .arg("check")
        .arg(&app)
        .output()
        .expect("the binary runs");
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("route = \"POST /webhook/*\" } matches no"),
        "{err}"
    );
}

/// A consumer an outbox feeds, kept while every entry point that writes
/// its outbox is left out, would never run: an error, not a pass on no run.
#[test]
fn a_scope_that_starves_an_outbox_consumer_is_an_error() {
    let ir = ir_of(&case("37-order-outbox-ship", "fixed"));
    let starved = Scope {
        include: vec![Pattern::Class("OrderPaidConsumer".into())],
        exclude: vec![],
    };
    let err = starved.validate(&ir).expect_err("an error");
    assert!(err.contains("OrderPaidConsumer.onOrderPaid"), "{err}");
    // Every creator of its outbox in scope: fine.
    let fed = Scope {
        include: vec![],
        exclude: vec![Pattern::Method("OrdersController.cancel".into())],
    };
    assert_eq!(fed.validate(&ir), Ok(()));
    // Round 2: a producer that writes the outbox with code anabasis cannot
    // follow (raw SQL, a havoc) counts as one too.
    let mut ir = ir;
    let raw: anabasis::ir::Process = serde_json::from_value(json!({
        "id": "OutboxRepairJob.run", "trigger": {"kind": "cron", "schedule": "*/5 * * * *"},
        "at": "src/repair.ts:1:1",
        "body": [{"op": "havoc", "entity": "OutboxMessage", "at": "src/repair.ts:3:5"}],
    }))
    .expect("a process");
    ir.processes.push(raw);
    let err = Scope {
        include: vec![],
        exclude: vec![Pattern::Class("OutboxRepairJob".into())],
    }
    .validate(&ir)
    .expect_err("an error");
    assert!(err.contains("OutboxRepairJob.run"), "{err}");
}

/// A scope with no entry point in it is an error, even when each pattern
/// matches some: every promise would hold on nothing.
#[test]
fn a_scope_with_nothing_in_it_is_an_error() {
    let scope = Scope {
        include: vec![Pattern::Class("DocsController".into())],
        exclude: vec![Pattern::Trigger(TriggerKind::Http)],
    };
    let err = scope.validate(&docs()).expect_err("an error");
    assert!(err.contains("no entry point in scope"), "{err}");
}

/// With no scope, nothing about the scope is checked: an outbox consumer
/// whose outbox no create writes is the base's check, not an error.
#[test]
fn no_scope_validates_nothing() {
    let mut ir = ir_of(&case("37-order-outbox-ship", "fixed"));
    ir.processes.retain(|p| p.id != "OrdersController.markPaid");
    assert_eq!(Scope::default().validate(&ir), Ok(()));
}

/// `Doc` with `ref`, empty until `send` sets it; `reopen` finds the row by
/// `ref` and takes DONE back to OPEN, `close` by id takes it to DONE. With
/// `send` out of scope, a lookup by `ref` must still find the row: else
/// `reopen` never runs and terminal-is-final would hold on no run of it.
#[test]
fn a_lookup_whose_setters_are_out_of_scope_still_runs() {
    let value = json!({
        "ir": 17,
        "entities": [{
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN", "terminal": ["DONE"], "generated": ["id"], "set_later": ["ref"],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
        }],
        "processes": [
            {"id": "DocsController.create", "trigger": {"kind": "http", "route": "POST /docs"},
             "at": at(1), "body": [
                {"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)}
             ]},
            {"id": "DocsController.send", "trigger": {"kind": "http", "route": "POST /docs/:id/send"},
             "at": at(3), "body": [
                {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                 "on_no_match": "noop", "sets": ["ref"], "at": at(4)}
             ]},
            {"id": "DocsController.close", "trigger": {"kind": "http", "route": "POST /docs/:id/close"},
             "at": at(5), "body": [
                {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
                 "to": "DONE", "on_no_match": "noop", "at": at(6)}
             ]},
            {"id": "HookController.reopen", "trigger": {"kind": "http", "route": "POST /hook"},
             "at": at(7), "body": [
                {"op": "write", "entity": "Doc", "row": {"ref": "body.ref"}, "where": "any",
                 "to": "OPEN", "on_no_match": "noop", "at": at(8)}
             ]},
        ],
        "transition_tables": [],
        "uncovered": [],
    });
    let mut ir: Ir = serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"));
    let scope = Scope {
        include: vec![],
        exclude: vec![Pattern::Method("DocsController.send".into())],
    };
    for rotates in [false, true] {
        // Round 2: `reopen` may also set `ref` itself (it rotates it), a
        // setter in scope that needs the field to find the row.
        if rotates {
            let body = serde_json::to_value(&ir.processes[3].body).expect("JSON");
            let mut body = body;
            body[0]["sets"] = json!(["ref"]);
            ir.processes[3].body = serde_json::from_value(body).expect("a body");
        }
        assert_eq!(
            run(&ir, Scope::default()).verdict(Promise::TerminalIsFinal),
            Verdict::Violated
        );
        let report = run(&ir, scope.clone());
        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "rotates {rotates}: {}",
            check::report::render(&report)
        );
        assert!(
            report.notes.iter().any(|n| n.contains("lookups by ref")),
            "{:?}",
            report.notes
        );
    }
}
