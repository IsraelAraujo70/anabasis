//! #45, outbox causality and calls as events, end to end: what the link to
//! an outbox decides on case 37, when a marker is no longer trusted, and the
//! errors the promises file gives for the new forms.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use anabasis::check::{self, Checker, Options, Report, Verdict};
use anabasis::ir::{Ir, Op};
use common::{TempDir, copy_project, edit};

fn case(name: &str, variant: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(name)
        .join(variant)
}

fn run(ir: &Ir) -> Report {
    check::check(
        ir,
        &Options {
            checker: Checker::everystate(),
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

/// The verdict of a user promise and the lines of its violations.
fn verdict(report: &Report, name: &str) -> (Verdict, Vec<u32>) {
    let p = report
        .promises
        .iter()
        .find(|p| p.promise == name)
        .unwrap_or_else(|| panic!("no report for {name}"));
    (p.verdict, p.findings.iter().map(|f| f.at.line).collect())
}

fn find<'o>(ops: &'o [Op], pred: &dyn Fn(&Op) -> bool) -> Option<&'o Op> {
    for op in ops {
        if pred(op) {
            return Some(op);
        }
        let inner = match op {
            Op::Transaction { body, .. } | Op::ForEach { body, .. } => find(body, pred),
            Op::If {
                then, otherwise, ..
            } => find(then, pred).or_else(|| find(otherwise, pred)),
            _ => None,
        };
        if inner.is_some() {
            return inner;
        }
    }
    None
}

/// Case 37's fixed twin keeps its promise only because the consumer is fed
/// by the outbox (one message per order): modeled free, it breaks it at the
/// parcel's create, as the buggy twin does.
#[test]
fn case_37_fixed_without_its_outbox_link_breaks_the_promise() {
    common::require_everystate();
    let text = fs::read_to_string(case("37-order-outbox-ship", "fixed").join("expected-ir.json"))
        .expect("the IR");
    let mut ir: Ir = serde_json::from_str(&text).expect("IR");
    assert_eq!(
        verdict(&run(&ir), "order-ships-once"),
        (Verdict::Holds, vec![])
    );
    for p in &mut ir.processes {
        p.delivery = None;
    }
    let report = run(&ir);
    assert_eq!(
        verdict(&report, "order-ships-once"),
        (Verdict::Violated, vec![26]),
        "{}",
        check::report::render(&report)
    );
}

/// A marker the code also deletes elsewhere proves nothing: the claim's key
/// becomes unknown, the delete is listed as not covered, and case 37's
/// fixed twin then breaks its promise.
#[test]
fn a_marker_deleted_elsewhere_is_not_trusted() {
    common::require_everystate();
    let dir = TempDir::new("outbox-marker-deleted");
    copy_project(&case("37-order-outbox-ship", "fixed"), &dir.0);
    edit(
        &dir.0.join("src/orders/orders.service.ts"),
        "  async cancel(id: string) {",
        "  forget(messageId: string) {\n    return this.prisma.processedMessage.delete({ where: { messageId } });\n  }\n\n  async cancel(id: string) {",
    );
    edit(
        &dir.0.join("src/orders/orders.controller.ts"),
        "  @Post(':id/cancel')",
        "  @Post('processed/:messageId/forget')\n  forget(@Param('messageId') messageId: string) {\n    return this.orders.forget(messageId);\n  }\n\n  @Post(':id/cancel')",
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let consumer = ir
        .processes
        .iter()
        .find(|p| p.id == "OrderPaidConsumer.onOrderPaid")
        .expect("the consumer");
    let Some(Op::Claim { key, .. }) = find(&consumer.body, &|o| matches!(o, Op::Claim { .. }))
    else {
        panic!("no claim in {consumer:?}");
    };
    assert_eq!(key.values().collect::<Vec<_>>(), vec!["?"]);
    assert!(
        ir.uncovered
            .iter()
            .any(|u| u.at.file == "src/orders/orders.service.ts"
                && u.why.contains("ProcessedMessage")),
        "{:?}",
        ir.uncovered
    );
    assert_eq!(verdict(&run(&ir), "order-ships-once").0, Verdict::Violated);
}

/// Case 38: the call carries the attempt the run read, and the claim's
/// status guard keeps one call per attempt; with the guard dropped from the
/// fixed twin (the buggy claim), the promise breaks at the call.
#[test]
fn case_38_counts_calls_per_attempt() {
    common::require_everystate();
    let ir =
        anabasis::extract(&case("38-job-paid-call", "fixed")).unwrap_or_else(|e| panic!("{e:?}"));
    let process = &ir.processes[0];
    let Some(Op::Call { args, .. }) = find(&process.body, &|o| matches!(o, Op::Call { .. })) else {
        panic!("no call in {process:?}");
    };
    assert_eq!(
        serde_json::to_value(args).expect("JSON"),
        serde_json::json!({"attempt": "job#2.attempts", "jobId": "job.data.jobId"})
    );
    assert_eq!(
        verdict(&run(&ir), "one-paid-call-per-attempt"),
        (Verdict::Holds, vec![])
    );
    let buggy =
        anabasis::extract(&case("38-job-paid-call", "buggy")).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(
        verdict(&run(&buggy), "one-paid-call-per-attempt"),
        (Verdict::Violated, vec![33])
    );
}

/// A copy of case 37's fixed twin with `promises` as its promises file:
/// the error `extract` gives, if any.
fn promises_error(name: &str, promises: &str) -> Option<String> {
    let dir = TempDir::new(&format!("outbox-promises-{name}"));
    copy_project(&case("37-order-outbox-ship", "fixed"), &dir.0);
    fs::write(dir.0.join("anabasis.promises.ts"), promises).expect("write");
    anabasis::extract(&dir.0).err().map(|e| e.to_string())
}

const HEAD: &str = "import type { Order, OutboxMessage, Shipment } from './src/generated/prisma/client.js';\nimport { OrderPaidConsumer } from './src/shipping/order-paid.consumer.js';\nimport { OrdersService } from './src/orders/orders.service.js';\nimport { calls, delivers, outbox, promise, rows } from './anabasis.js';\n";

/// Each form outside the accepted subset is an error at its line.
#[test]
fn the_new_forms_outside_their_subset_are_errors() {
    let cases = [
        (
            "not-entry",
            "delivers(OrdersService.prototype.create, outbox<OutboxMessage>((m) => m.topic === 'order.paid'));\n",
            "not an entry point",
        ),
        (
            "filter-not-text",
            "delivers(OrderPaidConsumer.prototype.onOrderPaid, outbox<OutboxMessage>((m) => m.orderId === 'x'));\n",
            "", // orderId is a text field: accepted
        ),
        (
            "filter-not-literal",
            "delivers(OrderPaidConsumer.prototype.onOrderPaid, outbox<OutboxMessage>((m) => m.topic === 3));\n",
            "string literal",
        ),
        (
            "count-not-fk",
            "promise<Order>('p', (o) => rows<Shipment>((s) => s.id === o.id).count() <= 1);\n",
            "is not a foreign key",
        ),
        (
            "count-two-rows",
            "promise<Order>('p', (a, b) => rows<Shipment>((s) => s.orderId === a.id).count() <= 1);\n",
            "two rows",
        ),
        (
            "calls-no-link",
            "promise<Order>('p', (o) => calls(OrdersService.prototype.markPaid, (c) => c === o.id) <= 1);\n",
            "compare one field",
        ),
    ];
    for (name, body, wanted) in cases {
        let got = promises_error(name, &format!("{HEAD}{body}"));
        match (wanted, got) {
            ("", None) => {}
            ("", Some(e)) => panic!("{name}: expected no error, got {e}"),
            (w, Some(e)) => assert!(
                e.contains(w) && e.contains("anabasis.promises.ts:5"),
                "{name}: {e}"
            ),
            (w, None) => panic!("{name}: expected an error with {w:?}"),
        }
    }
}

/// A copy of a corpus twin with `(file, from, to)` edits.
fn edited(name: &str, case_name: &str, variant: &str, edits: &[(&str, &str, &str)]) -> TempDir {
    let dir = TempDir::new(&format!("outbox-{name}"));
    copy_project(&case(case_name, variant), &dir.0);
    for (file, from, to) in edits {
        edit(&dir.0.join(file), from, to);
    }
    dir
}

const CALL: &str = "const result = await this.geocoder.geocode({ jobId: job.id, attempt: job.attempts, address: job.address });";

/// A counted call the extractor cannot follow to its call (a retry helper
/// it cannot read, a recursion) is not zero calls: the count is lost there,
/// with a not-covered entry, and the promise may break at that place.
#[test]
fn a_counted_call_the_extractor_loses_breaks_the_promise_there() {
    common::require_everystate();
    let variants = [
        (
            "retry",
            "src/jobs/geocode.processor.ts",
            CALL,
            "const req = { jobId: job.id, attempt: job.attempts, address: job.address };\n    const result = await retry(() => this.geocoder.geocode(req));",
        ),
        (
            "recursion",
            "src/jobs/geocoder.client.ts",
            "    if (!response?.ok) return { ok: false };",
            "    if (!response?.ok) return this.geocode(request);",
        ),
    ];
    for (name, file, from, to) in variants {
        let dir = edited(name, "38-job-paid-call", "fixed", &[(file, from, to)]);
        let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
        assert!(
            ir.uncovered.iter().any(|u| u.at.file == file),
            "{name}: {:?}",
            ir.uncovered
        );
        assert_eq!(
            verdict(&run(&ir), "one-paid-call-per-attempt").0,
            Verdict::Violated,
            "{name}"
        );
    }
}

/// A marker model with a relation may lose rows the code never names (a
/// cascade, a nested write): not trusted.
#[test]
fn a_related_marker_is_not_trusted() {
    common::require_everystate();
    let schema = "prisma/schema.prisma";
    let dir = edited(
        "marker-related",
        "37-order-outbox-ship",
        "fixed",
        &[
            (
                schema,
                "model ProcessedMessage {\n  messageId   String   @id\n",
                "model ProcessedMessage {\n  messageId   String   @id\n  orderId     String?\n  order       Order?   @relation(fields: [orderId], references: [id], onDelete: Cascade)\n",
            ),
            (
                schema,
                "  outbox    OutboxMessage[]\n",
                "  outbox    OutboxMessage[]\n  markers   ProcessedMessage[]\n",
            ),
        ],
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(
        ir.uncovered
            .iter()
            .any(|u| u.at.file == schema && u.why.contains("ProcessedMessage")),
        "{:?}",
        ir.uncovered
    );
    assert_eq!(verdict(&run(&ir), "order-ships-once").0, Verdict::Violated);
}

/// More messages about one row than the model holds: the step says so in
/// a note naming the bound, not the range of values.
#[test]
fn more_messages_than_the_bound_is_a_note() {
    common::require_everystate();
    let create =
        "      await tx.outboxMessage.create({ data: { topic: ORDER_PAID, orderId: id } });\n";
    let dir = edited(
        "messages-bound",
        "37-order-outbox-ship",
        "fixed",
        &[
            ("src/orders/orders.service.ts", create, &create.repeat(3)),
            ("anabasis.promises.ts", ".count() <= 1", ".count() <= 2"),
        ],
    );
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    let report = run(&ir);
    let p = report
        .promises
        .iter()
        .find(|p| p.promise == "order-ships-once")
        .expect("the promise");
    assert!(
        p.notes
            .iter()
            .any(|n| n.contains("outbox messages") && n.contains("instance bound")),
        "{:?}",
        p.notes
    );
}

/// In a project with a `Decimal` field a promise compares in units of the
/// field, but a count is a number of things: `<= 1` stays one call, and
/// case 38's buggy twin still breaks it.
#[test]
fn a_count_is_not_scaled_in_a_decimal_project() {
    common::require_everystate();
    let dir = edited(
        "decimal",
        "38-job-paid-call",
        "buggy",
        &[(
            "prisma/schema.prisma",
            "  attempts  Int       @default(0)\n",
            "  attempts  Int       @default(0)\n  cost      Decimal   @default(0) @db.Decimal(10, 2)\n",
        )],
    );
    fs::write(
        dir.0.join("anabasis.promises.ts"),
        "import type { Job } from './src/generated/prisma/client.js';\nimport { GeocoderClient } from './src/jobs/geocoder.client.js';\nimport { calls, promise } from './anabasis.js';\n\npromise<Job>('p', (j) => j.cost.gte(0) && calls(GeocoderClient.prototype.geocode, (c) => c.jobId === j.id) <= 1);\n",
    )
    .expect("write the promises");
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(verdict(&run(&ir), "p").0, Verdict::Violated);
}
