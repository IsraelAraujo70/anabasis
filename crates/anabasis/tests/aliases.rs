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
/// The table test of `advance`.
const ADVANCE_TEST: &str = "src/payments/payments.service.ts:23:5";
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

/// A write that names no property, into an object that may be the row the
/// webhook read, anywhere in the project: the status it tests is not trusted
/// (the test is opaque, or the transaction around it is not followed).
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
        (
            "reflect-receiver",
            "export function put(target: object, key: string) {\n  Reflect.set({}, key, 1, target);\n}\n",
        ),
        (
            "this-computed-outside-a-class",
            "export function put(this: Record<string, unknown>, key: string) {\n  this[key] = 1;\n}\n",
        ),
        (
            "class-method-called-on-another-object",
            "export class Patcher {\n  set(key: string, value: unknown) {\n    (this as Record<string, unknown>)[key] = value;\n  }\n}\nexport function put(target: object, key: string) {\n  new Patcher().set.call(target, key, 1);\n}\n",
        ),
        (
            "class-method-bound-to-another-object",
            "export class Patcher {\n  fill(init: object) {\n    Object.assign(this, init);\n  }\n}\nexport function put(target: object) {\n  return new Patcher().fill.bind(target);\n}\n",
        ),
        (
            "class-method-through-reflect-apply",
            "export class Patcher {\n  fill(init: object) {\n    Object.assign(this, init);\n  }\n}\nexport function put(target: object) {\n  Reflect.apply(new Patcher().fill, target, [{}]);\n}\n",
        ),
        (
            "call-taken-as-a-value",
            "export class Patcher {\n  fill(init: object) {\n    Object.assign(this, init);\n  }\n}\nexport const invoke = Function.prototype.call;\n",
        ),
        (
            "method-of-another-class-called-with-this",
            "class Mixin {\n  copy(src: object) {\n    Object.assign(this, src);\n  }\n}\nexport class Options {\n  init(src: object) {\n    Mixin.prototype.copy.call(this, src);\n  }\n}\n",
        ),
        (
            "method-copied-into-a-field",
            "class Helper {\n  patch(key: string, value: unknown) {\n    (this as Record<string, unknown>)[key] = value;\n  }\n}\nexport class Options {\n  patch = Helper.prototype.patch;\n}\n",
        ),
        (
            "constructor-under-a-parent-that-returns",
            "class Base {\n  constructor(target: object) {\n    return target;\n  }\n}\nexport class Patcher extends Base {\n  constructor(target: object, key: string) {\n    super(target);\n    (this as unknown as Record<string, unknown>)[key] = 1;\n  }\n}\n",
        ),
        (
            "parameter-decorator",
            "declare function Tag(value: unknown): ParameterDecorator;\nexport function make(this: Record<string, unknown>, key: string) {\n  class Local {\n    constructor(@Tag((this[key] = 1)) _x: unknown) {}\n  }\n  return Local;\n}\n",
        ),
        (
            "computed-key-of-a-class-in-a-function",
            "export function put(this: object, init: object) {\n  class Local {\n    [Object.assign(this, init) ? 'a' : 'b'] = 1;\n  }\n  return Local;\n}\n",
        ),
    ] {
        let ir = ir_after(BOOKINGS, &format!("aliases-120-{name}"), |root| {
            add_file(root, "src/common/patch.ts", text);
        });
        assert!(!trusted_test(&ir), "{name}");
        // The same write in a project with no client subclass method on the
        // way: the status test itself is opaque.
        let ir = ir_after(PAYMENTS, &format!("aliases-120-on-124-{name}"), |root| {
            add_file(
                root,
                "src/payments/patch.ts",
                text.replace("./collections.js", "./payments.service.js")
                    .replace("groupBy", "PaymentsService")
                    .as_str(),
            );
        });
        let test = op_at(&ir, "WebhooksController.handle", ADVANCE_TEST).expect("the table test");
        assert_eq!(test["cond"], "opaque", "{name} on {PAYMENTS}");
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
        (
            "computed-key-of-a-local-class",
            "  configure(init: object) {\n    class Local {\n      [Object.assign(this, init) ? 'a' : 'b'] = 1;\n    }\n    return Local;\n  }\n\n",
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
    // Another class's method run on the client.
    let ir = ir_after(BOOKINGS, "aliases-client-call", |root| {
        add_file(
            root,
            "src/prisma/bootstrap.ts",
            "import type { PrismaService } from './prisma.service.js';\nexport class Options {\n  patch(init: object) {\n    Object.assign(this, init);\n  }\n}\nexport function bootstrap(prisma: PrismaService) {\n  new Options().patch.call(prisma, { transaction: () => undefined });\n}\n",
        );
    });
    assert!(
        uncovered(&ir).contains(&CONFIRM_TX),
        "call: {:?}",
        uncovered(&ir)
    );
    // Another subclass of the client: the client the container injects may
    // be either.
    let ir = ir_after(BOOKINGS, "aliases-client-sibling", |root| {
        add_file(
            root,
            "src/prisma/other.service.ts",
            "import { PrismaClient } from '../generated/prisma/client.js';\nexport class OtherPrisma extends PrismaClient {\n  constructor() {\n    super();\n    Object.assign(this, { transaction: () => undefined });\n  }\n}\n",
        );
    });
    assert!(
        uncovered(&ir).contains(&CONFIRM_TX),
        "sibling: {:?}",
        uncovered(&ir)
    );
    // A subclass whose parent is what a mixin returns.
    let ir = ir_after(BOOKINGS, "aliases-client-mixin", |root| {
        add_file(
            root,
            "src/prisma/replica.service.ts",
            "import { PrismaService } from './prisma.service.js';\nfunction measured<T extends new (...args: any[]) => object>(Base: T) {\n  return class extends Base {};\n}\nconst Measured = measured(PrismaService);\nexport class ReplicaService extends Measured {\n  constructor(init: object) {\n    super();\n    Object.assign(this, init);\n  }\n}\n",
        );
    });
    assert!(
        uncovered(&ir).contains(&CONFIRM_TX),
        "mixin: {:?}",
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
        // A method stored on the input runs with it as `this`.
        (
            "method-of-the-input",
            "(event as unknown as { touch(): void }).touch();",
        ),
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

/// A field of a read that is an object (a `Decimal`) handed to code the
/// extractor cannot follow may be changed in place: the test on it is not
/// trusted.
#[test]
fn a_field_object_handed_out_is_not_trusted() {
    let ir = ir_after("27-wallet-decimal", "aliases-decimal", |root| {
        let service = root.join("src/wallets/wallets.service.ts");
        edit(
            &service,
            "      if (wallet.balance.lt(value)) {",
            "      audit(wallet.balance);\n      if (wallet.balance.lt(value)) {",
        );
        let text = fs::read_to_string(&service).expect("wallets.service.ts");
        fs::write(
            &service,
            format!("import {{ audit }} from 'audit-trail';\n{text}"),
        )
        .expect("wallets.service.ts");
    });
    let test = op_at(
        &ir,
        "WalletsController.withdraw",
        "src/wallets/wallets.service.ts:38:7",
    )
    .expect("the balance test");
    assert_eq!(test["cond"], "opaque");
}

/// A field of an input handed out may be an object changed in place: it
/// still names a row, but not a number.
#[test]
fn an_input_field_handed_out_is_no_number() {
    let ir = ir_after("27-wallet-decimal", "aliases-input-number", |root| {
        let service = root.join("src/wallets/wallets.service.ts");
        edit(
            &service,
            "  async withdraw(id: string, amount: string) {\n",
            "  async withdraw(id: string, amount: string) {\n    audit(amount);\n",
        );
        let text = fs::read_to_string(&service).expect("wallets.service.ts");
        fs::write(
            &service,
            format!("import {{ audit }} from 'audit-trail';\n{text}"),
        )
        .expect("wallets.service.ts");
    });
    let test = op_at(
        &ir,
        "WalletsController.withdraw",
        "src/wallets/wallets.service.ts:38:7",
    )
    .expect("the balance test");
    assert!(
        !test["cond"].to_string().contains("body.amount"),
        "{}",
        test["cond"]
    );
}

/// A time field of a read handed out may be changed in place: the lease test
/// on it is not trusted.
#[test]
fn a_time_field_handed_out_is_not_trusted() {
    let ir = ir_after("40-job-lease", "aliases-time", |root| {
        let service = root.join("src/jobs/jobs.service.ts");
        edit(
            &service,
            "    const leasedAt = job.leasedAt?.getTime() ?? 0;\n",
            "    if (job.leasedAt) audit(job.leasedAt);\n    const leasedAt = job.leasedAt?.getTime() ?? 0;\n",
        );
        let text = fs::read_to_string(&service).expect("jobs.service.ts");
        fs::write(
            &service,
            format!("import {{ audit }} from 'audit-trail';\n{text}"),
        )
        .expect("jobs.service.ts");
    });
    let mut found = Vec::new();
    ops_at(
        &ir["processes"],
        "src/jobs/jobs.service.ts:34:5",
        &mut found,
    );
    assert!(!found.is_empty(), "the lease test");
    for test in found {
        assert!(
            !test["cond"].to_string().contains("elapsed"),
            "{}",
            test["cond"]
        );
    }
}

/// A field of a class whose `this` is written by a property that is data in
/// a constructor, its own or a parent's (also through a mixin), is not what
/// it starts with.
#[test]
fn a_field_written_in_a_constructor_is_not_trusted() {
    const SERVICE: &str = "src/bookings/bookings.service.ts";
    const FIELD: &str =
        "export class BookingsService {\n  private readonly from = BookingStatus.HELD;\n\n";
    for (name, class, ctor_body, extra, trusted) in [
        // Nothing writes it: the test on it is the status test.
        ("control", FIELD.to_owned(), "  ) {}", "", true),
        (
            "own",
            FIELD.to_owned(),
            "  ) {\n    Object.assign(this, {});\n  }",
            "",
            false,
        ),
        (
            "parent-through-a-mixin",
            FIELD.replace(
                "export class BookingsService {",
                "export class BookingsService extends Mixed {",
            ),
            "  ) {\n    super({});\n  }",
            "class Defaults {\n  constructor(init: object) {\n    Object.assign(this, init);\n  }\n}\nfunction withLabel<T extends new (...args: any[]) => object>(Base: T) {\n  return Base;\n}\nconst Mixed = withLabel(Defaults);\n",
            false,
        ),
    ] {
        let ir = ir_after(BOOKINGS, &format!("aliases-field-{name}"), |root| {
            let service = root.join(SERVICE);
            edit(
                &service,
                "export class BookingsService {\n",
                &format!("{extra}{class}"),
            );
            if ctor_body != "  ) {}" {
                edit(&service, "  ) {}", ctor_body);
            }
            edit(
                &service,
                "if (held.status !== BookingStatus.HELD) {",
                "if (held.status !== this.from) {",
            );
        });
        let tests: Vec<String> = find_ifs(&ir["processes"]);
        assert_eq!(
            tests.iter().any(|c| c.contains("\"held\"")),
            trusted,
            "{name}: {tests:?}"
        );
    }
}

/// `this` handed out or written by a dynamic key in an ordinary method of an
/// unrelated class (`onModuleInit() { bus.subscribe(this.handle.bind(this)) }`,
/// `register(this)`, `Object.assign(this, ...)`, `this[k] = v`) leaves the
/// client subclass's methods followed and row reads trusted (#130).
#[test]
fn ordinary_method_this_of_unrelated_class_keeps_client_and_reads_trusted() {
    for (name, text) in [
        (
            "on-module-init-bind",
            "import { Injectable, type OnModuleInit } from '@nestjs/common';\n\
             import type { EventBus } from 'event-bus';\n\
             @Injectable()\n\
             export class EventsConsumer implements OnModuleInit {\n\
               constructor(private readonly bus: EventBus) {}\n\
               onModuleInit() { this.bus.subscribe(this.handle.bind(this)); }\n\
               handle(_e: unknown) {}\n\
             }\n",
        ),
        (
            "ordinary-method-register",
            "declare function register(x: object): void;\n\
             export class Worker {\n\
               start() { register(this); }\n\
             }\n",
        ),
        (
            "ordinary-method-assign-and-computed",
            "export class Settings {\n\
               configure(init: object) { Object.assign(this, init); }\n\
               set(key: string, value: unknown) { (this as Record<string, unknown>)[key] = value; }\n\
             }\n",
        ),
    ] {
        let ir = ir_after(BOOKINGS, &format!("aliases-130-{name}"), |root| {
            add_file(root, "src/common/unrelated_method.ts", text);
        });
        assert!(trusted_test(&ir), "{name}");
        assert!(uncovered(&ir).is_empty(), "{name}: {:?}", uncovered(&ir));
    }
}

/// The conditions of every `if` in `v`, as JSON text.
fn find_ifs(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(o) => {
                if o.get("op").and_then(Value::as_str) == Some("if") {
                    out.push(o["cond"].to_string());
                }
                o.values().for_each(|v| walk(v, out));
            }
            Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}
