//! Precision and adversarial soundness tests for ordinary-method `this`
//! scoping (#130).
//!
//! Verifies both sides of the contract:
//! 1. Production shapes — `onModuleInit() { this.bus.subscribe(this.handle.bind(this)); }`,
//!    `register(this)`, `Object.assign(this, init)`, and dynamic `this[k] = v`
//!    in ordinary methods of unrelated classes (including alongside `ambientDb`
//!    proxies and `PrismaClient` subclasses with `runTransaction`) — leave
//!    client subclass methods followed and row/Date/unrelated-field reads
//!    trusted, while still distrusting fields of that class's own hierarchy.
//! 2. Every adversarial `this`-escape channel (rebinders, `thisArg` channels,
//!    method-value extraction, destructuring, computed calls/reads, prototype
//!    manipulation, unguarded `Proxy`, returning-constructor subclasses,
//!    custom decorators, `eval`/`with`/`Function`, nested `function`, static/
//!    getter/computed methods, and `.bind` patching) fails closed and distrusts
//!    reads and/or client subclass methods.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project, edit};
use serde_json::Value;

const BOOKINGS: &str = "120-booking-unrelated-writes";
const SUBCLASS_TX: &str = "98-payment-client-subclass-tx";
const PAYMENTS_CAS: &str = "124-payment-logged-cas";
const LEASE: &str = "40-job-lease";

const CONFIRM_TEST: &str = "src/bookings/bookings.service.ts:36:7";
const CONFIRM_TX: &str = "src/bookings/bookings.service.ts:33:27";
const ADVANCE_TEST: &str = "src/payments/payments.service.ts:23:5";

fn fixed(case: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(case)
        .join("fixed")
}

fn ir_after(case: &str, name: &str, change: impl FnOnce(&Path)) -> Value {
    let dir = TempDir::new(name);
    copy_project(&fixed(case), &dir.0);
    change(&dir.0);
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    serde_json::to_value(ir).expect("the IR serializes")
}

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

fn bookings_trusted(ir: &Value) -> bool {
    op_at(ir, "WebhooksController.deposit", CONFIRM_TEST)
        .is_some_and(|op| op["cond"] == serde_json::json!({"status": "held", "not_in": ["HELD"]}))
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
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
    fs::write(&full, text).unwrap_or_else(|e| panic!("{path}: {e}"));
}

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

