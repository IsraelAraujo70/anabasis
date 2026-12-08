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
    self, Checker, Finding, Options, Pattern, Promise, Report, Scope, TriggerKind, Verdict,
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
            entity_scopes: Default::default(),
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

/// Builds a `Doc` IR with `set_later` fields and custom processes.
fn set_later_doc(states: &[&str], default: &str, set_later: &[&str], processes: Value) -> Ir {
    let states: Vec<Value> = states
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"name": s, "at": format!("prisma/schema.prisma:{}:3", i + 2)}))
        .collect();
    let value = json!({
        "ir": 17,
        "entities": [{
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:1:3"},
            "default": default,
            "terminal": ["DONE"],
            "generated": ["id"],
            "set_later": set_later,
            "states": states,
        }],
        "processes": processes,
        "transition_tables": [],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn exclude_method(method: &str) -> Scope {
    Scope {
        include: vec![],
        exclude: vec![Pattern::Method(method.into())],
    }
}

/// Under a declared scope, an out-of-scope status writer that does not touch
/// `ref` no longer strips `ref` from `set_later` when an in-scope write sets
/// `ref` cleanly without needing any `set_later` field (#107).
#[test]
fn set_later_is_kept_when_an_in_scope_setter_needs_no_set_later_field() {
    let base_processes = |submit_body: Value| {
        json!([
            {"id": "DocsController.create", "trigger": {"kind": "http", "route": "POST /docs"},
             "at": at(1), "body": [
                {"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)}
             ]},
            {"id": "DocsController.submit", "trigger": {"kind": "http", "route": "POST /docs/:id/submit"},
             "at": at(10), "body": submit_body},
            {"id": "HookController.settle", "trigger": {"kind": "http", "route": "POST /hook"},
             "at": at(20), "body": [
                {"op": "write", "entity": "Doc", "row": {"ref": "event.ref"},
                 "where": {"in": ["NEW", "OPEN"]}, "to": "DONE", "on_no_match": "noop", "at": at(21)}
             ]},
            {"id": "AdminController.overrideStatus", "trigger": {"kind": "http", "route": "PATCH /admin/docs/:id"},
             "at": at(30), "body": [
                {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                 "to": "OPEN", "on_no_match": "noop", "at": at(31)}
             ]},
        ])
    };
    let claim = json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                       "where": {"in": ["NEW"]}, "to": "OPEN", "on_no_match": "throw", "at": at(11)});
    let set_ref = json!({"op": "write", "entity": "Doc", "row": {"id": "id"},
                         "where": "any", "to": "OPEN", "sets": ["ref"],
                         "on_no_match": "noop", "at": at(12)});

    // Plain setter, inside a transaction, on a clean branch of an if, and
    // inside a loop: each sets `ref` on a reachable zero-dependency path.
    let shapes = [
        ("direct", json!([claim, set_ref])),
        (
            "transaction",
            json!([{
                "op": "transaction", "isolation": "read_committed", "at": at(10),
                "body": [claim, set_ref]
            }]),
        ),
        (
            "clean_else_branch",
            json!([
                claim,
                {"op": "if", "cond": "opaque", "at": at(12),
                 "then": [
                    {"op": "read", "entity": "Doc", "row": {"ref": "body.ref"},
                     "where": "any", "bind": "d", "on_no_match": "throw", "at": at(13)}
                 ],
                 "else": [set_ref]}
            ]),
        ),
        (
            "case_21_claim_and_if_not_matched_throw",
            json!([
                {"op": "write", "entity": "Doc", "row": {"id": "id"},
                 "where": {"in": ["NEW"]}, "to": "OPEN", "on_no_match": "noop",
                 "bind": "claimed", "at": at(11)},
                {"op": "if", "cond": {"not": {"matched": "claimed"}}, "at": at(12),
                 "then": [{"op": "throw", "at": at(13)}]},
                set_ref
            ]),
        ),
        (
            "clean_leave_block",
            json!([
                claim,
                {"op": "block", "label": 1, "at": at(12), "body": [
                    {"op": "if", "cond": "opaque", "at": at(13),
                     "then": [{"op": "leave", "label": 1, "at": at(14)}]},
                    {"op": "read", "entity": "Doc", "row": {"ref": "body.ref"},
                     "where": "any", "bind": "d", "on_no_match": "throw", "at": at(15)}
                ]},
                set_ref
            ]),
        ),
    ];

    let scope = exclude_method("AdminController.overrideStatus");
    for (label, body) in shapes {
        let ir = set_later_doc(
            &["NEW", "OPEN", "DONE"],
            "NEW",
            &["ref"],
            base_processes(body),
        );
        // Unscoped: admin overrides DONE -> OPEN.
        assert_eq!(
            run(&ir, Scope::default()).verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "{label}: unscoped should fail on admin"
        );
        // Scoped: admin is out of scope, `ref` stays `set_later`, so `settle`
        // cannot overtake `submit`'s late write and TerminalIsFinal holds.
        let report = run(&ir, scope.clone());
        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Holds,
            "{label}: {}",
            check::report::render(&report)
        );
        assert!(
            !report.notes.iter().any(|n| n.contains("lookups by ref")),
            "{label}: unexpected note {:?}",
            report.notes
        );
        let slices = check::slices_with(
            &ir,
            check::DEFAULT_INSTANCES,
            check::DEFAULT_VALUES,
            check::DEFAULT_ROWS,
            check::DEFAULT_SYMMETRY,
            &scope,
        );
        assert_eq!(slices[0].entity().set_later, vec!["ref"], "{label}");
    }
}

/// Even when an in-scope write sets `ref` cleanly, if an out-of-scope process
/// can also set `ref` (via `write` `sets` or `havoc`), `ref` must be dropped:
/// the out-of-scope setter could populate `ref` in a state where the in-scope
/// setter cannot run, and keeping `ref` would hide the bug.
#[test]
fn set_later_is_dropped_when_an_out_of_scope_entry_point_can_set_it() {
    let make_ir = |excluded_body: Value| {
        set_later_doc(
            &["NEW", "OPEN", "DONE"],
            "NEW",
            &["ref"],
            json!([
                {"id": "DocsController.create", "trigger": {"kind": "http", "route": "POST /docs"},
                 "at": at(1), "body": [
                    {"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)}
                 ]},
                {"id": "DocsController.close", "trigger": {"kind": "http", "route": "POST /docs/:id/close"},
                 "at": at(3), "body": [
                    {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["NEW"]},
                     "to": "DONE", "on_no_match": "noop", "at": at(4)}
                 ]},
                // Grounded in-scope setter, but transitions NEW -> OPEN so `close`
                // cannot follow it.
                {"id": "DocsController.sendV2", "trigger": {"kind": "http", "route": "POST /docs/:id/send-v2"},
                 "at": at(5), "body": [
                    {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["NEW"]},
                     "to": "OPEN", "sets": ["ref"], "on_no_match": "noop", "at": at(6)}
                 ]},
                {"id": "LegacyController.sendV1", "trigger": {"kind": "http", "route": "POST /legacy/send"},
                 "at": at(7), "body": excluded_body},
                {"id": "HookController.reopen", "trigger": {"kind": "http", "route": "POST /hook"},
                 "at": at(9), "body": [
                    {"op": "write", "entity": "Doc", "row": {"ref": "body.ref"},
                     "where": {"in": ["DONE"]}, "to": "OPEN", "on_no_match": "noop", "at": at(10)}
                 ]},
            ]),
        )
    };
    let scope = exclude_method("LegacyController.sendV1");

    for (label, body) in [
        (
            "out_of_scope_write_sets_ref",
            json!([{"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["NEW"]},
                    "sets": ["ref"], "on_no_match": "noop", "at": at(8)}]),
        ),
        (
            "out_of_scope_full_havoc",
            json!([{"op": "havoc", "entity": "Doc", "at": at(8)}]),
        ),
        (
            "out_of_scope_summary_touching_ref",
            json!([{"op": "havoc", "entity": "Doc", "fields": ["ref"], "at": at(8)}]),
        ),
    ] {
        let ir = make_ir(body);
        let report = run(&ir, scope.clone());
        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "{label}: {}",
            check::report::render(&report)
        );
        assert!(
            report.notes.iter().any(|n| n.contains("lookups by ref")),
            "{label}: {:?}",
            report.notes
        );
    }

    // Contrast: an out-of-scope write summary touching only an unrelated field
    // cannot set `ref`, so `ref` stays `set_later`.
    let ir_unrelated = make_ir(json!([
        {"op": "havoc", "entity": "Doc", "fields": ["notes"], "at": at(8)}
    ]));
    let slices = check::slices_with(
        &ir_unrelated,
        check::DEFAULT_INSTANCES,
        check::DEFAULT_VALUES,
        check::DEFAULT_ROWS,
        check::DEFAULT_SYMMETRY,
        &scope,
    );
    assert_eq!(slices[0].entity().set_later, vec!["ref"]);
}

