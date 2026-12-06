//! Precision and adversarial soundness tests for `Object.defineProperty` /
//! `Reflect.defineProperty` with proven `Symbol` keys and plain data
//! descriptors containing an own `value` property.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project};
use serde_json::Value;

const CASE_65: &str = "65-order-filter-status-write";
const SHIP_TEST: &str = "src/orders/orders.service.ts:43:7";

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

fn add_file(root: &Path, path: &str, text: &str) {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).unwrap_or_else(|e| panic!("{path}: {e}"));
    }
    fs::write(&full, text).unwrap_or_else(|e| panic!("{path}: {e}"));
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

fn ship_status_trusted(ir: &Value) -> bool {
    op_at(ir, "OrdersController.ship", SHIP_TEST)
        .is_some_and(|op| op["cond"] == serde_json::json!({"status": "order", "not_in": ["PAID"]}))
}

fn has_getter_uncovered(ir: &Value) -> bool {
    ir["uncovered"]
        .as_array()
        .expect("uncovered")
        .iter()
        .any(|u| {
            u["why"]
                .as_str()
                .is_some_and(|w| w.contains("may invoke a") && w.contains("getter"))
        })
}

/// Precision: tagging objects with a `const` `Symbol(...)` / `Symbol.for(...)`
/// key and a plain data descriptor carrying an own `value` does not poison
/// `writes.dynamic` or `writes.dynamic_accessor`.
#[test]
fn symbol_data_define_property_keeps_reads_and_dtos_trusted() {
    let safe_modules: &[(&str, &str)] = &[
        (
            "symbol-for-const",
            "const TAG = Symbol.for('orders.marked');\n\
             export function tag(err: Error): Error {\n\
               Object.defineProperty(err, TAG, { value: true, configurable: true });\n\
               return err;\n\
             }\n",
        ),
        (
            "symbol-local-const",
            "const MARK = Symbol('orders.mark');\n\
             export function tag(err: Error): Error {\n\
               Object.defineProperty(err, MARK, { value: 1, writable: false, enumerable: false });\n\
               return err;\n\
             }\n",
        ),
        (
            "symbol-inline-reflect",
            "export function tag(err: Error): Error {\n\
               Reflect.defineProperty(err, Symbol('inline'), { value: true });\n\
               return err;\n\
             }\n",
        ),
        (
            "symbol-with-globalthis-fetch-and-symbol-alias",
            "const TAG = Symbol.for('orders.tag');\n\
             const HOLD = Symbol.for('orders.hold');\n\
             export function wrapFetch(fn: typeof globalThis.fetch) {\n\
               globalThis.fetch = fn;\n\
             }\n\
             export function hasKey(obj: object, k: string) {\n\
               return Object.prototype.hasOwnProperty.call(obj, k);\n\
             }\n\
             export function isPlainObject(v: object) {\n\
               const proto = Object.getPrototypeOf(v);\n\
               return proto === Object.prototype || proto === null;\n\
             }\n\
             const SAFE_ATTR = 'url.log';\n\
             export function scrub(attrs: Record<string, unknown>) {\n\
               const { [SAFE_ATTR]: logUrl } = attrs;\n\
               return logUrl;\n\
             }\n\
             export function keepHolder() {\n\
               const scope = globalThis as typeof globalThis & { [HOLD]?: boolean };\n\
               return scope[HOLD];\n\
             }\n\
             export function tag(err: Error): Error {\n\
               Object.defineProperty(err, TAG, { value: true, configurable: true });\n\
               return err;\n\
             }\n",
        ),
    ];

    for (name, src) in safe_modules {
        let ir = ir_after(CASE_65, &format!("sym-safe-{name}"), |dir| {
            add_file(dir, "src/common/tag.ts", src);
        });
        assert!(
            ship_status_trusted(&ir),
            "{name}: safe Symbol data defineProperty must keep order.status trusted"
        );
    }

    // Cross-file imported `const TAG = Symbol.for(...)` also stays trusted.
    let ir_cross = ir_after(CASE_65, "sym-safe-cross-file", |dir| {
        add_file(
            dir,
            "src/common/symbols.ts",
            "export const ORDER_TAG = Symbol.for('orders.crossFile');\n",
        );
        add_file(
            dir,
            "src/common/tag.ts",
            "import { ORDER_TAG } from './symbols.js';\n\
             export function tag(err: Error): Error {\n\
               Object.defineProperty(err, ORDER_TAG, { value: true, configurable: true });\n\
               return err;\n\
             }\n",
        );
    });
    assert!(
        ship_status_trusted(&ir_cross),
        "cross-file Symbol const must keep order.status trusted"
    );

    // Symbol data defineProperty must NOT set `writes.dynamic_accessor`:
    // reading an unrelated property (`order.status`) must not trigger a
    // false getter havoc across the project.
    let ir_getter = ir_after(CASE_65, "sym-safe-no-dynamic-accessor", |dir| {
        add_file(
            dir,
            "src/common/tag.ts",
            "const TAG = Symbol.for('orders.tag');\n\
             export function tag(err: Error): Error {\n\
               Object.defineProperty(err, TAG, { value: true, configurable: true });\n\
               return err;\n\
             }\n",
        );
    });
    assert!(
        !has_getter_uncovered(&ir_getter),
        "Symbol data defineProperty must not set dynamic_accessor and trigger false getter havocs"
    );
}