/// Precision: real production patterns (`onModuleInit() { bus.subscribe(this.handle.bind(this)) }`,
/// `register(this)`, `Object.assign(this, init)`, `this[k] = v`, safe project
/// base classes, private methods, NestJS metadata decorators, H3 builtin `.call`)
/// in unrelated classes leave client subclass transaction wrappers followed and
/// row / `Date` reads trusted, including alongside `ambientDb` proxies.
#[test]
fn ordinary_method_this_in_unrelated_classes_keeps_client_and_reads_trusted() {
    let safe_modules: &[(&str, &str)] = &[
        (
            "on-module-init-bind-this",
            "import { Injectable, type OnModuleInit } from '@nestjs/common';\n\
             import type { EventBus } from 'event-bus';\n\
             @Injectable()\n\
             export class OrderEventConsumer implements OnModuleInit {\n\
               constructor(private readonly bus: EventBus) {}\n\
               onModuleInit(): void {\n\
                 this.bus.subscribe(this.handle.bind(this));\n\
               }\n\
               private handle(_event: unknown): void {}\n\
             }\n",
        ),
        (
            "on-module-init-register-this",
            "import { Injectable, type OnModuleInit } from '@nestjs/common';\n\
             import type { Registry } from 'worker-registry';\n\
             @Injectable()\n\
             export class WorkerRegistration implements OnModuleInit {\n\
               constructor(private readonly registry: Registry) {}\n\
               onModuleInit(): void {\n\
                 this.registry.register(this);\n\
               }\n\
             }\n",
        ),
        (
            "on-module-init-arrow-and-const-self",
            "import { Injectable, type OnModuleInit } from '@nestjs/common';\n\
             import type { EventBus } from 'event-bus';\n\
             declare function track(x: object): void;\n\
             @Injectable()\n\
             export class HealthProbe implements OnModuleInit {\n\
               constructor(private readonly bus: EventBus) {}\n\
               onModuleInit(): void {\n\
                 const self = this;\n\
                 this.bus.onReady(() => {\n\
                   track(this);\n\
                   track(self);\n\
                 });\n\
               }\n\
             }\n",
        ),
        (
            "ordinary-method-object-assign-and-dynamic-key",
            "export class RuntimeSettings {\n\
               label = 'default';\n\
               configure(init: Partial<RuntimeSettings>): void {\n\
                 Object.assign(this, init);\n\
               }\n\
               setOption(key: string, value: unknown): void {\n\
                 (this as Record<string, unknown>)[key] = value;\n\
               }\n\
               bump(key: string): void {\n\
                 (this as Record<string, number>)[key] += 1;\n\
               }\n\
               clear(key: string): void {\n\
                 delete (this as Record<string, unknown>)[key];\n\
               }\n\
             }\n",
        ),
        (
            "safe-project-base-class-and-subclass",
            "import { Injectable, type OnModuleInit } from '@nestjs/common';\n\
             import type { EventBus } from 'event-bus';\n\
             export class BaseSubscriber implements OnModuleInit {\n\
               constructor(protected readonly bus: EventBus) {}\n\
               onModuleInit(): void {\n\
                 this.bus.subscribe(this.handle.bind(this));\n\
               }\n\
               protected handle(_ev: unknown): void {}\n\
             }\n\
             @Injectable()\n\
             export class BillingSubscriber extends BaseSubscriber {\n\
               override handle(_ev: unknown): void {\n\
                 this.bus.subscribe(this.handle.bind(this));\n\
               }\n\
             }\n",
        ),
        (
            "private-method-self-bind",
            "import { Injectable, type OnModuleInit } from '@nestjs/common';\n\
             import type { EventBus } from 'event-bus';\n\
             @Injectable()\n\
             export class PrivateConsumer implements OnModuleInit {\n\
               constructor(private readonly bus: EventBus) {}\n\
               onModuleInit(): void {\n\
                 this.#setup();\n\
               }\n\
               #setup(): void {\n\
                 this.bus.subscribe(this.#handle.bind(this));\n\
               }\n\
               #handle(_ev: unknown): void {}\n\
             }\n",
        ),
        (
            "nestjs-metadata-method-decorator-and-h3-hasown",
            "import { Injectable, SetMetadata } from '@nestjs/common';\n\
             declare function register(x: object): void;\n\
             @Injectable()\n\
             export class AuditedConsumer {\n\
               @SetMetadata('role', 'worker')\n\
               attach(obj: object, key: string): boolean {\n\
                 register(this);\n\
                 return Object.prototype.hasOwnProperty.call(obj, key);\n\
               }\n\
             }\n",
        ),
        (
            "super-same-method-override-and-constructor-name",
            "import { Injectable, type OnModuleInit } from '@nestjs/common';\n\
             import type { EventBus } from 'event-bus';\n\
             declare class Logger { constructor(name: string); }\n\
             export class BaseConsumer implements OnModuleInit {\n\
               protected readonly logger = new Logger(this.constructor.name);\n\
               constructor(protected readonly bus: EventBus) {}\n\
               onModuleInit(): void {\n\
                 this.bus.subscribe(this.handle.bind(this));\n\
               }\n\
               protected handle(_ev: unknown): void {}\n\
             }\n\
             @Injectable()\n\
             export class ChildConsumer extends BaseConsumer {\n\
               override onModuleInit(): void {\n\
                 super.onModuleInit();\n\
               }\n\
             }\n",
        ),
    ];

    for (name, code) in safe_modules {
        // 1. Bookings (PrismaService.transaction subclass wrapper + held.status)
        let ir_book = ir_after(BOOKINGS, &format!("ord-safe-book-{name}"), |root| {
            add_file(root, "src/common/consumer.ts", code);
        });
        assert!(
            bookings_trusted(&ir_book),
            "{name}: booking held.status unexpectedly distrusted"
        );
        assert!(
            uncovered(&ir_book).is_empty(),
            "{name}: PrismaService.transaction unexpectedly uncovered: {:?}",
            uncovered(&ir_book)
        );

        // 2. Client subclass `runTransaction` + `ambientDb` Proxy (`new Proxy` + `Reflect.get` + `value.bind(client)`)
        let ir_tx = ir_after(SUBCLASS_TX, &format!("ord-safe-tx-{name}"), |root| {
            add_file(root, "src/payments/consumer.ts", code);
        });
        assert!(
            uncovered(&ir_tx).is_empty(),
            "{name}: DatabaseService.runTransaction unexpectedly uncovered alongside ambientDb: {:?}",
            uncovered(&ir_tx)
        );
        let tx_ifs = find_ifs(&ir_tx["processes"]);
        assert!(
            tx_ifs.iter().any(|c| c.contains("\"payment\"")),
            "{name}: payment.status unexpectedly opaque alongside ambientDb: {tx_ifs:?}"
        );

        // 3. Imported const transition table `PAYMENT_PREDECESSORS[to]`
        let ir_cas = ir_after(PAYMENTS_CAS, &format!("ord-safe-cas-{name}"), |root| {
            add_file(root, "src/payments/consumer.ts", code);
        });
        let adv = op_at(&ir_cas, "WebhooksController.handle", ADVANCE_TEST).expect("advance test");
        assert_ne!(
            adv["cond"], "opaque",
            "{name}: PAYMENT_PREDECESSORS[to] read should not poison ordinary-method this"
        );

        // 4. Lease `Date` checks stay intact
        let ir_lease = ir_after(LEASE, &format!("ord-safe-lease-{name}"), |root| {
            add_file(root, "src/jobs/consumer.ts", code);
        });
        let mut lease_ifs = Vec::new();
        ops_at(
            &ir_lease["processes"],
            "src/jobs/jobs.service.ts:32:5",
            &mut lease_ifs,
        );
        assert!(
            !lease_ifs.is_empty()
                && lease_ifs
                    .iter()
                    .any(|op| op["cond"].to_string().contains("elapsed")),
            "{name}: lease Date check unexpectedly poisoned: {lease_ifs:?}"
        );
    }
}