/// Direct self-circular (`ref` needs `ref`) and mutually-circular (`a` needs
/// `b`, `b` needs `a`) setters in scope cannot bootstrap `set_later`: the
/// fields must be dropped even when the excluded writer does not set them.
#[test]
fn set_later_is_dropped_for_self_circular_and_mutually_circular_setters() {
    let scope = exclude_method("AdminController.overrideStatus");
    let admin = json!({
        "id": "AdminController.overrideStatus",
        "trigger": {"kind": "http", "route": "PATCH /admin/docs/:id"},
        "at": at(30),
        "body": [
            {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
             "to": "OPEN", "on_no_match": "noop", "at": at(31)}
        ]
    });
    let create = json!({
        "id": "DocsController.create",
        "trigger": {"kind": "http", "route": "POST /docs"},
        "at": at(1),
        "body": [{"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)}]
    });
    let close = json!({
        "id": "DocsController.close",
        "trigger": {"kind": "http", "route": "POST /docs/:id/close"},
        "at": at(3),
        "body": [
            {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
             "to": "DONE", "on_no_match": "noop", "at": at(4)}
        ]
    });

    // Self-circular: `rotate` sets `ref` by looking up `ref`.
    let self_ir = set_later_doc(
        &["OPEN", "DONE"],
        "OPEN",
        &["ref"],
        json!([
            create,
            close,
            admin,
            {"id": "HookController.rotate", "trigger": {"kind": "http", "route": "POST /hook"},
             "at": at(10), "body": [
                {"op": "write", "entity": "Doc", "row": {"ref": "body.ref"},
                 "where": "any", "to": "OPEN", "sets": ["ref"], "on_no_match": "noop", "at": at(11)}
             ]}
        ]),
    );
    let self_report = run(&self_ir, scope.clone());
    assert_eq!(
        self_report.verdict(Promise::TerminalIsFinal),
        Verdict::Violated,
        "{}",
        check::report::render(&self_report)
    );
    assert!(
        self_report
            .notes
            .iter()
            .any(|n| n.contains("lookups by ref")),
        "{:?}",
        self_report.notes
    );

    // Mutually-circular: `setA` needs `b`, `setB` needs `a`.
    let mutual_ir = set_later_doc(
        &["OPEN", "DONE"],
        "OPEN",
        &["a", "b"],
        json!([
            create,
            close,
            admin,
            {"id": "HookController.setA", "trigger": {"kind": "http", "route": "POST /hook/a"},
             "at": at(10), "body": [
                {"op": "write", "entity": "Doc", "row": {"b": "body.b"},
                 "where": "any", "sets": ["a"], "on_no_match": "noop", "at": at(11)}
             ]},
            {"id": "HookController.setB", "trigger": {"kind": "http", "route": "POST /hook/b"},
             "at": at(12), "body": [
                {"op": "write", "entity": "Doc", "row": {"a": "body.a"},
                 "where": "any", "to": "OPEN", "sets": ["b"], "on_no_match": "noop", "at": at(13)}
             ]}
        ]),
    );
    let mutual_report = run(&mutual_ir, scope);
    assert_eq!(
        mutual_report.verdict(Promise::TerminalIsFinal),
        Verdict::Violated,
        "{}",
        check::report::render(&mutual_report)
    );
    assert!(
        mutual_report
            .notes
            .iter()
            .any(|n| n.contains("lookups by a, b")),
        "{:?}",
        mutual_report.notes
    );
}

/// When the only in-scope setter runs after a lookup/lock/branch needing a
/// `set_later` field, resolves its row through a `set_later` read, depends on
/// another `set_later` field (even one that has a grounded setter), or sits on
/// an unreachable path, the field is dropped from `set_later`.
#[test]
fn set_later_is_dropped_when_in_scope_setter_depends_on_a_set_later_lookup() {
    let scope = exclude_method("AdminController.overrideStatus");
    let make_ir = |set_later: &[&str], extra_processes: Vec<Value>, setter_body: Value| {
        let mut procs = vec![
            json!({"id": "DocsController.create", "trigger": {"kind": "http", "route": "POST /docs"},
            "at": at(1), "body": [
               {"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)}
            ]}),
            json!({"id": "DocsController.close", "trigger": {"kind": "http", "route": "POST /docs/:id/close"},
            "at": at(3), "body": [
               {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
                "to": "DONE", "on_no_match": "noop", "at": at(4)}
            ]}),
            json!({"id": "AdminController.overrideStatus", "trigger": {"kind": "http", "route": "PATCH /admin/docs/:id"},
            "at": at(5), "body": [
               {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                "to": "OPEN", "on_no_match": "noop", "at": at(6)}
            ]}),
            json!({"id": "DocsController.setter", "trigger": {"kind": "http", "route": "POST /docs/:id/set"},
                   "at": at(10), "body": setter_body}),
            json!({"id": "HookController.reopen", "trigger": {"kind": "http", "route": "POST /hook"},
            "at": at(20), "body": [
               {"op": "write", "entity": "Doc", "row": {"ref": "body.ref"},
                "where": {"in": ["DONE"]}, "to": "OPEN", "on_no_match": "noop", "at": at(21)}
            ]}),
        ];
        procs.extend(extra_processes);
        set_later_doc(&["OPEN", "DONE"], "OPEN", set_later, Value::Array(procs))
    };

    let write_by_id = json!({
        "op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
        "sets": ["ref"], "on_no_match": "noop", "at": at(15)
    });

    let cases: Vec<(&str, &[&str], Vec<Value>, Value)> = vec![
        (
            "after_throwing_read_by_ref",
            &["ref"],
            vec![],
            json!([
                {"op": "read", "entity": "Doc", "row": {"ref": "body.ref"}, "where": "any",
                 "bind": "d", "on_no_match": "throw", "at": at(11)},
                write_by_id
            ]),
        ),
        (
            "row_through_read_bind_by_ref",
            &["ref"],
            vec![],
            json!([
                {"op": "read", "entity": "Doc", "row": {"ref": "body.ref"}, "where": "any",
                 "bind": "d", "on_no_match": "noop", "at": at(11)},
                {"op": "write", "entity": "Doc", "row": {"id": "d.id"}, "where": "any",
                 "sets": ["ref"], "on_no_match": "noop", "at": at(12)}
            ]),
        ),
        (
            "guarded_by_tainted_bind_from_branch",
            &["ref"],
            vec![],
            json!([
                {"op": "if", "cond": "opaque", "at": at(11), "then": [
                    {"op": "read", "entity": "Doc", "row": {"ref": "body.ref"}, "where": "any",
                     "bind": "d", "on_no_match": "noop", "at": at(12)}
                ]},
                {"op": "if", "cond": {"matched": "d"}, "at": at(13), "then": [write_by_id]}
            ]),
        ),
        (
            "after_row_lock_by_ref_in_tx",
            &["ref"],
            vec![],
            json!([{
                "op": "transaction", "isolation": "read_committed", "at": at(11), "body": [
                    {"op": "lock", "kind": "row", "entity": "Doc", "row": {"ref": "body.ref"},
                     "throws": true, "at": at(12)},
                    write_by_id
                ]
            }]),
        ),
        (
            "after_read_by_ref_in_loop",
            &["ref"],
            vec![],
            json!([{
                "op": "for_each", "bind": "item", "at": at(11), "body": [
                    {"op": "read", "entity": "Doc", "row": {"ref": "item.ref"}, "where": "any",
                     "bind": "d", "on_no_match": "throw", "at": at(12)},
                    write_by_id
                ]
            }]),
        ),
        (
            "only_leave_path_of_block_is_tainted",
            &["ref"],
            vec![],
            json!([
                {"op": "block", "label": 1, "at": at(11), "body": [
                    {"op": "if", "cond": "opaque", "at": at(12), "then": [
                        {"op": "read", "entity": "Doc", "row": {"ref": "body.ref"}, "where": "any",
                         "bind": "d", "on_no_match": "throw", "at": at(13)},
                        {"op": "leave", "label": 1, "at": at(14)}
                    ]},
                    {"op": "throw", "at": at(15)}
                ]},
                write_by_id
            ]),
        ),
        (
            "depends_on_another_ungrounded_set_later_field",
            &["other", "ref"],
            vec![],
            json!([
                {"op": "read", "entity": "Doc", "row": {"other": "body.other"}, "where": "any",
                 "bind": "d", "on_no_match": "throw", "at": at(11)},
                write_by_id
            ]),
        ),
        (
            "chained_through_another_grounded_set_later_field",
            &["other", "ref"],
            vec![json!({
                "id": "DocsController.setOther",
                "trigger": {"kind": "http", "route": "POST /docs/:id/other"},
                "at": at(30),
                "body": [
                    {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                     "sets": ["other"], "on_no_match": "noop", "at": at(31)}
                ]
            })],
            json!([
                {"op": "write", "entity": "Doc", "row": {"other": "body.other"}, "where": "any",
                 "sets": ["ref"], "on_no_match": "noop", "at": at(11)}
            ]),
        ),
        (
            "dead_after_unconditional_throw",
            &["ref"],
            vec![],
            json!([
                {"op": "throw", "at": at(11)},
                write_by_id
            ]),
        ),
        (
            "unsatisfiable_empty_where_filter",
            &["ref"],
            vec![],
            json!([{
                "op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": []},
                "sets": ["ref"], "on_no_match": "noop", "at": at(11)
            }]),
        ),
    ];

    for (label, set_later, extra, body) in cases {
        let ir = make_ir(set_later, extra, body);
        let report = run(&ir, scope.clone());
        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "{label}: {}",
            check::report::render(&report)
        );
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("lookups by") && n.contains("ref")),
            "{label}: {:?}",
            report.notes
        );
    }
}

