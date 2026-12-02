//! What in-memory writes and calls the extractor cannot follow may change.
//!
//! A write that names no property (`target[key] = v`, `Object.assign`) puts
//! in doubt only the object it writes into (#120), and a value handed to
//! unknown code only what lies below it (#124). Each test edits the fixed
//! twin of a corpus case so that the write or the call really can reach the
//! read: the read must be distrusted again, or the extractor trusted a value
//! code may have changed (a false pass). Each was seen failing with its rule
//! broken.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project, edit};
use serde_json::Value;

const BOOKINGS: &str = "120-booking-unrelated-writes";
const PAYMENTS: &str = "124-payment-logged-cas";

/// The `if` that tests the status the deposit webhook read.
const CONFIRM_TEST: &str = "src/bookings/bookings.service.ts:36:7";
/// The call of the client subclass's `transaction` in `confirm`.
const CONFIRM_TX: &str = "src/bookings/bookings.service.ts:33:27";
/// The read of `advance`.
const ADVANCE_READ: &str = "src/payments/payments.service.ts:22:27";

fn fixed(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(case)
        .join("fixed")
}

/// The IR extracted from a copy of the fixed twin of `case`, after `change`.
fn ir_after(case: &str, name: &str, change: impl FnOnce(&Path)) -> Value {
    let dir = TempDir::new(name);
    copy_project(&fixed(case), &dir.0);
    change(&dir.0);
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    serde_json::to_value(ir).expect("the IR serializes")
}

/// Every object in `v` whose `at` is `at`.
fn ops_at<'v>(v: &'v Value, at: &str, out: &mut Vec<&'v Value>) {
    match v {
        Value::Object(o) => {
            if o.get("at").and_then(Value::as_str) == Some(at) {
                out.push(v);
            }
            o.values().for_each(|v| ops_at(v, at, out));
        }
        Value::Array(items) => items.iter().for_each(|v| ops_at(v, at, out)),
        _ => {}
    }
}

/// The first op at `at` in the process `process`.
fn op_at<'v>(ir: &'v Value, process: &str, at: &str) -> Option<&'v Value> {
    let process = ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == process)?;
    let mut found = Vec::new();
    ops_at(&process["body"], at, &mut found);
    found.first().copied()
}

/// The condition of the deposit webhook's status test, when the extractor
/// trusts the status it read.
fn trusted_test(ir: &Value) -> bool {
    op_at(ir, "WebhooksController.deposit", CONFIRM_TEST)
        .is_some_and(|op| op["cond"] == serde_json::json!({"status": "held", "not_in": ["HELD"]}))
}

/// The row the webhook's `advance` reads.
fn advance_row(ir: &Value) -> &Value {
    &op_at(ir, "WebhooksController.handle", ADVANCE_READ).expect("the read")["row"]["id"]
}

fn uncovered(ir: &Value) -> Vec<&str> {
    ir["uncovered"]
        .as_array()
        .expect("uncovered")
        .iter()
        .filter_map(|u| u["at"].as_str())
        .collect()
}

fn add_file(root: &Path, path: &str, text: &str) {
    fs::write(root.join(path), text).unwrap_or_else(|e| panic!("{path}: {e}"));
}

/// The fixed twin as it is: the writes into new objects, into `this` of
/// unrelated classes, and the field it logs change nothing it reads.
#[test]
fn the_fixed_twins_read_what_they_test() {
    let ir = ir_after(BOOKINGS, "aliases-bookings", |_| {});
    assert!(trusted_test(&ir));
    assert!(uncovered(&ir).is_empty(), "{:?}", uncovered(&ir));
    let ir = ir_after(PAYMENTS, "aliases-payments", |_| {});
    assert_eq!(advance_row(&ir), "event.paymentId");
}