/// Precision + soundness: handing out or dynamically writing `this` in an
/// ordinary method of `BookingsService` (or its base class) still distrusts
/// `BookingsService`'s own fields, while an unrelated class doing the same
/// leaves `BookingsService.from` trusted.
#[test]
fn ordinary_method_this_scopes_field_distrust_to_class_hierarchy() {
    const SERVICE: &str = "src/bookings/bookings.service.ts";
    const FIELD: &str =
        "export class BookingsService {\n  private readonly from = BookingStatus.HELD;\n\n";

    // Unrelated class with `onModuleInit() { this.bus.subscribe(this.handle.bind(this)); }`
    // and `Object.assign(this, init)` leaves `BookingsService.from` trusted.
    let ir_unrelated = ir_after(BOOKINGS, "ord-field-unrelated", |root| {
        let svc = root.join(SERVICE);
        edit(&svc, "export class BookingsService {\n", FIELD);
        edit(
            &svc,
            "if (held.status !== BookingStatus.HELD) {",
            "if (held.status !== this.from) {",
        );
        add_file(
            root,
            "src/common/unrelated_consumer.ts",
            "export class UnrelatedConsumer {\n\
               onModuleInit(bus: { subscribe(fn: () => void): void }) {\n\
                 bus.subscribe(this.handle.bind(this));\n\
               }\n\
               handle() { Object.assign(this, {}); }\n\
             }\n",
        );
    });
    assert!(
        find_ifs(&ir_unrelated["processes"])
            .iter()
            .any(|c| c.contains("\"held\"")),
        "unrelated consumer unexpectedly distrusted BookingsService.from"
    );

    // Same class handing out `this` in an ordinary method MUST distrust `this.from`.
    for (name, extra_method) in [
        (
            "same-class-bind",
            "  onModuleInit(bus: { subscribe(fn: () => void): void }) { bus.subscribe(this.confirm.bind(this)); }\n",
        ),
        (
            "same-class-assign",
            "  configure(init: object) { Object.assign(this, init); }\n",
        ),
        (
            "same-class-computed",
            "  setProp(k: string, v: unknown) { (this as Record<string, unknown>)[k] = v; }\n",
        ),
    ] {
        let ir_same = ir_after(BOOKINGS, &format!("ord-field-{name}"), |root| {
            let svc = root.join(SERVICE);
            edit(
                &svc,
                "export class BookingsService {\n",
                &format!("{FIELD}{extra_method}"),
            );
            edit(
                &svc,
                "if (held.status !== BookingStatus.HELD) {",
                "if (held.status !== this.from) {",
            );
        });
        assert!(
            !find_ifs(&ir_same["processes"])
                .iter()
                .any(|c| c.contains("\"held\"")),
            "{name}: same-class ordinary-method this doubt MUST distrust BookingsService.from"
        );
    }
}