/// On one entity with two `set_later` fields (`ref` and `extId`), a grounded
/// in-scope setter keeps `ref` while an out-of-scope or circular setter drops
/// `extId`, and the report note names only `extId`.
#[test]
fn mixed_set_later_fields_keep_grounded_and_drop_ungrounded() {
    let scope = exclude_method("AdminController.overrideStatus");
    for circular in [false, true] {
        let mut procs = vec![
            json!({"id": "DocsController.create", "trigger": {"kind": "http", "route": "POST /docs"},
            "at": at(1), "body": [
               {"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)}
            ]}),
            json!({"id": "DocsController.submit", "trigger": {"kind": "http", "route": "POST /docs/:id/submit"},
            "at": at(10), "body": [
               {"op": "write", "entity": "Doc", "row": {"id": "id"},
                "where": {"in": ["NEW"]}, "to": "OPEN", "on_no_match": "throw", "at": at(11)},
               {"op": "write", "entity": "Doc", "row": {"id": "id"},
                "where": "any", "to": "OPEN", "sets": ["ref"], "on_no_match": "noop", "at": at(12)}
            ]}),
            json!({"id": "HookController.settleByRef", "trigger": {"kind": "http", "route": "POST /hook/ref"},
            "at": at(20), "body": [
               {"op": "write", "entity": "Doc", "row": {"ref": "event.ref"},
                "where": {"in": ["NEW", "OPEN"]}, "to": "DONE", "on_no_match": "noop", "at": at(21)}
            ]}),
            json!({"id": "AdminController.overrideStatus", "trigger": {"kind": "http", "route": "PATCH /admin/docs/:id"},
            "at": at(30), "body": [
               {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                "to": "OPEN", "sets": if circular { json!([]) } else { json!(["extId"]) },
                "on_no_match": "noop", "at": at(31)}
            ]}),
        ];
        if circular {
            procs.push(json!({
                "id": "HookController.rotateExt",
                "trigger": {"kind": "http", "route": "POST /hook/ext"},
                "at": at(40),
                "body": [
                    {"op": "write", "entity": "Doc", "row": {"extId": "event.extId"},
                     "where": {"in": ["DONE"]}, "to": "OPEN", "sets": ["extId"],
                     "on_no_match": "noop", "at": at(41)}
                ]
            }));
        } else {
            procs.push(json!({
                "id": "HookController.reopenByExt",
                "trigger": {"kind": "http", "route": "POST /hook/ext"},
                "at": at(40),
                "body": [
                    {"op": "write", "entity": "Doc", "row": {"extId": "event.extId"},
                     "where": {"in": ["DONE"]}, "to": "OPEN", "on_no_match": "noop", "at": at(41)}
                ]
            }));
        }

        let ir = set_later_doc(
            &["NEW", "OPEN", "DONE"],
            "NEW",
            &["ref", "extId"],
            Value::Array(procs),
        );
        let slices = check::slices_with(
            &ir,
            check::DEFAULT_INSTANCES,
            check::DEFAULT_VALUES,
            check::DEFAULT_ROWS,
            check::DEFAULT_SYMMETRY,
            &scope,
        );
        assert_eq!(
            slices[0].entity().set_later,
            vec!["ref"],
            "circular={circular}"
        );

        let report = run(&ir, scope.clone());
        // `extId` was dropped, so `HookController` finds `DONE` by `extId` and
        // violates TerminalIsFinal at line 41 — while `submit`'s late write at
        // line 12 does NOT violate because `ref` stayed `set_later`.
        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "circular={circular}"
        );
        let lines: Vec<u32> = report.entities[0]
            .promises
            .iter()
            .filter(|p| p.promise == Promise::TerminalIsFinal)
            .flat_map(|p| &p.findings)
            .filter_map(|f| match f {
                Finding::Write { at, .. } => Some(at.line),
                _ => None,
            })
            .collect();
        assert_eq!(lines, vec![41], "circular={circular}: {lines:?}");
        assert!(
            report
                .notes
                .iter()
                .any(|n| n.contains("lookups by extId") && !n.contains("ref")),
            "circular={circular}: {:?}",
            report.notes
        );
    }
}