/// A write that names no property, into an object that may be the booking
/// the webhook read, anywhere in the project: the status it tests is not
/// trusted (the test is opaque, or the transaction is not followed).
#[test]
fn a_write_that_can_reach_the_read_distrusts_it() {
    for (name, text) in [
        (
            "param",
            "export function put(target: Record<string, unknown>, key: string, value: unknown) {\n  target[key] = value;\n}\n",
        ),
        (
            "assign-param",
            "export function merge(target: object, patch: object) {\n  Object.assign(target, patch);\n}\n",
        ),
        (
            "reassigned",
            "export function put(rows: Record<string, unknown>[], key: string) {\n  let bag: Record<string, unknown> = {};\n  bag = rows[0] ?? bag;\n  bag[key] = 1;\n}\n",
        ),
        (
            "through-a-new-object",
            "export function put(target: Record<string, unknown>, key: string) {\n  const holder = { target };\n  holder.target[key] = 1;\n}\n",
        ),
        (
            "proxy",
            "export function put(target: Record<string, unknown>, key: string) {\n  const view = new Proxy(target, {});\n  view[key] = 1;\n}\n",
        ),
        (
            "new-object-of",
            "export function put(target: object, key: string) {\n  const same = new Object(target) as Record<string, unknown>;\n  same[key] = 1;\n}\n",
        ),
        (
            "an-import",
            "import { groupBy } from './collections.js';\nexport function put(key: string) {\n  (groupBy as unknown as Record<string, unknown>)[key] = 1;\n}\n",
        ),
        (
            "this-outside-a-class",
            "export function fill(this: object, init: object) {\n  Object.assign(this, init);\n}\n",
        ),
        (
            "swap-of-a-param",
            "export function swap(items: unknown[], i: number, j: number) {\n  [items[i], items[j]] = [items[j], items[i]];\n}\n",
        ),
        (
            "writer-as-a-value",
            "export const assign = Object.assign;\n",
        ),
        (
            "reflect",
            "export function put(target: object, key: string) {\n  Reflect.set(target, key, 1);\n}\n",
        ),
    ] {
        let ir = ir_after(BOOKINGS, &format!("aliases-120-{name}"), |root| {
            add_file(root, "src/common/patch.ts", text);
        });
        assert!(!trusted_test(&ir), "{name}");
    }
}

/// `this` of the client's subclass, or of a class in its line, handed to
/// code that may write any field: its methods are no longer followed.
#[test]
fn this_of_the_client_handed_out_loses_its_methods() {
    const HOOK: &str = "  async onModuleDestroy(): Promise<void> {\n";
    for (name, method) in [
        (
            "assign",
            "  configure(init: object): void {\n    Object.assign(this, init);\n  }\n\n",
        ),
        (
            "computed-key",
            "  set(key: string, value: unknown): void {\n    (this as Record<string, unknown>)[key] = value;\n  }\n\n",
        ),
        (
            "handed-to-a-call",
            "  register(registry: { add(client: object): void }): void {\n    registry.add(this);\n  }\n\n",
        ),
    ] {
        let ir = ir_after(BOOKINGS, &format!("aliases-client-{name}"), |root| {
            edit(
                &root.join("src/prisma/prisma.service.ts"),
                HOOK,
                &format!("{method}{HOOK}"),
            );
        });
        assert!(
            uncovered(&ir).contains(&CONFIRM_TX),
            "{name}: {:?}",
            uncovered(&ir)
        );
    }
    // A subclass of the client's subclass whose `this` is handed out: the
    // client the container injects may be one.
    let ir = ir_after(BOOKINGS, "aliases-client-subclass", |root| {
        add_file(
            root,
            "src/prisma/replica.service.ts",
            "import { PrismaService } from './prisma.service.js';\nexport class ReplicaService extends PrismaService {\n  label = 'replica';\n  constructor(init: object) {\n    super();\n    Object.assign(this, init);\n  }\n}\n",
        );
    });
    assert!(
        uncovered(&ir).contains(&CONFIRM_TX),
        "subclass: {:?}",
        uncovered(&ir)
    );
}

/// The whole input handed to code the extractor cannot follow: every name
/// through it is unknown, and the compare-and-set anchors nothing.
#[test]
fn the_whole_input_handed_out_loses_its_names() {
    for (name, log) in [
        (
            "object",
            "this.logger.log({ msg: 'provider event', event });",
        ),
        ("plain", "this.logger.log(event);"),
        ("array", "this.logger.log([event.type, event]);"),
    ] {
        let ir = ir_after(PAYMENTS, &format!("aliases-124-{name}"), |root| {
            edit(
                &root.join("src/webhooks/webhooks.controller.ts"),
                "this.logger.log({ msg: 'provider event', paymentId: event.paymentId, type: event.type });",
                log,
            );
        });
        assert_eq!(advance_row(&ir), "?", "{name}");
    }
}