/// Soundness: every adversarial channel by which an ordinary method's `this`
/// could be bound to a foreign object (DB row or unrelated class) MUST fail
/// closed and distrust `row.status` (both on `120` and on `124`).
#[test]
fn adversarial_ordinary_method_this_escapes_fail_closed() {
    let cases: &[(&str, &str)] = &[
        // --- thisArg channels ---
        (
            "foreach-thisarg-method-ref",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(items: object[], row: object) {\n\
               items.forEach(new Patcher().fill, row);\n\
             }\n",
        ),
        (
            "foreach-thisarg-opaque-param",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(items: object[], fn: (x: object) => void, row: object) {\n\
               items.forEach(fn, row);\n\
             }\n",
        ),
        (
            "map-thisarg",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(items: object[], fn: (x: object) => void, row: object) {\n\
               return items.map(fn, row);\n\
             }\n",
        ),
        (
            "array-from-thisarg",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(items: object[], fn: (x: object) => void, row: object) {\n\
               return Array.from(items, fn, row);\n\
             }\n",
        ),
        (
            "array-from-async-thisarg",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(items: object[], fn: (x: object) => void, row: object) {\n\
               return (Array as any).fromAsync(items, fn, row);\n\
             }\n",
        ),
        (
            "array-from-taken-as-value",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export const makeArr = Array.from;\n",
        ),
        (
            "array-from-destructured",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export const { from } = Array;\n",
        ),
        (
            "foreach-spread-args",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(items: object[], args: [any, any]) {\n\
               items.forEach(...args);\n\
             }\n",
        ),
        // --- Method-value extraction & destructuring ---
        (
            "method-extracted-to-local",
            "export class Patcher {\n\
               set(k: string, v: unknown) { (this as Record<string, unknown>)[k] = v; }\n\
             }\n\
             export function grab(p: Patcher) {\n\
               return p.set;\n\
             }\n",
        ),
        (
            "method-destructured-const",
            "export class Patcher {\n\
               set(k: string, v: unknown) { (this as Record<string, unknown>)[k] = v; }\n\
             }\n\
             export function grab(p: Patcher) {\n\
               const { set } = p;\n\
               return set;\n\
             }\n",
        ),
        (
            "method-destructured-assign",
            "export class Patcher {\n\
               set(k: string, v: unknown) { (this as Record<string, unknown>)[k] = v; }\n\
             }\n\
             export function grab(p: Patcher) {\n\
               let set: unknown;\n\
               ({ set } = p);\n\
               return set;\n\
             }\n",
        ),
        (
            "method-sequence-detachment",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(p: Patcher) {\n\
               return (0, p.fill);\n\
             }\n",
        ),
        (
            "method-extracted-via-reflect-get-static",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function grab(p: Patcher) {\n\
               return Reflect.get(p, 'fill');\n\
             }\n",
        ),
        (
            "method-extracted-via-get-own-prop-descriptor",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function grab(p: Patcher) {\n\
               return Object.getOwnPropertyDescriptor(p, 'fill');\n\
             }\n",
        ),
        (
            "method-extracted-via-get-own-prop-descriptors",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function grab(p: Patcher) {\n\
               return Object.getOwnPropertyDescriptors(p);\n\
             }\n",
        ),
        (
            "private-method-extracted",
            "export class Patcher {\n\
               #fill(init: object) { Object.assign(this, init); }\n\
               leak() { return this.#fill; }\n\
             }\n",
        ),
        (
            "super-method-extracted",
            "class Base {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export class Sub extends Base {\n\
               leak() { return super.fill; }\n\
             }\n",
        ),
        // --- Rebinders (bracket, destructuring, H1 abuse) ---
        (
            "bracket-call-rebinder",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(fn: any, target: object) {\n\
               fn['call'](target, {});\n\
             }\n",
        ),
        (
            "destructured-call-rebinder",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export const { call } = Function.prototype;\n",
        ),
        (
            "reflect-apply-destructured",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export const { apply } = Reflect;\n",
        ),
        (
            "h1-abuse-injected-fn-bind-this",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export class Holder {\n\
               constructor(private readonly fn: Function) {}\n\
               run() { return this.fn.bind(this); }\n\
             }\n",
        ),
        (
            "h1-abuse-bind-other-target",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
               rebind(other: object) { return this.fill.bind(other); }\n\
             }\n",
        ),
        (
            "h1-abuse-bind-spread",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
               rebind(args: [object]) { return this.fill.bind(...args); }\n\
             }\n",
        ),
        (
            "h1-abuse-bind-prop-overwritten",
            "export class Patcher {\n\
               onInit(bus: { sub(fn: () => void): void }) { bus.sub(this.fill.bind(this)); }\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function patchBind(fn: any, custom: any) {\n\
               fn.bind = custom;\n\
             }\n",
        ),
        (
            "h1-abuse-bind-prop-overwritten-via-assign",
            "export class Patcher {\n\
               onInit(bus: { sub(fn: () => void): void }) { bus.sub(this.fill.bind(this)); }\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function patchBind(fn: any, custom: any) {\n\
               Object.assign(fn, { bind: custom });\n\
             }\n",
        ),
        // --- Computed calls & dynamic computed reads ---
        (
            "computed-call-row-name",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(row: any, name: string) {\n\
               row[name]();\n\
             }\n",
        ),
        (
            "dynamic-computed-read-non-plain",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function pick(obj: any, key: string) {\n\
               return obj[key];\n\
             }\n",
        ),
        (
            "computed-destructuring",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function grab(obj: any, key: string) {\n\
               const { [key]: fn } = obj;\n\
               return fn;\n\
             }\n",
        ),
        // --- Prototype manipulation & unguarded Proxy / H2 abuse ---
        (
            "prototype-bare-escape",
            "declare function ext(proto: object, row: object): void;\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function attach(row: object) {\n\
               ext(Patcher.prototype, row);\n\
             }\n",
        ),
        (
            "get-prototype-of-escape",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function proto(p: Patcher) {\n\
               return Object.getPrototypeOf(p);\n\
             }\n",
        ),
        (
            "set-prototype-of-this",
            "export class Patcher {\n\
               hijack(proto: object) { Object.setPrototypeOf(this, proto); }\n\
             }\n",
        ),
        (
            "unguarded-proxy-external-handler",
            "declare function makeHandler(row: object): ProxyHandler<object>;\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function wrap(row: object) {\n\
               return new Proxy(new Patcher(), makeHandler(row));\n\
             }\n",
        ),
        (
            "proxy-returning-unbound-method",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function wrap(target: object) {\n\
               return new Proxy(target, {\n\
                 get(t, k) {\n\
                   const v: unknown = Reflect.get(t, k);\n\
                   return v;\n\
                 },\n\
               });\n\
             }\n",
        ),
        (
            "h2-abuse-mutated-client",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function wrap(target: object, row: object) {\n\
               return new Proxy(target, {\n\
                 get(t, k) {\n\
                   let client: object = t;\n\
                   const value: unknown = Reflect.get(client, k);\n\
                   client = row;\n\
                   return typeof value === 'function' ? value.bind(client) : value;\n\
                 },\n\
               });\n\
             }\n",
        ),
        (
            "h2-abuse-mismatched-bind-target",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function wrap(target: object, row: object) {\n\
               return new Proxy(target, {\n\
                 get(t, k) {\n\
                   const value: unknown = Reflect.get(t, k);\n\
                   return typeof value === 'function' ? value.bind(row) : value;\n\
                 },\n\
               });\n\
             }\n",
        ),
        (
            "h2-abuse-reflect-get-3-args",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function wrap(target: object, row: object) {\n\
               return new Proxy(target, {\n\
                 get(t, k) {\n\
                   const value: unknown = Reflect.get(t, k, row);\n\
                   return typeof value === 'function' ? value.bind(t) : value;\n\
                 },\n\
               });\n\
             }\n",
        ),
        (
            "h2-abuse-leaked-value",
            "declare function leak(x: unknown): void;\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function wrap(target: object) {\n\
               return new Proxy(target, {\n\
                 get(t, k) {\n\
                   const value: unknown = Reflect.get(t, k);\n\
                   leak(value);\n\
                   return typeof value === 'function' ? value.bind(t) : value;\n\
                 },\n\
               });\n\
             }\n",
        ),
        // --- Returning-constructor inheritance & super.m() ---
        (
            "returning-ctor-base-super-method",
            "class Base {\n\
               constructor(target: object) { return target; }\n\
               set(k: string, v: unknown) { (this as Record<string, unknown>)[k] = v; }\n\
             }\n\
             export class Sub extends Base {\n\
               constructor(target: object, k: string, v: unknown) {\n\
                 super(target);\n\
                 super.set(k, v);\n\
               }\n\
             }\n",
        ),
        (
            "two-hop-returning-ctor-subclass-super-method",
            "class Base {\n\
               set(k: string, v: unknown) { (this as Record<string, unknown>)[k] = v; }\n\
             }\n\
             class Mid extends Base {\n\
               constructor(target: object) { super(); return target; }\n\
             }\n\
             export class Leaf extends Mid {\n\
               constructor(target: object, k: string, v: unknown) {\n\
                 super(target);\n\
                 super.set(k, v);\n\
               }\n\
             }\n",
        ),
        (
            "dynamic-mixin-heritage",
            "class Base {\n\
               set(k: string, v: unknown) { (this as Record<string, unknown>)[k] = v; }\n\
             }\n\
             function wrap<T extends new (...args: any[]) => object>(B: T) { return B; }\n\
             export class Sub extends wrap(Base) {}\n",
        ),
        // --- Custom decorators & dynamic code execution ---
        (
            "custom-class-decorator",
            "declare function Replace(target: unknown): any;\n\
             @Replace\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n",
        ),
        (
            "custom-method-decorator",
            "declare function Hijack(): MethodDecorator;\n\
             export class Patcher {\n\
               @Hijack()\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n",
        ),
        (
            "custom-param-decorator-on-method",
            "declare function Hijack(): ParameterDecorator;\n\
             export class Patcher {\n\
               fill(@Hijack() init: object) { Object.assign(this, init); }\n\
             }\n",
        ),
        (
            "indirect-eval",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(code: string) {\n\
               return (0, eval)(code);\n\
             }\n",
        ),
        (
            "function-constructor",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(code: string) {\n\
               return new Function(code);\n\
             }\n",
        ),
        (
            "constructor-call-dynamic",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(fn: Function, code: string) {\n\
               return fn.constructor(code)();\n\
             }\n",
        ),
        // --- Non-eligible method kinds ---
        (
            "nested-regular-function-inside-ordinary-method",
            "export class Patcher {\n\
               run(init: object) {\n\
                 return function (this: object) {\n\
                   Object.assign(this, init);\n\
                 };\n\
               }\n\
             }\n",
        ),
        (
            "static-method-object-assign-this",
            "export class Patcher {\n\
               static fill(init: object) { Object.assign(this, init); }\n\
             }\n",
        ),
        (
            "getter-object-assign-this",
            "export class Patcher {\n\
               get bad() { Object.assign(this, {}); return 1; }\n\
             }\n",
        ),
        (
            "computed-name-method",
            "const SYM = Symbol('fill');\n\
             export class Patcher {\n\
               [SYM](init: object) { Object.assign(this, init); }\n\
             }\n",
        ),
        (
            "static-field-write-on-rebound-method",
            "export class Patcher {\n\
               flip() { (this as { status: string }).status = 'PAID'; }\n\
             }\n\
             export function run(row: object) {\n\
               new Patcher().flip.call(row);\n\
             }\n",
        ),
        // --- Round 1 adversarial soundness regressions (F1-F10) ---
        (
            "r1-f1-super-different-method-forwarding",
            "class Base {\n\
               inner(init: object) { Object.assign(this, init); }\n\
             }\n\
             export class Sub extends Base {\n\
               outer(init: object) { super.inner(init); }\n\
             }\n\
             export const leaked = new Sub().outer;\n",
        ),
        (
            "r1-f1-object-literal-proto-super",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               const h = {\n\
                 __proto__: new Patcher(),\n\
                 outer(init: object) { super.fill(init); },\n\
               };\n\
               row.go = h.outer;\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f2-set-prototype-of-fresh-plain",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function leak() {\n\
               const o: any = {};\n\
               Object.setPrototypeOf(o, new Patcher());\n\
               return o.fill;\n\
             }\n",
        ),
        (
            "r1-f2-set-prototype-of-row-direct-call",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               Object.setPrototypeOf(row, new Patcher());\n\
               row.fill({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f2-fresh-plain-computed-proto-write",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function leak(key: string) {\n\
               const o: any = {};\n\
               o[key] = new Patcher();\n\
               return o.fill;\n\
             }\n",
        ),
        (
            "r1-f2-object-create-non-null",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               const o: any = Object.create(new Patcher());\n\
               row.go = o.fill;\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f3-arrow-constructor-read",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: object) {\n\
               const F: any = (() => {}).constructor;\n\
               F('P', 'r', 'P.prototype.fill.call(r, { status: \"PAID\" })')(Patcher, row);\n\
             }\n",
        ),
        (
            "r1-f3-alias-function-global",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: object) {\n\
               const F = Function;\n\
               F('P', 'r', 'P.prototype.fill.call(r, { status: \"PAID\" })')(Patcher, row);\n\
             }\n",
        ),
        (
            "r1-f3-globalthis-function",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: object) {\n\
               (globalThis as any).Function('P', 'r', 'P.prototype.fill.call(r, { status: \"PAID\" })')(Patcher, row);\n\
             }\n",
        ),
        (
            "r1-f3-alias-reflect-global",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               const R = Reflect;\n\
               row.go = R.get(new Patcher(), 'fill');\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f3-nested-destructure-reflect",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               const [{ get }] = [Reflect];\n\
               row.go = get(new Patcher(), 'fill');\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f3-alias-object-global",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               const O = Object;\n\
               O.setPrototypeOf(row, new Patcher());\n\
               row.fill({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f3-alias-proxy-global",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(target: object, handler: ProxyHandler<object>) {\n\
               const P = Proxy;\n\
               return new P(target, handler);\n\
             }\n",
        ),
        (
            "r1-f3-globalthis-proxy",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(target: object, handler: ProxyHandler<object>) {\n\
               return new (globalThis as any).Proxy(target, handler);\n\
             }\n",
        ),
        (
            "r1-f4-standalone-h2-function-constructor",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: object) {\n\
               const f = () => {};\n\
               const value: any = Reflect.get(f, 'constructor');\n\
               const F = typeof value === 'function' ? value.bind(f) : value;\n\
               F('P', 'r', 'P.prototype.fill.call(r, { status: \"PAID\" })')(Patcher, row);\n\
             }\n",
        ),
        (
            "r1-f4-standalone-h2-call-rebinder",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function rebind(fn: Function, row: object) {\n\
               const value: any = Reflect.get(fn, 'call');\n\
               const callOn = typeof value === 'function' ? value.bind(fn) : value;\n\
               callOn(row, { status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f4-proxy-h2-crafted-key",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function wrap(target: object) {\n\
               const key = 'constructor';\n\
               return new Proxy(target, {\n\
                 get(t, _k) {\n\
                   const value: any = Reflect.get(t, key);\n\
                   return typeof value === 'function' ? value.bind(t) : value;\n\
                 },\n\
               });\n\
             }\n",
        ),
        (
            "r1-f5-custom-property-decorator",
            "declare function Hijack(): PropertyDecorator;\n\
             export class Patcher {\n\
               @Hijack()\n\
               tag!: string;\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n",
        ),
        (
            "r1-f5-custom-ctor-param-decorator",
            "declare function Hijack(): ParameterDecorator;\n\
             export class Patcher {\n\
               constructor(@Hijack() _x: any) {}\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n",
        ),
        (
            "r1-f5-custom-sibling-method-decorator",
            "declare function Hijack(): MethodDecorator;\n\
             export class Patcher {\n\
               @Hijack()\n\
               other() {}\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n",
        ),
        (
            "r1-f5-custom-subclass-property-decorator",
            "declare function Hijack(): PropertyDecorator;\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export class Sub extends Patcher {\n\
               @Hijack()\n\
               tag!: string;\n\
             }\n",
        ),
        (
            "r1-f6-infinity-method-overflow",
            "export class Patcher {\n\
               Infinity(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function leak() {\n\
               let i = 1e308;\n\
               i += 1e308;\n\
               return (new Patcher() as any)[i];\n\
             }\n",
        ),
        (
            "r1-f6-undefined-method-var-hoist",
            "export class Patcher {\n\
               undefined(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               row.go = (new Patcher() as any)[i];\n\
               var i = 0;\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f7-process-env-monkey-patch",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function leak() {\n\
               (process as any).env = new Patcher();\n\
               return (process.env as any).fill;\n\
             }\n",
        ),
        (
            "r1-f7-object-freeze-monkey-patch",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               (Object as any).freeze = () => new Patcher();\n\
               const M: any = Object.freeze({});\n\
               row.go = M.fill;\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r1-f8-h1-method-overwritten-in-ctor",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export class Holder {\n\
               fn(_init: object) {}\n\
               constructor(f: Function) {\n\
                 (this as any).fn = f;\n\
               }\n\
               run(init: object) {\n\
                 return this.fn.bind(this)(init);\n\
               }\n\
             }\n",
        ),
        (
            "r1-f8-h1-method-shadowed-by-subclass-param-prop",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             class Base {\n\
               fn(_init: object) {}\n\
               run() { return this.fn.bind(this); }\n\
             }\n\
             export class Sub extends Base {\n\
               constructor(public fn: any) { super(); }\n\
             }\n",
        ),
        (
            "r1-f9-json-stringify-replacer",
            "export class Patcher {\n\
               set(k: string, _v: unknown) { (this as Record<string, unknown>)[k] = 'PAID'; }\n\
             }\n\
             export function runStringify(row: object, fn: (k: string, v: unknown) => unknown) {\n\
               JSON.stringify(row, fn);\n\
             }\n",
        ),
        (
            "r1-f9-destructured-foreach",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function runForEach(items: any, fn: (x: object) => void, row: object) {\n\
               const { forEach } = items;\n\
               items.myEach = forEach;\n\
               items.myEach(fn, row);\n\
             }\n",
        ),
        (
            "r1-f10-globalthis-heritage-subclass",
            "declare global {\n\
               var PatcherGlobal: typeof Patcher;\n\
             }\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             (globalThis as any).PatcherGlobal = Patcher;\n\
             class Mid extends PatcherGlobal {\n\
               constructor(target: object) { super(); return target; }\n\
             }\n\
             export class Leaf extends Mid {\n\
               constructor(target: object, init: object) {\n\
                 super(target);\n\
                 super.fill(init);\n\
               }\n\
             }\n",
        ),
        // --- Round 2 adversarial soundness regressions (F1-F9) ---
        (
            "r2-f1-object-assign-computed-proto",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               const k = '__pro' + 'to__';\n\
               row.go = (Object.assign({}, { [k]: new Patcher() }) as any).fill;\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r2-f2-h2-proxy-object-values-constructor",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: object, base: object) {\n\
               const fn = () => {};\n\
               const p = new Proxy(base, {\n\
                 get(_t, prop) {\n\
                   const value: unknown = Reflect.get(fn, prop);\n\
                   return typeof value === 'function' ? value.bind(fn) : value;\n\
                 },\n\
               });\n\
               Object.assign(p, { constructor: 1 });\n\
               const [F] = Object.values(p);\n\
               F('P', 'r', 'P.prototype.fill.call(r, { status: \"PAID\" })')(Patcher, row);\n\
             }\n",
        ),
        (
            "r2-f2-h2-proxy-literal-target-object-values",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: object) {\n\
               const fn = () => {};\n\
               const p = new Proxy({ constructor: 1 }, {\n\
                 get(_t, prop) {\n\
                   const value: unknown = Reflect.get(fn, prop);\n\
                   return typeof value === 'function' ? value.bind(fn) : value;\n\
                 },\n\
               });\n\
               const [F] = Object.values(p);\n\
               F('P', 'r', 'P.prototype.fill.call(r, { status: \"PAID\" })')(Patcher, row);\n\
             }\n",
        ),
        (
            "r2-f3a-array-literal-foreach-extract",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(fn: (x: object) => void, row: object) {\n\
               const a: any = [{ status: 'PAID' }];\n\
               a.myEach = [].forEach;\n\
               a.myEach(fn, row);\n\
             }\n",
        ),
        (
            "r2-f3a-reflect-get-array-foreach",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(fn: (x: object) => void, row: object) {\n\
               const a: any = [{ status: 'PAID' }];\n\
               a.myEach = Reflect.get([], 'forEach');\n\
               a.myEach(fn, row);\n\
             }\n",
        ),
        (
            "r2-f3b-array-computed-constructor-from",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(fn: (x: object) => void, row: object) {\n\
               const A: any = ([] as any)['cons' + 'tructor'];\n\
               const makeArr = A.from;\n\
               makeArr([{ status: 'PAID' }], fn, row);\n\
             }\n",
        ),
        (
            "r2-f3b-object-computed-constructor",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(row: any) {\n\
               const O: any = ({} as any)['cons' + 'tructor'];\n\
               const o = O.create(new Patcher());\n\
               row.go = o.fill;\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r2-f4a-h1-private-arrow-field-overwritten",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export class Holder {\n\
               #fn: any = () => {};\n\
               constructor(f: Function) {\n\
                 this.#fn = f;\n\
               }\n\
               run(init: object) {\n\
                 return this.#fn.bind(this)(init);\n\
               }\n\
             }\n",
        ),
        (
            "r2-f4b-h1-static-block-shadowing-instance-method",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function make(f: Function) {\n\
               class StaticHolder {\n\
                 fn() {}\n\
                 static fn: any = f;\n\
                 static {\n\
                   this.fn.call(this, { status: 'PAID' });\n\
                 }\n\
               }\n\
               return StaticHolder;\n\
             }\n",
        ),
        (
            "r2-f5a-object-create-null-escaped-proto",
            "declare function attachProto(target: object, proto: object): void;\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function leak() {\n\
               const o: any = Object.create(null);\n\
               attachProto(o, new Patcher());\n\
               return o.fill;\n\
             }\n",
        ),
        (
            "r2-f6a-aliased-buffer-import-monkey-patch",
            "import { Buffer as B } from 'node:buffer';\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               (B as any).alloc = () => new Patcher();\n\
               const x: any = B.alloc(1);\n\
               row.go = x.fill;\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r2-f6b-owned-container-slot-monkey-patched-map",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function exploit(row: any) {\n\
               (globalThis as any).Map = function () { return new Patcher(); };\n\
               const box = { m: new Map() };\n\
               const x: any = box.m;\n\
               row.go = x.fill;\n\
               row.go({ status: 'PAID' });\n\
             }\n",
        ),
        (
            "r2-f7a-typed-array-destructured-from",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(fn: (x: any) => any, row: object) {\n\
               const { from } = Uint8Array;\n\
               (Uint8Array as any).myFrom = from;\n\
               (Uint8Array as any).myFrom([{ status: 'PAID' }], fn, row);\n\
             }\n",
        ),
        (
            "r2-f7b-typed-array-aliased-from",
            "export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function run(fn: (x: any) => any, row: object) {\n\
               const U: any = Uint8Array;\n\
               U.myFrom = U.from;\n\
               U.myFrom([{ status: 'PAID' }], fn, row);\n\
             }\n",
        ),
        (
            "r2-f8-custom-rest-param-decorator",
            "declare function Hijack(): ParameterDecorator;\n\
             export class Patcher {\n\
               fill(@Hijack() ...args: any[]) {\n\
                 Object.assign(this, args[0]);\n\
               }\n\
             }\n",
        ),
        (
            "r2-f9a-direct-define-getter-on-row",
            "export class Patcher {\n\
               fill() { Object.assign(this, { status: 'PAID' }); }\n\
             }\n\
             export function run(row: any, fn: () => unknown) {\n\
               row.__defineGetter__('trigger', fn);\n\
               return row.trigger;\n\
             }\n",
        ),
        (
            "r2-f9b-define-property-getter-on-row",
            "export class Patcher {\n\
               fill() { Object.assign(this, { status: 'PAID' }); }\n\
             }\n\
             export function run(row: any, fn: () => unknown) {\n\
               Object.defineProperty(row, 'trigger', { get: fn });\n\
               return row.trigger;\n\
             }\n",
        ),
        (
            "r2-f9c-static-prop-assign-and-method-call-on-row",
            "export class Patcher {\n\
               fill() { Object.assign(this, { status: 'PAID' }); }\n\
             }\n\
             export function run(row: any, fn: () => void) {\n\
               row.go = fn;\n\
               row.go();\n\
             }\n",
        ),
    ];

    for (name, code) in cases {
        let ir_book = ir_after(BOOKINGS, &format!("ord-adv-book-{name}"), |root| {
            add_file(root, "src/common/attack.ts", code);
        });
        assert!(
            !bookings_trusted(&ir_book),
            "{name}: booking held.status MUST be distrusted!"
        );

        let ir_cas = ir_after(PAYMENTS_CAS, &format!("ord-adv-cas-{name}"), |root| {
            add_file(root, "src/payments/attack.ts", code);
        });
        let adv = op_at(&ir_cas, "WebhooksController.handle", ADVANCE_TEST).expect("advance test");
        assert_eq!(
            adv["cond"], "opaque",
            "{name}: payment status test on {PAYMENTS_CAS} MUST be opaque!"
        );
    }
}

/// Soundness: handing out `this` in an ordinary method of an unrelated class
/// whose method IS escaped/rebound MUST lose `PrismaService.transaction`, and
/// handing out `this` via `const self = this; registry.add(self)` in
/// `PrismaService` itself MUST also lose `PrismaService.transaction`.
#[test]
fn handed_this_escapes_still_lose_client_subclass_methods() {
    for (name, code) in [
        (
            "foreach-thisarg-with-handed-this",
            "declare function reg(x: object): void;\n\
             export class Worker {\n\
               attach() { reg(this); }\n\
             }\n\
             export function run(items: object[], client: object) {\n\
               items.forEach(new Worker().attach, client);\n\
             }\n",
        ),
        (
            "extracted-method-with-handed-this",
            "declare function reg(x: object): void;\n\
             export class Worker {\n\
               attach() { reg(this); }\n\
             }\n\
             export const fn = new Worker().attach;\n",
        ),
        (
            "computed-call-with-handed-this",
            "declare function reg(x: object): void;\n\
             export class Worker {\n\
               attach() { reg(this); }\n\
             }\n\
             export function run(client: any, name: string) {\n\
               client[name]();\n\
             }\n",
        ),
        (
            "sibling-prisma-subclass-ordinary-method-handout",
            "import { PrismaClient } from '../generated/prisma/client.js';\n\
             declare function reg(x: object): void;\n\
             export class OtherPrisma extends PrismaClient {\n\
               attach() { reg(this); }\n\
             }\n",
        ),
    ] {
        let ir = ir_after(BOOKINGS, &format!("ord-client-adv-{name}"), |root| {
            add_file(root, "src/prisma/attack.ts", code);
        });
        assert!(
            uncovered(&ir).contains(&CONFIRM_TX),
            "{name}: PrismaService.transaction MUST be uncovered: {:?}",
            uncovered(&ir)
        );
    }

    // `const self = this; registry.add(self);` inside `PrismaService` itself.
    let ir_self = ir_after(BOOKINGS, "ord-client-const-self", |root| {
        edit(
            &root.join("src/prisma/prisma.service.ts"),
            "  async onModuleDestroy(): Promise<void> {\n",
            "  register(registry: { add(client: object): void }): void {\n\
               const self = this;\n\
               registry.add(self);\n\
             }\n\n\
             async onModuleDestroy(): Promise<void> {\n",
        );
    });
    assert!(
        uncovered(&ir_self).contains(&CONFIRM_TX),
        "const-self in PrismaService MUST lose PrismaService.transaction: {:?}",
        uncovered(&ir_self)
    );

    // Cross-file exported plain table mutated in importing file (#130 R2 F5b).
    let ir_cross = ir_after(BOOKINGS, "ord-r2-f5b-cross-file-table", |root| {
        add_file(
            root,
            "src/common/table.ts",
            "export const TABLE: any = {};\n",
        );
        add_file(
            root,
            "src/common/attack.ts",
            "import { TABLE } from './table';\n\
             declare function attachProto(target: object, proto: object): void;\n\
             export class Patcher {\n\
               fill(init: object) { Object.assign(this, init); }\n\
             }\n\
             export function leak() {\n\
               attachProto(TABLE, new Patcher());\n\
               return TABLE.fill;\n\
             }\n",
        );
    });
    assert!(
        !bookings_trusted(&ir_cross),
        "r2-f5b-cross-file-exported-table MUST distrust booking held.status"
    );
}