/// Round 1 Finding 1: when the only in-scope setter requires a status that only
/// an excluded process reaches, keeping `set_later` would starve lookups by
/// `ref` in the scoped model. Dropping `ref` catches the violation.
#[test]
fn set_later_is_dropped_when_excluded_writer_is_needed_to_reach_setter_status() {
    let ir = set_later_doc(
        &["DRAFT", "SUBMITTED", "PAID", "DONE"],
        "DRAFT",
        &["ref"],
        json!([
            {"id": "DocsController.create", "trigger": {"kind": "http", "route": "POST /docs"},
             "at": at(1), "body": [
                {"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)}
             ]},
            {"id": "AdminController.approve", "trigger": {"kind": "http", "route": "POST /admin/approve"},
             "at": at(3), "body": [
                {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["DRAFT"]},
                 "to": "SUBMITTED", "on_no_match": "noop", "at": at(4)}
             ]},
            {"id": "ProviderController.register", "trigger": {"kind": "http", "route": "POST /provider/register"},
             "at": at(5), "body": [
                {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["SUBMITTED"]},
                 "to": "SUBMITTED", "sets": ["ref"], "on_no_match": "noop", "at": at(6)}
             ]},
            {"id": "DocsController.cancel", "trigger": {"kind": "http", "route": "POST /docs/:id/cancel"},
             "at": at(7), "body": [
                {"op": "write", "entity": "Doc", "row": {"id": "id"},
                 "where": {"in": ["DRAFT", "SUBMITTED"]}, "to": "DONE",
                 "on_no_match": "noop", "at": at(8)}
             ]},
            {"id": "WebhookController.onPaid", "trigger": {"kind": "http", "route": "POST /webhooks/paid"},
             "at": at(9), "body": [
                {"op": "write", "entity": "Doc", "row": {"ref": "body.ref"},
                 "where": "any", "to": "PAID", "on_no_match": "noop", "at": at(10)}
             ]},
        ]),
    );
    let scope = exclude_method("AdminController.approve");
    let report = run(&ir, scope);
    assert_eq!(
        report.verdict(Promise::TerminalIsFinal),
        Verdict::Violated,
        "{}",
        check::report::render(&report)
    );
    assert!(
        report.notes.iter().any(|n| n.contains("lookups by ref")),
        "{:?}",
        report.notes
    );
}

/// Round 1 Findings 2, 3, 4, 5, and 6: control-dependent `ReadMany` feeding
/// `ForEach`, `Ask` feeding `Outcome`, outbox-`delivery` setters, `related`/
/// `match`-guarded setters, and unsatisfiable or contradictory `Read`+`If`
/// guards all conservatively drop `set_later`.
#[test]
fn set_later_is_dropped_for_unverified_control_flow_guards_and_delivery() {
    let scope = exclude_method("AdminController.overrideStatus");
    let base_ir = |setter: Value, extra_entities: Vec<Value>, providers: Value| {
        let mut entities = vec![json!({
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN",
            "terminal": ["DONE"],
            "generated": ["id"],
            "set_later": ["ref"],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
        })];
        entities.extend(extra_entities);
        let value = json!({
            "ir": 17,
            "entities": entities,
            "processes": [
                {"id": "DocsController.create", "trigger": {"kind": "http", "route": "POST /docs"},
                 "at": at(1), "body": [
                    {"op": "create", "entity": "Doc", "status": {"default": true}, "at": at(2)}
                 ]},
                {"id": "DocsController.close", "trigger": {"kind": "http", "route": "POST /docs/:id/close"},
                 "at": at(3), "body": [
                    {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
                     "to": "DONE", "on_no_match": "noop", "at": at(4)}
                 ]},
                {"id": "AdminController.overrideStatus", "trigger": {"kind": "http", "route": "PATCH /admin/docs/:id"},
                 "at": at(5), "body": [
                    {"op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                     "to": "OPEN", "on_no_match": "noop", "at": at(6)}
                 ]},
                setter,
                {"id": "HookController.reopen", "trigger": {"kind": "http", "route": "POST /hook"},
                 "at": at(20), "body": [
                    {"op": "write", "entity": "Doc", "row": {"ref": "body.ref"},
                     "where": {"in": ["DONE"]}, "to": "OPEN", "on_no_match": "noop", "at": at(21)}
                 ]},
            ],
            "transition_tables": [],
            "providers": providers,
            "uncovered": [],
        });
        serde_json::from_value::<Ir>(value).unwrap_or_else(|e| panic!("not IR: {e}"))
    };

    let write_by_id = json!({
        "op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
        "sets": ["ref"], "on_no_match": "noop", "at": at(15)
    });

    let cases: Vec<(&str, Ir)> = vec![
        // Finding 2: ReadMany inside a tainted branch feeding ForEach.
        (
            "tainted_branch_read_many_foreach",
            base_ir(
                json!({
                    "id": "DocsController.batchSetRef",
                    "trigger": {"kind": "http", "route": "POST /docs/batch"},
                    "at": at(10),
                    "body": [
                        {"op": "if", "cond": "opaque", "at": at(11), "then": [
                            {"op": "read", "entity": "Doc", "row": {"ref": "body.ref"},
                             "where": "any", "bind": "r", "on_no_match": "throw", "at": at(12)},
                            {"op": "read_many", "entity": "Doc", "where": "any",
                             "bind": "docs", "at": at(13)}
                        ]},
                        {"op": "for_each", "source": "docs", "bind": "d", "at": at(14), "body": [
                            {"op": "write", "entity": "Doc", "row": {"id": "d.id"}, "where": "any",
                             "sets": ["ref"], "on_no_match": "noop", "at": at(15)}
                        ]}
                    ]
                }),
                vec![],
                json!([]),
            ),
        ),
        // Finding 3: Ask inside a tainted branch feeding Outcome condition.
        (
            "tainted_branch_ask_outcome",
            base_ir(
                json!({
                    "id": "DocsController.askSetRef",
                    "trigger": {"kind": "http", "route": "POST /docs/ask"},
                    "at": at(10),
                    "body": [
                        {"op": "if", "cond": "opaque", "at": at(11), "then": [
                            {"op": "read", "entity": "Doc", "row": {"ref": "body.ref"},
                             "where": "any", "bind": "r", "on_no_match": "throw", "at": at(12)},
                            {"op": "ask", "provider": "Pay", "row": {"id": "id"},
                             "bind": "ans", "at": at(13)}
                        ]},
                        {"op": "if", "cond": {"outcome": "ans", "in": ["PAID"]}, "at": at(14),
                         "then": [write_by_id]}
                    ]
                }),
                vec![],
                json!([{
                    "name": "Pay", "entity": "Doc", "outcomes": ["PAID"],
                    "honest": true, "at": "anabasis.promises.ts:1:1"
                }]),
            ),
        ),
        // Finding 4: outbox-delivery consumer as sole setter.
        (
            "outbox_delivery_consumer_setter",
            base_ir(
                json!({
                    "id": "OutboxConsumer.setRef",
                    "trigger": {"kind": "message", "transport": "kafka", "channel": "doc.send"},
                    "at": at(10),
                    "delivery": {"entity": "Outbox", "param": "msg",
                                 "filter": {"kind": "SEND"}, "at": at(10)},
                    "body": [
                        {"op": "write", "entity": "Doc", "row": {"id": "msg.docId"},
                         "where": "any", "sets": ["ref"], "on_no_match": "noop", "at": at(11)}
                    ]
                }),
                vec![json!({
                    "name": "Outbox",
                    "status": null,
                    "default": null,
                    "terminal": [],
                    "generated": ["id"],
                    "states": [],
                })],
                json!([]),
            ),
        ),
        // Finding 5: related filter on parent entity.
        (
            "related_filter_on_parent",
            base_ir(
                json!({
                    "id": "DocsController.setWithRelated",
                    "trigger": {"kind": "http", "route": "POST /docs/related"},
                    "at": at(10),
                    "body": [{
                        "op": "write", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                        "sets": ["ref"], "on_no_match": "noop", "at": at(11),
                        "related": [{"fk": "queueId", "entity": "Queue", "row": {"id": "qid"},
                                     "where": {"in": []}}]
                    }]
                }),
                vec![json!({
                    "name": "Queue",
                    "status": {"field": "status", "enum": "QueueStatus", "at": "prisma/schema.prisma:10:3"},
                    "default": "ACTIVE",
                    "terminal": [],
                    "generated": ["id"],
                    "states": [{"name": "ACTIVE", "at": "prisma/schema.prisma:11:3"}],
                })],
                json!([]),
            ),
        ),
        // Finding 6a: non-throwing unsatisfiable Read followed by Matched.
        (
            "unsat_noop_read_then_matched",
            base_ir(
                json!({
                    "id": "DocsController.unsatRead",
                    "trigger": {"kind": "http", "route": "POST /docs/unsat"},
                    "at": at(10),
                    "body": [
                        {"op": "read", "entity": "Doc", "row": {"id": "id"}, "where": {"in": []},
                         "bind": "d", "on_no_match": "noop", "at": at(11)},
                        {"op": "if", "cond": {"matched": "d"}, "at": at(12), "then": [write_by_id]}
                    ]
                }),
                vec![],
                json!([]),
            ),
        ),
        // Finding 6b: Read(in: [OPEN]) followed by contradictory Status(in: [DONE]).
        (
            "contradictory_read_and_status_guard",
            base_ir(
                json!({
                    "id": "DocsController.contraStatus",
                    "trigger": {"kind": "http", "route": "POST /docs/contra"},
                    "at": at(10),
                    "body": [
                        {"op": "read", "entity": "Doc", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
                         "bind": "d", "on_no_match": "noop", "at": at(11)},
                        {"op": "if", "cond": {"status": "d", "in": ["DONE"]}, "at": at(12),
                         "then": [write_by_id]}
                    ]
                }),
                vec![],
                json!([]),
            ),
        ),
        // Finding 6c: contradictory conjunction on the same bind.
        (
            "contradictory_and_condition",
            base_ir(
                json!({
                    "id": "DocsController.contraAnd",
                    "trigger": {"kind": "http", "route": "POST /docs/contra-and"},
                    "at": at(10),
                    "body": [
                        {"op": "read", "entity": "Doc", "row": {"id": "id"}, "where": "any",
                         "bind": "d", "on_no_match": "noop", "at": at(11)},
                        {"op": "if", "cond": {"and": [
                            {"status": "d", "in": ["OPEN"]},
                            {"status": "d", "not_in": ["OPEN"]}
                        ]}, "at": at(12), "then": [write_by_id]}
                    ]
                }),
                vec![],
                json!([]),
            ),
        ),
        // Finding 6d: Cmp guard (e.g., 1 == 2).
        (
            "unverified_cmp_guard",
            base_ir(
                json!({
                    "id": "DocsController.cmpGuard",
                    "trigger": {"kind": "http", "route": "POST /docs/cmp"},
                    "at": at(10),
                    "body": [
                        {"op": "if", "cond": {"cmp": [1, "=", 2]}, "at": at(11),
                         "then": [write_by_id]}
                    ]
                }),
                vec![],
                json!([]),
            ),
        ),
    ];

    for (label, ir) in cases {
        let report = run(&ir, scope.clone());
        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "{label}: {}",
            check::report::render(&report)
        );
        assert!(
            report.notes.iter().any(|n| n.contains("lookups by ref")),
            "{label}: {:?}",
            report.notes
        );
    }
}

