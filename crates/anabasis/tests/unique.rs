//! Unique keys (#41). The first tests are rules of the model on hand-written
//! IR (`docs/model.md`, "Unique keys"); each asserts a verdict the rule
//! decides, and was seen failing with the rule mutated. The last ones edit
//! the fixed twin of corpus case 32 into code without the guarantee: the
//! promise must break again, or the model trusted a key it should not have
//! (a false pass).

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::check::{self, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::Ir;
use common::{BIN, TempDir, copy_project, edit, require_everystate};
use serde_json::{Value, json};

fn at(line: u32) -> String {
    format!("src/r.ts:{line}:1")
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

/// Everystate's report, after checking that TLC (when configured) gives the
/// same verdicts, places and state counts.
fn report(ir: &Ir) -> Report {
    let summary = |r: &Report| {
        let users: Vec<_> = r
            .promises
            .iter()
            .map(|p| {
                let lines: Vec<u32> = p.findings.iter().map(|f| f.at.line).collect();
                (p.verdict, lines, p.states)
            })
            .collect();
        let built: Vec<_> = r
            .entities
            .iter()
            .map(|e| (Promise::ALL.map(|p| r.verdict(p)), e.states))
            .collect();
        (users, built)
    };
    let report = run(ir, Checker::everystate());
    match Checker::tlc() {
        Ok(tlc) => {
            let reference = run(ir, tlc);
            assert_eq!(
                summary(&reference),
                summary(&report),
                "TLC (left) and everystate (right) disagree"
            );
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    report
}

/// The verdict and violation lines of the one user promise.
fn verdict(ir: &Ir) -> (Verdict, Vec<u32>) {
    let r = report(ir);
    let p = r.promises.first().expect("one user promise");
    (p.verdict, p.findings.iter().map(|f| f.at.line).collect())
}

fn process(id: &str, line: u32, body: Vec<Value>) -> Value {
    json!({"id": id, "trigger": {"kind": "http", "route": format!("POST /{id}")},
           "at": at(line), "body": body})
}

// --- Credits of a refund: the case-32 shape -------------------------------

/// `Refund` (`amount`) and `Credit` (`amount`, `refundId` to a refund, the
/// unique keys `keys`), with `credits-within-refund`: the credits of a
/// refund add up to at most its amount.
fn refunds(keys: Value, processes: Vec<Value>) -> Ir {
    let value = json!({
        "ir": 16,
        "entities": [
            {"name": "Refund", "status": null, "states": [], "default": null, "terminal": [],
             "generated": ["id"], "fields": [{"name": "amount", "at": "prisma/schema.prisma:5:3"}]},
            {"name": "Credit", "status": null, "states": [], "default": null, "terminal": [],
             "generated": ["id"], "fields": [{"name": "amount", "at": "prisma/schema.prisma:15:3"}],
             "relations": [{"field": "refundId", "entity": "Refund", "references": "id",
                            "at": "prisma/schema.prisma:13:3"}],
             "keys": keys},
        ],
        "processes": processes,
        "transition_tables": [],
        "promises": [{"name": "credits-within-refund", "entity": "Refund", "at": "anabasis.promises.ts:4:1",
                      "holds": {"cmp": [{"sum": {"entity": "Credit", "field": "refundId", "of": "amount"}},
                                        "<=", {"field": "amount"}]}}],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// `refund.created`: a refund of a positive `amount`.
fn refund_created() -> Value {
    process(
        "created",
        1,
        vec![
            json!({"op": "if", "cond": {"cmp": ["amount", "<=", 0]}, "at": at(2),
                   "then": [{"op": "throw", "at": at(3)}]}),
            json!({"op": "create", "entity": "Refund", "status": {"default": true},
                   "set": {"amount": "amount"}, "at": at(4)}),
        ],
    )
}

/// The refund the provider names.
fn read_refund(line: u32) -> Value {
    json!({"op": "read", "entity": "Refund", "row": {"providerRefundId": "ref"}, "where": "any",
           "bind": "refund", "on_no_match": "throw", "at": at(line)})
}

/// A credit of the refund's amount, `on_conflict` as given.
fn credit(on_conflict: &str, line: u32) -> Value {
    json!({"op": "create", "entity": "Credit", "status": {"default": true},
           "set": {"amount": "refund.amount", "refundId": "refund.id"},
           "on_conflict": on_conflict, "at": at(line)})
}

/// `refund.succeeded`: credit the refund once, `on_conflict` as given.
fn succeeded(on_conflict: &str) -> Value {
    process(
        "succeeded",
        10,
        vec![read_refund(11), credit(on_conflict, 12)],
    )
}

/// With no key, a second delivery credits the refund again.
#[test]
fn two_creates_with_no_key_make_two_rows() {
    let ir = refunds(json!([]), vec![refund_created(), succeeded("skip")]);
    assert_eq!(verdict(&ir), (Verdict::Violated, vec![12]));
}

/// A key on the foreign key alone: the second credit of a refund finds its
/// key taken and inserts nothing. (Mutation: a create that does not test
/// the count of its key credits twice.)
#[test]
fn a_create_whose_key_on_the_foreign_key_is_taken_inserts_nothing() {
    let ir = refunds(
        json!([["refundId"]]),
        vec![refund_created(), succeeded("skip")],
    );
    assert_eq!(verdict(&ir), (Verdict::Holds, vec![]));
    let ir = refunds(
        json!([["refundId"]]),
        vec![refund_created(), succeeded("throw")],
    );
    assert_eq!(verdict(&ir), (Verdict::Holds, vec![]));
}

/// After a skipped create the run goes on; after a failed one it stops. Here
/// the run takes 1 off the refund after its credit: a second delivery that
/// skips takes it off again, below its one credit; one that fails does not.
/// (Mutation: a failing create that goes on, or a skip that stops.)
#[test]
fn a_skipped_create_goes_on_and_a_failed_one_stops() {
    let shrink = |on_conflict: &str| {
        process(
            "succeeded",
            10,
            vec![
                read_refund(11),
                json!({"op": "create", "entity": "Credit", "status": {"default": true},
                       "set": {"amount": 1, "refundId": "refund.id"},
                       "on_conflict": on_conflict, "at": at(12)}),
                json!({"op": "write", "entity": "Refund", "row": {"providerRefundId": "ref"},
                       "where": "any", "set": {"amount": {"sub": 1}}, "on_no_match": "throw",
                       "at": at(13)}),
            ],
        )
    };
    // A refund of 2 exactly, so that one credit of 1 and one shrink fit.
    let created = process(
        "created",
        1,
        vec![
            json!({"op": "create", "entity": "Refund", "status": {"default": true},
                    "set": {"amount": 2}, "at": at(4)}),
        ],
    );
    let keys = json!([["refundId"]]);
    let ir = refunds(keys.clone(), vec![created.clone(), shrink("throw")]);
    assert_eq!(verdict(&ir), (Verdict::Holds, vec![]));
    let ir = refunds(keys, vec![created, shrink("skip")]);
    assert_eq!(verdict(&ir).0, Verdict::Violated);
}

/// A composite key with the foreign key and another field, or a key on
/// another field, may or may not be taken: the model does not count its
/// holders, so a second credit may land. (Mutation: any key containing the
/// foreign key, or any key at all, taken as the foreign key's: a false
/// pass.)
#[test]
fn a_key_the_model_does_not_count_may_let_a_second_row_in() {
    for keys in [json!([["refundId", "kind"]]), json!([["providerRefundId"]])] {
        let ir = refunds(keys.clone(), vec![refund_created(), succeeded("skip")]);
        assert_eq!(verdict(&ir), (Verdict::Violated, vec![12]), "{keys}");
    }
}

/// A skip on a key the model does not count may insert nothing, and the run
/// goes on: here it marks the refund credited without a credit. (The model
/// has that run because the write standing for any related create may find
/// no row; if that changes, this test fails before a false pass ships.)
#[test]
fn a_skip_on_a_key_the_model_does_not_count_may_insert_nothing() {
    let mut ir = refunds(
        json!([["providerRefundId"]]),
        vec![
            process(
                "created",
                1,
                vec![
                    json!({"op": "create", "entity": "Refund", "status": {"default": true},
                            "set": {"credited": 0}, "at": at(4)}),
                ],
            ),
            process(
                "succeeded",
                10,
                vec![
                    read_refund(11),
                    json!({"op": "create", "entity": "Credit", "status": {"default": true},
                           "set": {"amount": 1, "refundId": "refund.id"},
                           "on_conflict": "skip", "at": at(12)}),
                    json!({"op": "write", "entity": "Refund", "row": {"providerRefundId": "ref"},
                           "where": "any", "set": {"credited": 1}, "on_no_match": "throw",
                           "at": at(13)}),
                ],
            ),
        ],
    );
    // `credited` instead of `amount`, and "credited ones have a credit".
    let mut value = serde_json::to_value(&ir).expect("json");
    value["entities"][0]["fields"] =
        json!([{"name": "credited", "at": "prisma/schema.prisma:6:3"}]);
    value["promises"][0]["holds"] = json!({"or": [
        {"cmp": [{"field": "credited"}, "=", 0]},
        {"cmp": [{"sum": {"entity": "Credit", "field": "refundId", "of": "amount"}}, ">=", 1]},
    ]});
    ir = serde_json::from_value(value).expect("IR");
    assert_eq!(verdict(&ir), (Verdict::Violated, vec![13]));
}

// --- A plain count of related rows (#45's counters) -------------------------

/// `Order` (PENDING, SHIPPED) and `Shipment` (by `orderId`), with "a shipped
/// order has a shipment": a lower bound on a plain count. A shipment
/// inserted with `skipDuplicates` may be skipped (its tracking reference
/// belongs to another order), and the order ships with none. (Mutation: the
/// counters count a create that may skip as always inserted: a false pass.)
#[test]
fn a_create_that_may_skip_may_count_in_no_counter() {
    let value = json!({
        "ir": 16,
        "entities": [
            {"name": "Order", "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:20:3"},
             "default": "PENDING", "terminal": ["SHIPPED"], "generated": ["id"],
             "states": [{"name": "PENDING", "at": "prisma/schema.prisma:2:3"},
                        {"name": "SHIPPED", "at": "prisma/schema.prisma:3:3"}]},
            {"name": "Shipment", "status": null, "states": [], "default": null, "terminal": [],
             "generated": ["id"],
             "relations": [{"field": "orderId", "entity": "Order", "references": "id",
                            "at": "prisma/schema.prisma:13:3"}]},
        ],
        "processes": [
            process("place", 1, vec![json!({"op": "create", "entity": "Order",
                                             "status": {"default": true}, "at": at(2)})]),
            process("ship", 10, vec![json!({"op": "transaction", "isolation": "read_committed",
                "at": at(11), "body": [
                    {"op": "create", "entity": "Shipment", "status": {"default": true},
                     "set": {"orderId": "id"}, "on_conflict": "skip", "at": at(12)},
                    {"op": "write", "entity": "Order", "row": {"id": "id"}, "where": {"in": ["PENDING"]},
                     "to": "SHIPPED", "on_no_match": "throw", "at": at(13)},
                ]})]),
        ],
        "transition_tables": [],
        "promises": [{"name": "shipped-has-a-shipment", "entity": "Order", "at": "anabasis.promises.ts:4:1",
                      "holds": {"or": [{"cmp": [{"field": "status"}, "!=", "SHIPPED"]},
                                       {"cmp": [{"count": {"entity": "Shipment", "field": "orderId"}}, ">=", 1]}]}}],
        "uncovered": [],
    });
    let ir: Ir = serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"));
    assert_eq!(verdict(&ir).0, Verdict::Violated);
}

// --- The fixed twin of case 32, edited --------------------------------------

fn case() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/cases/32-refund-unique/fixed")
}

const SERVICE: &str = "src/refunds/refunds.service.ts";
const SCHEMA: &str = "prisma/schema.prisma";
const PROMISE: &str = "credits-within-refund";

/// The verdict of the promise after `change` edits a copy of the fixed twin.
fn verdict_after(name: &str, change: impl FnOnce(&Path)) -> String {
    require_everystate();
    let dir = TempDir::new(name);
    copy_project(&case(), &dir.0);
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
        .find(|p| p["promise"] == PROMISE)
        .unwrap_or_else(|| panic!("no {PROMISE} in {report}"))["verdict"]
        .as_str()
        .expect("a verdict")
        .to_owned()
}

const KEY: &str = "  @@unique([refundId])";

#[test]
fn the_fixed_twin_holds() {
    assert_eq!(verdict_after("uq-32", |_| {}), "holds");
}

/// Without the key, `skipDuplicates` skips nothing.
#[test]
fn skip_duplicates_without_a_key_skips_nothing() {
    let v = verdict_after("uq-32-no-key", |d| {
        edit(&d.join(SCHEMA), KEY, "");
        edit(
            &d.join(SCHEMA),
            "  credit           Credit?",
            "  credits          Credit[]",
        );
    });
    assert_eq!(v, "violated");
}

/// A plain `createMany` fails on the taken key: the second credit stops its
/// run, and the promise still holds.
#[test]
fn a_create_many_without_skip_fails_on_the_taken_key() {
    let v = verdict_after("uq-32-no-skip", |d| {
        edit(&d.join(SERVICE), "      skipDuplicates: true,\n", "");
    });
    assert_eq!(v, "holds");
}

/// A key that also names the credit's kind lets one credit of each kind
/// in: two credits of one refund.
#[test]
fn a_wider_key_lets_a_second_credit_in() {
    let v = verdict_after("uq-32-wide", |d| {
        edit(
            &d.join(SCHEMA),
            KEY,
            "  kind             String @default(\"refund\")\n  @@unique([refundId, kind])",
        );
        edit(
            &d.join(SCHEMA),
            "  credit           Credit?",
            "  credits          Credit[]",
        );
    });
    assert_eq!(v, "violated");
}

/// Rows built at run time are code the extractor cannot follow, and a row
/// with a spread of something it cannot read may set any field (the amount,
/// the refund): both leave the promise open.
#[test]
fn rows_the_extractor_cannot_see_into_are_havoc() {
    for (name, data) in [
        (
            "uq-32-built",
            "      data: [refund].map((r) => ({ refundId: r.id, amount: r.amount })),",
        ),
        (
            "uq-32-spread",
            "      data: [{ refundId: refund.id, amount: refund.amount, ...JSON.parse(providerRefundId) }],",
        ),
    ] {
        let v = verdict_after(name, |d| {
            edit(
                &d.join(SERVICE),
                "      data: [{ refundId: refund.id, amount: refund.amount }],",
                data,
            );
            // A debug build checks the spread's model (1,400 states, a
            // recheck) in about 50 s alone: past the default 60 s under a
            // loaded test run. The verdict is what this test is about.
            let toml = d.join("anabasis.toml");
            let mut text = fs::read_to_string(&toml).expect("anabasis.toml");
            text.push_str("\n[check.budget]\nseconds = 600\ntotal = 600\n");
            fs::write(&toml, text).expect("anabasis.toml");
        });
        assert_eq!(v, "violated", "{name}");
    }
}