/// Adversarial fail-closed tests: every non-symbol key, accessor/incomplete
/// descriptor, or `Symbol`/`Object`/`globalThis` tampering shape MUST still
/// distrust `order.status` (zero false passes).
#[test]
fn adversarial_define_property_variants_fail_closed() {
    let unsafe_modules: &[(&str, &str)] = &[
        (
            "getter-descriptor-on-symbol",
            "const TAG = Symbol.for('orders.tag');\n\
             export function tag(obj: object) {\n\
               Object.defineProperty(obj, TAG, { get() { return 1; } });\n\
             }\n",
        ),
        (
            "missing-value-in-descriptor",
            "const TAG = Symbol.for('orders.tag');\n\
             export function tag(obj: object) {\n\
               Object.defineProperty(obj, TAG, { configurable: true });\n\
             }\n",
        ),
        (
            "spread-in-descriptor",
            "const TAG = Symbol.for('orders.tag');\n\
             export function tag(obj: object, extra: PropertyDescriptor) {\n\
               Object.defineProperty(obj, TAG, { value: true, ...extra });\n\
             }\n",
        ),
        (
            "proto-in-descriptor",
            "const TAG = Symbol.for('orders.tag');\n\
             export function tag(obj: object, proto: object) {\n\
               Object.defineProperty(obj, TAG, { value: true, __proto__: proto });\n\
             }\n",
        ),
        (
            "mutable-let-key",
            "let TAG: PropertyKey = Symbol.for('orders.tag');\n\
             export function flip() { TAG = 'status'; }\n\
             export function tag(obj: object) {\n\
               Object.defineProperty(obj, TAG, { value: 'PAID' });\n\
             }\n",
        ),
        (
            "shadowed-symbol-global",
            "const Symbol = (_s?: string) => 'status';\n\
             const TAG = Symbol('fake');\n\
             export function tag(obj: object) {\n\
               Object.defineProperty(obj, TAG, { value: 'PAID' });\n\
             }\n",
        ),
        (
            "tampered-symbol-for",
            "(Symbol as any).for = () => 'status';\n\
             const TAG = Symbol.for('x');\n\
             export function tag(obj: object) {\n\
               Object.defineProperty(obj, TAG, { value: 'PAID' });\n\
             }\n",
        ),
        (
            "tampered-globalthis-symbol",
            "(globalThis as any).Symbol = () => 'status';\n\
             const TAG = Symbol('x');\n\
             export function tag(obj: object) {\n\
               Object.defineProperty(obj, TAG, { value: 'PAID' });\n\
             }\n",
        ),
        (
            "aliased-globalthis-computed-symbol-patch",
            "const g: any = globalThis;\n\
             const k = 'Sym' + 'bol';\n\
             g[k] = () => 'status';\n\
             const TAG = Symbol('x');\n\
             export function tag(obj: object) {\n\
               Object.defineProperty(obj, TAG, { value: 'PAID' });\n\
             }\n",
        ),
        (
            "aliased-symbol-computed-for-patch",
            "const S: any = Symbol;\n\
             const f = 'f' + 'or';\n\
             S[f] = () => 'status';\n\
             const TAG = Symbol.for('x');\n\
             export function tag(obj: object) {\n\
               Object.defineProperty(obj, TAG, { value: 'PAID' });\n\
             }\n",
        ),
        (
            "direct-eval-in-file",
            "const TAG = Symbol('x');\n\
             export function tag(obj: object, code: string) {\n\
               eval(code);\n\
               Object.defineProperty(obj, TAG, { value: true });\n\
             }\n",
        ),
        (
            "well-known-symbol-to-primitive",
            "export function tag(obj: object) {\n\
               Object.defineProperty(obj, Symbol.toPrimitive, { value: () => 'PAID' });\n\
             }\n",
        ),
        (
            "spread-args-define-property",
            "const TAG = Symbol('x');\n\
             export function tag(args: [object, PropertyKey, PropertyDescriptor]) {\n\
               Object.defineProperty(...args);\n\
               Object.defineProperty({}, TAG, { value: true });\n\
             }\n",
        ),
        (
            "non-literal-symbol-description",
            "export function tag(obj: object, evil: { toString(): string }) {\n\
               const TAG = Symbol(evil as any);\n\
               Object.defineProperty(obj, TAG, { value: true });\n\
             }\n",
        ),
        // R1 S1: __defineGetter__ on watched hosts
        (
            "symbol-define-getter-for",
            "export function sabotage(obj: object) {\n\
               (Symbol as any).__defineGetter__('for', () => () => 'status');\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "globalthis-define-getter-symbol",
            "export function sabotage(obj: object) {\n\
               (globalThis as any).__defineGetter__('Symbol', () => () => 'status');\n\
               Object.defineProperty(obj, Symbol('x'), { value: 'PAID' });\n\
             }\n",
        ),
        // R1 S2: member chains through globalThis / prototype.constructor
        (
            "assign-globalthis-symbol",
            "export function sabotage(obj: object) {\n\
               Object.assign(globalThis.Symbol, { for: () => 'status' });\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "const-alias-globalthis-symbol",
            "export function sabotage(obj: object) {\n\
               const S = globalThis.Symbol;\n\
               Object.defineProperty(S, 'for', { value: () => 'status' });\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "assign-globalthis-globalthis",
            "export function sabotage(obj: object) {\n\
               Object.assign(globalThis.globalThis, { Symbol: () => 'status' });\n\
               Object.defineProperty(obj, Symbol('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "assign-symbol-prototype-constructor",
            "export function sabotage(obj: object) {\n\
               Object.assign(Symbol.prototype.constructor, { for: () => 'status' });\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        // R1 S3: indirect eval and Function constructor
        (
            "indirect-eval-tampers-symbol",
            "export function sabotage(obj: object) {\n\
               (0, eval)('Symbol = () => \"status\"');\n\
               Object.defineProperty(obj, Symbol('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "function-constructor-tampers-symbol",
            "export function sabotage(obj: object) {\n\
               new Function('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        // R2 S6: destructuring Symbol() property binds a string/function, not a Symbol
        (
            "destructure-description",
            "const { description: TAG } = Symbol('status');\n\
             export function sabotage(obj: object) {\n\
               Object.defineProperty(obj, TAG as any, { value: 'PAID' });\n\
             }\n",
        ),
        // R2 S7: globalThis.eval / globalThis.Function
        (
            "globalthis-eval",
            "export function sabotage(obj: object) {\n\
               (globalThis as any).eval('Symbol.for = () => \"status\"');\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "globalthis-function",
            "export function sabotage(obj: object) {\n\
               new (globalThis as any).Function('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        // R2 S8: Function constructor via arrow.constructor
        (
            "arrow-constructor-function",
            "export function sabotage(obj: object) {\n\
               ((() => {}).constructor as any)('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        // R2 S9: Symbol().constructor patched via dynamic key in defineProperty
        (
            "symbol-constructor-define-property",
            "export function sabotage(obj: object, k: string) {\n\
               const S = Symbol().constructor;\n\
               Object.defineProperty(S, k, { value: () => 'status' });\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        // R3 S11: inverted .constructor allowlist, destructuring, and Reflect.get
        (
            "destructure-constructor-function",
            "export function sabotage(obj: object) {\n\
               const { constructor: F } = (() => {}) as any;\n\
               F('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "ident-function-constructor",
            "function helper() {}\n\
             export function sabotage(obj: object) {\n\
               const F: any = helper.constructor;\n\
               F('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "chained-object-constructor-constructor",
            "export function sabotage(obj: object) {\n\
               const F: any = ({}).constructor.constructor;\n\
               F('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "reflect-get-constructor",
            "export function sabotage(obj: object) {\n\
               const F: any = Reflect.get(() => {}, 'constructor');\n\
               F('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "destructure-const-computed-constructor",
            "const WATCHED_KEY = 'constructor';\n\
             export function sabotage(obj: object) {\n\
               const { [WATCHED_KEY]: F } = (() => {}) as any;\n\
               F('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        (
            "destructure-dynamic-computed-key",
            "export function sabotage(obj: object, k: string) {\n\
               const { [k]: F } = (() => {}) as any;\n\
               F('Symbol.for = () => \"status\"')();\n\
               Object.defineProperty(obj, Symbol.for('x'), { value: 'PAID' });\n\
             }\n",
        ),
        // R3 S12: getter/method `value` in descriptor is rejected as non-plain
        (
            "getter-named-value-in-descriptor",
            "const TAG = Symbol.for('orders.tag');\n\
             export function sabotage(obj: object) {\n\
               Object.defineProperty(obj, TAG, { get value() { return true; } });\n\
             }\n",
        ),
        (
            "method-named-value-in-descriptor",
            "const TAG = Symbol.for('orders.tag');\n\
             export function sabotage(obj: object) {\n\
               Object.defineProperty(obj, TAG, { value() { return true; } });\n\
             }\n",
        ),
    ];

    for (name, src) in unsafe_modules {
        let ir = ir_after(CASE_65, &format!("sym-unsafe-{name}"), |dir| {
            add_file(dir, "src/common/evil.ts", src);
        });
        assert!(
            !ship_status_trusted(&ir),
            "{name}: adversarial defineProperty variant must fail closed and distrust order.status"
        );
    }
}