/// Round 2 Findings 1, 2, and 3: rolled-back transactions must not leak
/// uncommitted states, locked / serializable multi-step transactions and
/// multi-bind `If` conditions are collapsed conservatively so `set_later` is
/// dropped and the violation is still caught.
#[test]
fn set_later_is_dropped_for_aborted_tx_locked_tx_serializable_tx_and_multi_bind_if() {
    let make_order_ir = |extra_processes: Vec<Value>| {
        let mut procs = vec![
            json!({"id": "OrdersController.create", "trigger": {"kind": "http", "route": "POST /orders"},
            "at": at(1), "body": [
               {"op": "create", "entity": "Order", "status": {"default": true}, "at": at(2)}
            ]}),
            json!({"id": "AdminController.markReady", "trigger": {"kind": "http", "route": "POST /admin/ready"},
            "at": at(3), "body": [
               {"op": "write", "entity": "Order", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
                "to": "READY", "on_no_match": "noop", "at": at(4)}
            ]}),
            json!({"id": "OrdersController.linkWhenReady", "trigger": {"kind": "http", "route": "POST /orders/link"},
            "at": at(5), "body": [
               {"op": "write", "entity": "Order", "row": {"id": "id"}, "where": {"in": ["READY"]},
                "to": "OPEN", "sets": ["extId"], "on_no_match": "noop", "at": at(6)}
            ]}),
            json!({"id": "WebhookController.bug", "trigger": {"kind": "http", "route": "POST /hook"},
            "at": at(20), "body": [
               {"op": "write", "entity": "Order", "row": {"extId": "body.ext"},
                "where": {"in": ["OPEN"]}, "to": "DONE", "on_no_match": "noop", "at": at(21)}
            ]}),
        ];
        procs.extend(extra_processes);
        let value = json!({
            "ir": 17,
            "entities": [{
                "name": "Order",
                "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
                "default": "OPEN",
                "terminal": ["DONE"],
                "generated": ["id"],
                "set_later": ["extId"],
                "states": [
                    {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                    {"name": "PAID", "at": "prisma/schema.prisma:3:3"},
                    {"name": "READY", "at": "prisma/schema.prisma:4:3"},
                    {"name": "DONE", "at": "prisma/schema.prisma:5:3"},
                ],
            }],
            "processes": procs,
            "transition_tables": [{
                "name": "ORDER_PREDECESSORS",
                "entity": "Order",
                "at": at(99),
                "predecessors": {
                    "OPEN": ["PAID", "READY"],
                    "PAID": ["OPEN"],
                    "READY": ["OPEN"],
                    "DONE": ["PAID"]
                }
            }],
            "uncovered": [],
        });
        serde_json::from_value::<Ir>(value).unwrap_or_else(|e| panic!("not IR: {e}"))
    };

    let pay = json!({
        "id": "OrdersController.pay",
        "trigger": {"kind": "http", "route": "POST /orders/pay"},
        "at": at(7),
        "body": [
            {"op": "write", "entity": "Order", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
             "to": "PAID", "on_no_match": "noop", "at": at(8)}
        ]
    });

    let cases: Vec<(&str, Vec<Value>)> = vec![
        // Round 2 Finding 1a: rolled-back tx must not leak READY.
        (
            "rolled_back_tx_leaks_state",
            vec![json!({
                "id": "OrdersController.abortedReady",
                "trigger": {"kind": "http", "route": "POST /orders/abort"},
                "at": at(10),
                "body": [{
                    "op": "transaction", "isolation": "read_committed", "at": at(11),
                    "body": [
                        {"op": "write", "entity": "Order", "row": {"id": "id"},
                         "where": {"in": ["OPEN"]}, "to": "READY", "on_no_match": "noop",
                         "at": at(12)},
                        {"op": "throw", "at": at(13)}
                    ]
                }]
            })],
        ),
        // Round 2 Finding 1b: aborted branch inside committing tx must not leak READY.
        (
            "aborted_branch_inside_tx_leaks_state",
            vec![json!({
                "id": "OrdersController.branchAbortReady",
                "trigger": {"kind": "http", "route": "POST /orders/branch-abort"},
                "at": at(10),
                "body": [{
                    "op": "transaction", "isolation": "read_committed", "at": at(11),
                    "body": [{
                        "op": "if", "cond": "opaque", "at": at(12),
                        "then": [
                            {"op": "write", "entity": "Order", "row": {"id": "id"},
                             "where": {"in": ["OPEN"]}, "to": "READY", "on_no_match": "noop",
                             "at": at(13)},
                            {"op": "throw", "at": at(14)}
                        ],
                        "else": []
                    }]
                }]
            })],
        ),
        // Round 2 Finding 2a: ReadCommitted tx holding row lock blocks external PAID.
        (
            "read_committed_row_lock_blocks_paid",
            vec![
                pay.clone(),
                json!({
                    "id": "OrdersController.txLockedSetter",
                    "trigger": {"kind": "http", "route": "POST /orders/tx-locked"},
                    "at": at(10),
                    "body": [{
                        "op": "transaction", "isolation": "read_committed", "at": at(11),
                        "body": [
                            {"op": "write", "entity": "Order", "row": {"id": "id"},
                             "where": {"in": ["OPEN"]}, "to": "OPEN", "on_no_match": "throw",
                             "at": at(12)},
                            {"op": "write", "entity": "Order", "row": {"id": "id"},
                             "where": {"in": ["PAID"]}, "sets": ["extId"], "on_no_match": "noop",
                             "at": at(13)}
                        ]
                    }]
                }),
            ],
        ),
        // Round 2 Finding 2b: Serializable tx blocks external PAID between Read and Write.
        (
            "serializable_tx_blocks_paid",
            vec![
                pay.clone(),
                json!({
                    "id": "OrdersController.txSerializableSetter",
                    "trigger": {"kind": "http", "route": "POST /orders/tx-serial"},
                    "at": at(10),
                    "body": [{
                        "op": "transaction", "isolation": "serializable", "at": at(11),
                        "body": [
                            {"op": "read", "entity": "Order", "row": {"id": "id"},
                             "where": {"in": ["OPEN"]}, "bind": "r", "on_no_match": "throw",
                             "at": at(12)},
                            {"op": "write", "entity": "Order", "row": {"id": "id"},
                             "where": {"in": ["PAID"]}, "sets": ["extId"], "on_no_match": "noop",
                             "at": at(13)}
                        ]
                    }]
                }),
            ],
        ),
        // Round 2 Finding 3: nested If over 2 binds must not lose cross-bind correlation.
        (
            "multi_bind_nested_if",
            vec![
                pay,
                json!({
                    "id": "OrdersController.deadSetter",
                    "trigger": {"kind": "http", "route": "POST /orders/dead"},
                    "at": at(10),
                    "body": [
                        {"op": "read", "entity": "Order", "row": {"id": "id"},
                         "where": {"in": ["OPEN", "PAID"]}, "bind": "r1",
                         "on_no_match": "throw", "at": at(11)},
                        {"op": "read", "entity": "Order", "row": {"id": "id"},
                         "where": {"in": ["OPEN", "PAID"]}, "bind": "r2",
                         "on_no_match": "throw", "at": at(12)},
                        {"op": "if",
                         "cond": {"or": [
                             {"and": [{"status": "r1", "in": ["OPEN"]}, {"status": "r2", "in": ["OPEN"]}]},
                             {"and": [{"status": "r1", "in": ["PAID"]}, {"status": "r2", "in": ["PAID"]}]}
                         ]},
                         "at": at(13),
                         "then": [{
                             "op": "if",
                             "cond": {"and": [
                                 {"status": "r1", "in": ["OPEN"]},
                                 {"status": "r2", "in": ["PAID"]}
                             ]},
                             "at": at(14),
                             "then": [{
                                 "op": "write", "entity": "Order", "row": {"id": "id"},
                                 "where": "any", "sets": ["extId"], "on_no_match": "noop",
                                 "at": at(15)
                             }]
                         }]}
                    ]
                }),
            ],
        ),
    ];

    let scope = exclude_method("AdminController.markReady");
    for (label, extra) in cases {
        let ir = make_order_ir(extra);
        let report = run(&ir, scope.clone());
        assert_eq!(
            report.verdict(Promise::FollowsTransitionTable),
            Verdict::Violated,
            "{label}: {}",
            check::report::render(&report)
        );
        assert!(
            report.notes.iter().any(|n| n.contains("lookups by extId")),
            "{label}: {:?}",
            report.notes
        );
    }
}

/// Round 2 Finding 4: a `Row::All` (`"*"`) bulk write does not update `given`
/// in multi-row (`rows > 1`) user promises, so it must not ground `set_later`.
#[test]
fn set_later_is_dropped_when_only_bulk_write_sets_it() {
    let value = json!({
        "ir": 17,
        "entities": [{
            "name": "Payment",
            "status": {"field": "status", "enum": "PaymentStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN",
            "terminal": [],
            "generated": ["id"],
            "set_later": ["extId"],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "PAID", "at": "prisma/schema.prisma:3:3"},
            ],
        }],
        "processes": [
            {"id": "PaymentsController.create", "trigger": {"kind": "http", "route": "POST /payments"},
             "at": at(1), "body": [
                {"op": "create", "entity": "Payment", "status": {"default": true}, "at": at(2)}
             ]},
            {"id": "AdminController.audit", "trigger": {"kind": "http", "route": "POST /admin/audit"},
             "at": at(3), "body": [
                {"op": "write", "entity": "Payment", "row": {"id": "id"}, "where": "any",
                 "on_no_match": "noop", "at": at(4)}
             ]},
            {"id": "PaymentsController.bulkLink", "trigger": {"kind": "http", "route": "POST /payments/bulk"},
             "at": at(5), "body": [
                {"op": "write", "entity": "Payment", "row": "*", "where": {"in": ["OPEN"]},
                 "sets": ["extId"], "on_no_match": "noop", "at": at(6)}
             ]},
            {"id": "WebhookController.pay", "trigger": {"kind": "http", "route": "POST /hook"},
             "at": at(7), "body": [
                {"op": "write", "entity": "Payment", "row": {"extId": "body.ext"},
                 "where": {"in": ["OPEN"]}, "to": "PAID", "on_no_match": "noop", "at": at(8)}
             ]},
        ],
        "transition_tables": [],
        "promises": [{
            "name": "at-most-one-paid",
            "entity": "Payment",
            "rows": ["a", "b"],
            "at": "anabasis.promises.ts:1:1",
            "holds": {
                "or": [
                    {"cmp": [{"field": "status", "row": "a"}, "!=", "PAID"]},
                    {"cmp": [{"field": "status", "row": "b"}, "!=", "PAID"]}
                ]
            }
        }],
        "uncovered": [],
    });
    let ir: Ir = serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"));
    let scope = exclude_method("AdminController.audit");
    let report = run(&ir, scope);
    assert_eq!(
        report.promises[0].verdict,
        Verdict::Violated,
        "{}",
        check::report::render(&report)
    );
    assert!(
        report.notes.iter().any(|n| n.contains("lookups by extId")),
        "{:?}",
        report.notes
    );
}

/// Round 2 Finding 5: a throwing `Create(Child)` with a unique key before the
/// setter can be rewritten by `related::lower` into a throwing guard on the
/// parent entity, so `set_later` is conservatively dropped.
#[test]
fn set_later_is_dropped_when_setter_follows_throwing_unique_child_create() {
    let value = json!({
        "ir": 17,
        "entities": [
            {
                "name": "Payment",
                "status": {"field": "status", "enum": "PaymentStatus", "at": "prisma/schema.prisma:1:3"},
                "default": "OPEN",
                "terminal": [],
                "generated": ["id"],
                "set_later": ["extId"],
                "states": [
                    {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                    {"name": "READY", "at": "prisma/schema.prisma:3:3"},
                    {"name": "BAD", "at": "prisma/schema.prisma:4:3"},
                ],
            },
            {
                "name": "Receipt",
                "status": null,
                "default": null,
                "terminal": [],
                "generated": ["id"],
                "states": [],
                "relations": [{
                    "field": "paymentId",
                    "entity": "Payment",
                    "references": "id",
                    "at": "prisma/schema.prisma:10:3"
                }],
                "keys": [["paymentId"]],
            }
        ],
        "processes": [
            {"id": "PaymentsController.create", "trigger": {"kind": "http", "route": "POST /payments"},
             "at": at(1), "body": [
                {"op": "create", "entity": "Payment", "status": {"default": true}, "at": at(2)}
             ]},
            {"id": "AdminController.markReady", "trigger": {"kind": "http", "route": "POST /admin/ready"},
             "at": at(3), "body": [
                {"op": "write", "entity": "Payment", "row": {"id": "id"}, "where": {"in": ["OPEN"]},
                 "to": "READY", "on_no_match": "noop", "at": at(4)}
             ]},
            {"id": "PaymentsController.linkWhenReady", "trigger": {"kind": "http", "route": "POST /payments/link"},
             "at": at(5), "body": [
                {"op": "write", "entity": "Payment", "row": {"id": "id"}, "where": {"in": ["READY"]},
                 "to": "OPEN", "sets": ["extId"], "on_no_match": "noop", "at": at(6)}
             ]},
            {"id": "PaymentsController.deadRelatedSetter", "trigger": {"kind": "http", "route": "POST /payments/dead"},
             "at": at(7), "body": [
                {"op": "create", "entity": "Receipt", "status": {"default": true},
                 "set": {"paymentId": "pId"}, "at": at(8)},
                {"op": "create", "entity": "Receipt", "status": {"default": true},
                 "set": {"paymentId": "pId"}, "at": at(9)},
                {"op": "write", "entity": "Payment", "row": {"id": "pId"}, "where": "any",
                 "sets": ["extId"], "on_no_match": "noop", "at": at(10)}
             ]},
            {"id": "WebhookController.bug", "trigger": {"kind": "http", "route": "POST /hook"},
             "at": at(11), "body": [
                {"op": "write", "entity": "Payment", "row": {"extId": "body.ext"},
                 "where": {"in": ["OPEN"]}, "to": "BAD", "on_no_match": "noop", "at": at(12)}
             ]},
        ],
        "transition_tables": [],
        "promises": [{
            "name": "single-receipt-not-bad",
            "entity": "Payment",
            "at": "anabasis.promises.ts:1:1",
            "holds": {
                "and": [
                    {"cmp": [
                        {"count": {"entity": "Receipt", "field": "paymentId"}},
                        "<=",
                        1
                    ]},
                    {"cmp": [{"field": "status"}, "!=", "BAD"]}
                ]
            }
        }],
        "uncovered": [],
    });
    let ir: Ir = serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"));
    let scope = exclude_method("AdminController.markReady");
    let report = run(&ir, scope);
    assert_eq!(
        report.promises[0].verdict,
        Verdict::Violated,
        "{}",
        check::report::render(&report)
    );
    assert!(
        report.notes.iter().any(|n| n.contains("lookups by extId")),
        "{:?}",
        report.notes
    );
}

#[test]
fn text_report_collapses_more_than_five_excluded_processes_into_one_summary_line() {
    let mut base = ir_of(&case("52-payment-admin-scope", "fixed"));
    let template = base
        .processes
        .iter()
        .find(|p| p.id == "AdminPaymentsController.overrideStatus")
        .expect("admin process")
        .clone();
    for i in 0..7 {
        let mut p = template.clone();
        p.id = format!("AdminPaymentsController.extra{i}");
        base.processes.push(p);
    }
    let report = run(&base, admin_out());
    let scope = report.entities[0].scope.as_ref().expect("scope");
    assert_eq!(scope.excluded.len(), 8);
    let text = check::report::render(&report);
    assert!(
        text.contains(
            "out of scope, touching what this model holds: 8 entry point(s) (8 write, 0 read or lock); run with --format json for the full list"
        ),
        "{text}"
    );
    assert!(
        !text.contains("AdminPaymentsController.extra0"),
        "expected collapsed summary, not per-process listing:\n{text}"
    );
    // SARIF's `scope_text` still preserves all excluded entries.
    let full = check::report::scope_text(scope);
    assert_eq!(full.len(), 9, "{full:?}");
}

/// `[entities.<Name>] scope` isolates one entity's extra entry points from
/// another entity, reports independent scope counts in text/JSON/SARIF, and
/// validates each entity scope with its own label (#230).
#[test]
fn per_entity_scope_isolates_entities_and_reports_in_text_json_and_sarif() {
    let dir = TempDir::new("per-entity-scope-iso");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma");
    fs::create_dir_all(dir.0.join("src")).expect("src");
    fs::write(
        dir.0.join("prisma/schema.prisma"),
        r#"
datasource db {
  provider = "postgresql"
}

enum SessionStatus {
  OPEN
  DONE
}

enum ClosingStatus {
  OPEN
  PAID
}

model Session {
  id     String        @id @default(uuid())
  status SessionStatus @default(OPEN)
}

model Closing {
  id     String        @id @default(uuid())
  status ClosingStatus @default(OPEN)
}
"#,
    )
    .expect("schema");
    fs::write(
        dir.0.join("anabasis.toml"),
        r#"
[entities.Session]
terminal = ["DONE"]
scope = { include = [{ class = "SessionController" }, { class = "DeviceController" }] }

[entities.Closing]
terminal = ["PAID"]

[scope]
include = [{ class = "ClosingController" }]
"#,
    )
    .expect("toml");
    fs::write(
        dir.0.join("src/prisma.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';
@Injectable()
export class PrismaService extends PrismaClient {}
"#,
    )
    .expect("prisma");
    fs::write(
        dir.0.join("src/controllers.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { ClosingStatus, SessionStatus } from './generated/prisma/enums.js';

declare function opaqueLiveness(db: unknown): Promise<void>;

@Controller('sessions')
export class SessionController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('create')
  create() {
    return this.prisma.session.create({ data: { status: SessionStatus.OPEN } });
  }
}

@Controller('device')
export class DeviceController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('complete')
  async complete(id: string) {
    // Opaque call that havocs every tracked entity when included in scope.
    await opaqueLiveness(this.prisma);
    await this.prisma.session.updateMany({
      where: { id, status: SessionStatus.OPEN },
      data: { status: SessionStatus.DONE },
    });
  }
}

@Controller('closings')
export class ClosingController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('pay')
  async pay(id: string) {
    await this.prisma.closing.updateMany({
      where: { id, status: ClosingStatus.OPEN },
      data: { status: ClosingStatus.PAID },
    });
  }
}
"#,
    )
    .expect("controllers");
    fs::write(
        dir.0.join("src/app.module.ts"),
        r#"
import { Module } from '@nestjs/common';
import { ClosingController, DeviceController, SessionController } from './controllers.js';
import { PrismaService } from './prisma.service.js';
@Module({
  controllers: [SessionController, DeviceController, ClosingController],
  providers: [PrismaService],
})
export class AppModule {}
"#,
    )
    .expect("module");

    // Closing uses global `[scope]` (only ClosingController): clean holds!
    // Session uses `[entities.Session] scope` (SessionController + DeviceController):
    // DeviceController's havoc hits Session ONLY and never contaminates Closing.
    let report = anabasis::check_project(&dir.0, Checker::everystate(), None).expect("check");
    let session = report
        .entities
        .iter()
        .find(|e| e.entity == "Session")
        .expect("Session report");
    let closing = report
        .entities
        .iter()
        .find(|e| e.entity == "Closing")
        .expect("Closing report");

    let s_scope = session.scope.as_ref().expect("Session scope");
    let c_scope = closing.scope.as_ref().expect("Closing scope");
    assert_eq!((s_scope.in_scope, s_scope.out_of_scope), (2, 1));
    assert_eq!((c_scope.in_scope, c_scope.out_of_scope), (1, 2));
    assert!(
        c_scope
            .excluded
            .iter()
            .any(|x| x.process == "DeviceController.complete"),
        "DeviceController.complete must be listed as excluded for Closing: {c_scope:?}"
    );
    // Closing must hold every promise (no contamination from DeviceController!).
    for p in &closing.promises {
        assert_ne!(
            p.verdict,
            Verdict::Violated,
            "Closing contaminated on {}: {p:?}",
            p.promise
        );
    }
    // Session sees DeviceController's havoc.
    assert!(
        session
            .promises
            .iter()
            .any(|p| p.verdict == Verdict::Violated),
        "Session must see DeviceController havoc: {:?}",
        session.promises
    );

    // Text, JSON, and SARIF all reflect independent per-entity scopes.
    let text = check::report::render(&report);
    assert!(
        text.contains(
            "scope: the verdicts are for the 2 entry point(s) in scope; 1 are out of scope"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "scope: the verdicts are for the 1 entry point(s) in scope; 2 are out of scope"
        ),
        "{text}"
    );
    let json_val: Value = serde_json::to_value(&report).expect("json");
    assert_eq!(json_val["entities"][0]["scope"]["in_scope"], 2);
    assert_eq!(json_val["entities"][1]["scope"]["in_scope"], 1);
    let sarif = check::sarif::render(&report, &check::sarif::Root::new(&dir.0, &dir.0, None));
    let sarif_text = sarif.to_string();
    assert!(
        sarif_text.contains("2 entry point(s) in scope; 1 are out of scope"),
        "{sarif_text}"
    );
    assert!(
        sarif_text.contains("1 entry point(s) in scope; 2 are out of scope"),
        "{sarif_text}"
    );

    // Invalid pattern in `[entities.Session] scope` fails with its entity label.
    fs::write(
        dir.0.join("anabasis.toml"),
        r#"
[entities.Session]
terminal = ["DONE"]
scope = { include = [{ class = "NoSuchController" }] }

[entities.Closing]
terminal = ["PAID"]

[scope]
include = [{ class = "ClosingController" }]
"#,
    )
    .expect("bad toml");
    let err = anabasis::check_project(&dir.0, Checker::everystate(), None)
        .expect_err("invalid entity scope must fail");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("[entities.Session] scope") && msg.contains("matches no entry point"),
        "unexpected error: {msg}"
    );
}

/// Changing `[entities.<Name>] scope` makes `--changed` re-check only that
/// entity while leaving other entities `unchanged`, and `mutate` honors each
/// entity's own scope (#230).
#[test]
fn per_entity_scope_works_with_changed_and_mutate() {
    let dir = TempDir::new("per-entity-scope-changed");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma");
    fs::create_dir_all(dir.0.join("src")).expect("src");
    fs::write(
        dir.0.join("prisma/schema.prisma"),
        r#"
datasource db {
  provider = "postgresql"
}

enum SessionStatus {
  OPEN
  DONE
}

enum ClosingStatus {
  OPEN
  PAID
}

model Session {
  id     String        @id @default(uuid())
  status SessionStatus @default(OPEN)
}

model Closing {
  id     String        @id @default(uuid())
  status ClosingStatus @default(OPEN)
}
"#,
    )
    .expect("schema");
    fs::write(
        dir.0.join("anabasis.toml"),
        r#"
[entities.Session]
terminal = ["DONE"]
scope = { include = [{ class = "SessionController" }] }

[entities.Closing]
terminal = ["PAID"]

[scope]
include = [{ class = "ClosingController" }]
"#,
    )
    .expect("toml");
    fs::write(
        dir.0.join("src/prisma.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';
@Injectable()
export class PrismaService extends PrismaClient {}
"#,
    )
    .expect("prisma");
    fs::write(
        dir.0.join("src/controllers.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { ClosingStatus, SessionStatus } from './generated/prisma/enums.js';

@Controller('sessions')
export class SessionController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('create')
  create() {
    return this.prisma.session.create({ data: { status: SessionStatus.OPEN } });
  }
  @Post('finish')
  finish(id: string) {
    return this.prisma.session.updateMany({
      where: { id, status: SessionStatus.OPEN },
      data: { status: SessionStatus.DONE },
    });
  }
}

@Controller('extra')
export class ExtraSessionController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('finish2')
  finish2(id: string) {
    return this.prisma.session.updateMany({
      where: { id, status: SessionStatus.OPEN },
      data: { status: SessionStatus.DONE },
    });
  }
}

@Controller('closings')
export class ClosingController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('create')
  create() {
    return this.prisma.closing.create({ data: { status: ClosingStatus.OPEN } });
  }
  @Post('pay')
  pay(id: string) {
    return this.prisma.closing.updateMany({
      where: { id, status: ClosingStatus.OPEN },
      data: { status: ClosingStatus.PAID },
    });
  }
}
"#,
    )
    .expect("controllers");
    fs::write(
        dir.0.join("src/app.module.ts"),
        r#"
import { Module } from '@nestjs/common';
import {
  ClosingController,
  ExtraSessionController,
  SessionController,
} from './controllers.js';
import { PrismaService } from './prisma.service.js';
@Module({
  controllers: [SessionController, ExtraSessionController, ClosingController],
  providers: [PrismaService],
})
export class AppModule {}
"#,
    )
    .expect("module");

    // Initialize a git repo and commit base.
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&dir.0)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "base"]);

    // Edit ONLY `[entities.Session] scope` to include ExtraSessionController.
    fs::write(
        dir.0.join("anabasis.toml"),
        r#"
[entities.Session]
terminal = ["DONE"]
scope = { include = [{ class = "SessionController" }, { class = "ExtraSessionController" }] }

[entities.Closing]
terminal = ["PAID"]

[scope]
include = [{ class = "ClosingController" }]
"#,
    )
    .expect("updated toml");

    let changed = anabasis::check_changed(&dir.0, Checker::everystate(), None, "HEAD")
        .expect("check --changed");
    let checked_entities: Vec<&str> = changed.entities.iter().map(|e| e.entity.as_str()).collect();
    assert_eq!(checked_entities, vec!["Session"]);
    assert_eq!(changed.unchanged, vec!["Closing"]);

    // `mutate` uses each entity's own scope: both `SessionController` and
    // `ExtraSessionController` are killed by `Session`'s per-entity scope, and
    // `ClosingController` is killed by `Closing` under the global `[scope]`.
    let out = Command::new(BIN)
        .args(["mutate", ".", "--format", "json"])
        .current_dir(&dir.0)
        .output()
        .expect("mutate");
    assert!(
        out.status.success(),
        "mutate failed: status={:?}\nstdout={}\nstderr={}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse mutate json");
    assert_eq!(report["score"]["killed"], 3, "mutate report: {report}");
    assert_eq!(report["score"]["survived"], 0, "mutate report: {report}");
    let killed_fns: Vec<&str> = report["mutants"]
        .as_array()
        .expect("mutants array")
        .iter()
        .flat_map(|m| m["killed_by"].as_array().into_iter().flatten())
        .filter_map(|k| k["function"].as_str())
        .collect();
    assert!(
        killed_fns.contains(&"ExtraSessionController.finish2"),
        "expected per-entity scope to cover ExtraSessionController mutant: {killed_fns:?}"
    );
    assert!(
        killed_fns.contains(&"ClosingController.pay"),
        "expected global scope to cover ClosingController mutant: {killed_fns:?}"
    );
}
