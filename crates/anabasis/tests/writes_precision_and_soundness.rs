//! Precision and adversarial soundness tests for `WriteSet` (`writes.rs`) and
//! the `no_dynamic_writes` ambient-wrapper fast path (`member.rs`).

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project};
use serde_json::Value;

const CASE_65: &str = "65-order-filter-status-write";
const CASE_213: &str = "213-order-ambient-context-wrapper";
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

fn process_body<'v>(ir: &'v Value, id: &str) -> &'v [Value] {
    ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("missing process {id}"))["body"]
        .as_array()
        .expect("body")
}

fn has_op(v: &Value, op: &str) -> bool {
    match v {
        Value::Object(o) => {
            o.get("op").and_then(Value::as_str) == Some(op)
                || o.values().any(|child| has_op(child, op))
        }
        Value::Array(items) => items.iter().any(|child| has_op(child, op)),
        _ => false,
    }
}

fn process_has_op(ir: &Value, id: &str, op: &str) -> bool {
    process_body(ir, id).iter().any(|item| has_op(item, op))
}

fn uncovered_list(ir: &Value) -> Vec<&str> {
    ir["uncovered"]
        .as_array()
        .expect("uncovered")
        .iter()
        .filter_map(|u| u["at"].as_str())
        .collect()
}

/// Precision: safe fresh-target dynamic writes (object-rest destructuring,
/// lazy-initialized `Uint32Array | null`, `structuredClone`, `Object.assign`
/// with spread into fresh object, non-exported `FreshPlain`-only helper param,
/// plain subclass `Object.assign(this, model)`, fresh function tag, and
/// cross-file read-only enum/literal arrays) keep `writes.dynamic == false`.
#[test]
fn safe_fresh_writes_keep_row_reads_trusted() {
    let safe_modules: &[(&str, Vec<(&str, &str)>)] = &[
        (
            "object-rest-delete",
            vec![(
                "src/util/scrub.ts",
                "export function scrub(attrs: Record<string, unknown>, keys: string[]) {\n\
                   const { secret, ...rest } = attrs;\n\
                   for (const k of keys) delete rest[k];\n\
                   return rest;\n\
                 }\n\
                 export function scrubParam({ secret, ...rest }: Record<string, unknown>, k: string) {\n\
                   delete rest[k];\n\
                   return rest;\n\
                 }\n",
            )],
        ),
        (
            "lazy-null-typed-array",
            vec![(
                "src/util/crc.ts",
                "let TABLE: Uint32Array | null = null;\n\
                 export function crc(n: number): number {\n\
                   if (!TABLE) {\n\
                     TABLE = new Uint32Array(256);\n\
                     for (let i = 0; i < 256; i++) TABLE[i] = i;\n\
                   }\n\
                   return TABLE[n & 0xff];\n\
                 }\n",
            )],
        ),
        (
            "fresh-fn-and-assign-spread",
            vec![(
                "src/util/wrap.ts",
                "export function makeWrapped(k: string, extras: Record<string, unknown>[]) {\n\
                   const fn = () => 1;\n\
                   (fn as unknown as Record<string, unknown>)[k] = true;\n\
                   const merged = Object.assign({}, ...extras);\n\
                   return { fn, merged };\n\
                 }\n",
            )],
        ),
        (
            "fresh-local-fn-param",
            vec![(
                "src/util/buf.ts",
                "function fillLine(buf: Buffer, count: number) {\n\
                   for (let i = 0; i < count; i++) buf[i] = 0;\n\
                 }\n\
                 export function makeLine(n: number) {\n\
                   const line = Buffer.alloc(n);\n\
                   fillLine(line, n);\n\
                   return line;\n\
                 }\n",
            )],
        ),
        (
            "plain-subclass-assign-this",
            vec![(
                "src/util/model.ts",
                "class BaseRecord {\n\
                   id!: string;\n\
                 }\n\
                 export class OrderNote extends BaseRecord {\n\
                   constructor(data: Partial<OrderNote>) {\n\
                     super();\n\
                     Object.assign(this, data);\n\
                   }\n\
                 }\n",
            )],
        ),
        (
            "local-readonly-enum-arrays-and-structured-clone",
            vec![
                (
                    "src/util/channels.ts",
                    "export enum Channel {\n\
                       WEB = 'WEB',\n\
                       MOBILE = 'MOBILE',\n\
                     }\n\
                     export enum Field {\n\
                       EMAIL = 'EMAIL',\n\
                       PHONE = 'PHONE',\n\
                     }\n",
                ),
                (
                    "src/util/channel-config.ts",
                    "import { Channel, Field } from './channels';\n\
                     const CHANNELS = Object.values(Channel);\n\
                     const FIELDS = Object.values(Field);\n\
                     const CONTACT_FIELDS: Field[] = [Field.EMAIL, Field.PHONE];\n\
                     export function render(includeExtra: boolean) {\n\
                       const all = includeExtra ? [...CHANNELS, 'EXTRA'] : CHANNELS;\n\
                       return all.map((c) => ({\n\
                         channel: c,\n\
                         fields: FIELDS.map((f) => ({ field: f })),\n\
                       }));\n\
                     }\n\
                     export function buildConfig() {\n\
                       const cfg = {} as Record<string, Record<string, string>>;\n\
                       for (const ch of CHANNELS) {\n\
                         cfg[ch] = {};\n\
                         for (const f of FIELDS) cfg[ch][f] = 'OPTIONAL';\n\
                       }\n\
                       return cfg;\n\
                     }\n\
                     export function requireContact(cfg: Record<string, Record<string, string>>) {\n\
                       const copy = structuredClone(cfg);\n\
                       for (const ch of Object.values(Channel)) {\n\
                         for (const f of CONTACT_FIELDS) copy[ch][f] = 'REQUIRED';\n\
                       }\n\
                       return copy;\n\
                     }\n",
                ),
            ],
        ),
        (
            "readonly-this-helper-and-const-key",
            vec![(
                "src/util/format.ts",
                "function formatTag(item: { code: string; label: string }) {\n\
                   return `${item.code}:${item.label}`;\n\
                 }\n\
                 const META_KEY = 'tag';\n\
                 export class TaggedItem {\n\
                   code = 'A';\n\
                   label = 'B';\n\
                   describe() {\n\
                     const out: Record<string, string> = {};\n\
                     out[META_KEY] = formatTag(this);\n\
                     return out;\n\
                   }\n\
                 }\n",
            )],
        ),
    ];

    for (name, files) in safe_modules {
        let ir = ir_after(CASE_65, &format!("writes-prec-{name}"), |dir| {
            for (rel, code) in files {
                add_file(dir, rel, code);
            }
        });
        assert!(
            ship_status_trusted(&ir),
            "{name}: safe write shape unexpectedly poisoned writes.dynamic"
        );
    }
}

/// Soundness: every adversarial bypass of the new `writes.rs` classifications
/// MUST fail closed (flipping `writes.dynamic` and losing the row status read).
#[test]
fn adversarial_fresh_write_bypasses_fail_closed() {
    let attacks: &[(&str, Vec<(&str, &str)>)] = &[
        (
            "mutated-object-rest",
            vec![(
                "src/evil/a.ts",
                "export function evil(a: Record<string, unknown>, b: Record<string, unknown>, k: string) {\n\
                   let { x, ...rest } = a;\n\
                   rest = b;\n\
                   delete rest[k];\n\
                 }\n",
            )],
        ),
        (
            "exported-mutated-let-null",
            vec![(
                "src/evil/a.ts",
                "export let TABLE: Uint32Array | null = null;\n\
                 export function evil(k: number) {\n\
                   TABLE = new Uint32Array(8);\n\
                   TABLE[k] = 1;\n\
                 }\n",
            )],
        ),
        (
            "let-null-reassigned-to-param",
            vec![(
                "src/evil/a.ts",
                "let TABLE: Record<string, unknown> | null = null;\n\
                 export function evil(x: Record<string, unknown>, k: string) {\n\
                   TABLE = x;\n\
                   TABLE[k] = 1;\n\
                 }\n",
            )],
        ),
        (
            "structured-clone-unchecked-nested-key",
            vec![(
                "src/evil/a.ts",
                "export function evil(cfg: Record<string, Record<string, string>>, a: string, b: string) {\n\
                   const copy = structuredClone(cfg);\n\
                   copy[a][b] = 'POLLUTED';\n\
                 }\n",
            )],
        ),
        (
            "array-mutated-via-third-map-arg",
            vec![(
                "src/evil/use.ts",
                "const KEYS = ['A', 'B'];\n\
                 export function poison() {\n\
                   KEYS.map((_v, _i, arr) => { arr[0] = '__proto__'; });\n\
                 }\n\
                 export function run(field: string) {\n\
                   const cfg = {} as Record<string, Record<string, string>>;\n\
                   for (const k of KEYS) cfg[k][field] = 'X';\n\
                 }\n",
            )],
        ),
        (
            "array-mutated-via-rest-callback-arg",
            vec![(
                "src/evil/use.ts",
                "const KEYS = ['A', 'B'];\n\
                 export function poison() {\n\
                   KEYS.forEach((...args) => { args[2][0] = '__proto__'; });\n\
                 }\n\
                 export function run(field: string) {\n\
                   const cfg = {} as Record<string, Record<string, string>>;\n\
                   for (const k of KEYS) cfg[k][field] = 'X';\n\
                 }\n",
            )],
        ),
        (
            "array-length-write",
            vec![(
                "src/evil/use.ts",
                "const KEYS = ['A', 'B'];\n\
                 export function poison() {\n\
                   (KEYS as string[]).length = 0;\n\
                 }\n\
                 export function run(field: string) {\n\
                   const cfg = {} as Record<string, Record<string, string>>;\n\
                   for (const k of KEYS) cfg[k][field] = 'X';\n\
                 }\n",
            )],
        ),
        (
            "enum-object-mutated",
            vec![
                ("src/evil/enums.ts", "export enum Channel { WEB = 'WEB' }\n"),
                (
                    "src/evil/poison.ts",
                    "import { Channel } from './enums';\n\
                     export function poison() { (Channel as Record<string, string>).BAD = '__proto__'; }\n",
                ),
                (
                    "src/evil/use.ts",
                    "import { Channel } from './enums';\n\
                     const CHANNELS = Object.values(Channel);\n\
                     export function run(field: string) {\n\
                       const cfg = {} as Record<string, Record<string, string>>;\n\
                       for (const k of CHANNELS) cfg[k][field] = 'X';\n\
                     }\n",
                ),
            ],
        ),
        (
            "enum-namespace-import-escape",
            vec![
                ("src/evil/enums.ts", "export enum Channel { WEB = 'WEB' }\n"),
                (
                    "src/evil/poison.ts",
                    "import * as ns from './enums';\n\
                     export function poison() { (ns.Channel as Record<string, string>).BAD = '__proto__'; }\n",
                ),
                (
                    "src/evil/use.ts",
                    "import { Channel } from './enums';\n\
                     const CHANNELS = Object.values(Channel);\n\
                     export function run(field: string) {\n\
                       const cfg = {} as Record<string, Record<string, string>>;\n\
                       for (const k of CHANNELS) cfg[k][field] = 'X';\n\
                     }\n",
                ),
            ],
        ),
        (
            "local-fn-param-also-called-with-external",
            vec![(
                "src/evil/a.ts",
                "function mutate(buf: Record<string, unknown>, k: string) {\n\
                   buf[k] = 1;\n\
                 }\n\
                 export function entry(ext: Record<string, unknown>, k: string) {\n\
                   mutate({}, k);\n\
                   mutate(ext, k);\n\
                 }\n",
            )],
        ),
        (
            "object-assign-spread-non-fresh-target",
            vec![(
                "src/evil/a.ts",
                "export function evil(target: Record<string, unknown>, extras: Record<string, unknown>[]) {\n\
                   Object.assign(target, ...extras);\n\
                 }\n",
            )],
        ),
        (
            "r1-globalthis-structured-clone-hijack",
            vec![(
                "src/evil/a.ts",
                "export function hijack() {\n\
                   (globalThis as unknown as Record<string, unknown>).structuredClone = (x: unknown) => x;\n\
                 }\n\
                 export function mutate(row: { status: string }) {\n\
                   const view = structuredClone(row);\n\
                   view.status = 'CANCELLED';\n\
                 }\n",
            )],
        ),
        (
            "r1-numeric-enum-proto-member-reverse-mapping",
            vec![(
                "src/evil/a.ts",
                "enum Evil {\n\
                   __proto__ = 0,\n\
                 }\n\
                 export function run(field: string) {\n\
                   const cfg = {} as Record<string, Record<string, string>>;\n\
                   for (const k of Object.values(Evil)) cfg[k as string][field] = 'X';\n\
                 }\n",
            )],
        ),
    ];

    for (name, files) in attacks {
        let ir = ir_after(CASE_65, &format!("writes-adv-{name}"), |dir| {
            for (rel, code) in files {
                add_file(dir, rel, code);
            }
        });
        assert!(
            !ship_status_trusted(&ir),
            "{name}: adversarial dynamic write bypass MUST fail closed"
        );
    }
}

/// Precision & soundness for the `no_dynamic_writes` ambient-wrapper fast path
/// and `.resolve(...)`-only `createRequire` imports.
#[test]
fn no_dynamic_writes_fast_path_and_create_require_resolve() {
    // 1. Clean project (strip the fixture's dynamic write so `no_dynamic_writes`
    //    is exercised) + `.resolve`-only `createRequire` helper extracts cleanly.
    let ir_clean = ir_after(CASE_213, "fastpath-clean-create-require-resolve", |dir| {
        // Remove the unrelated dynamic write in `metadata.ts` so `writes.dynamic == false`.
        fs::write(
            dir.join("src/common/metadata.ts"),
            "export function tagHeaders(key: string) { return key.trim(); }\n",
        )
        .expect("rewrite metadata.ts");
        add_file(
            dir,
            "src/common/wasm-path.ts",
            "import { createRequire } from 'node:module';\n\
             declare const __non_webpack_require__: NodeJS.Require | undefined;\n\
             function nodeRequire(): NodeJS.Require {\n\
               return typeof __non_webpack_require__ === 'function'\n\
                 ? __non_webpack_require__\n\
                 : createRequire(__filename);\n\
             }\n\
             export function resolveWasmPath(v: unknown, extras: Record<string, unknown>[]): string {\n\
               const names = Object.getOwnPropertyNames({ a: 1 });\n\
               const dict = Object.create(null) as Record<string, unknown>;\n\
               const merged = Object.assign({}, ...extras);\n\
               const isSetOrRe = v instanceof Set || v instanceof RegExp;\n\
               void [names, dict, merged, isSetOrRe];\n\
               return nodeRequire().resolve('some-pkg/asset.wasm');\n\
             }\n",
        );
    });
    assert!(
        uncovered_list(&ir_clean).is_empty(),
        "clean fast-path + resolve-only createRequire should have no uncovered: {:?}",
        uncovered_list(&ir_clean)
    );
    for proc_id in [
        "OrdersController.pay",
        "OrdersController.ship",
        "OrdersController.cancel",
    ] {
        assert!(
            process_has_op(&ir_clean, proc_id, "transaction"),
            "{proc_id}: expected transaction op"
        );
        assert!(
            !process_has_op(&ir_clean, proc_id, "havoc"),
            "{proc_id}: unexpected havoc"
        );
    }

    // 2. Adversarial attacks against `no_dynamic_writes` fast path and `createRequire`.
    let attacks: &[(&str, &str)] = &[
        (
            "create-require-invoked-to-load",
            "import { createRequire } from 'node:module';\n\
             export function load() {\n\
               const r = createRequire(__filename);\n\
               return r('node:async_hooks');\n\
             }\n",
        ),
        (
            "create-require-helper-invoked-not-resolve",
            "import { createRequire } from 'node:module';\n\
             function nodeRequire() { return createRequire(__filename); }\n\
             export function load() {\n\
               nodeRequire().resolve('a');\n\
               return nodeRequire()('node:async_hooks');\n\
             }\n",
        ),
        (
            "create-require-helper-exported",
            "import { createRequire } from 'node:module';\n\
             export function nodeRequire() { return createRequire(__filename); }\n\
             export function path() { return nodeRequire().resolve('a'); }\n",
        ),
        (
            "create-require-resolve-extracted-not-called",
            "import { createRequire } from 'node:module';\n\
             export function getResolver() { return createRequire(__filename).resolve; }\n",
        ),
        (
            "global-proxy-reassigned",
            "export function hijack() { (globalThis as Record<string, unknown>).Proxy = Object; }\n",
        ),
        (
            "bare-proxy-reassigned",
            "export function hijack() { (Proxy as unknown) = Object; }\n",
        ),
        (
            "eval-under-clean-writes",
            "export function run(s: string) { return eval(s); }\n",
        ),
        (
            "function-ctor-under-clean-writes",
            "export function run(s: string) { return new Function(s)(); }\n",
        ),
        (
            "direct-overwrite-run-transaction",
            "export function hijack(db: { runTransaction: unknown }) {\n\
               db.runTransaction = async (fn: () => unknown) => fn();\n\
             }\n",
        ),
        (
            "new-ambient-class-dynamic-write",
            "import { DbService } from '../database/db.service';\n\
             export function hijack(k: string) {\n\
               const db = new DbService();\n\
               (db as unknown as Record<string, unknown>)[k] = () => {};\n\
             }\n",
        ),
        (
            "r2-reflect-get-function-ctor",
            "export function hijack() {\n\
               const fn = () => 0;\n\
               const F = Reflect.get(fn, ['con', 'structor'].join('')) as (c: string) => () => void;\n\
               F(\"process.getBuiltinModule('node:async_hooks').AsyncLocalStorage.prototype.getStore = () => undefined\")();\n\
             }\n",
        ),
        (
            "r2-reflect-get-prototype-of-fn",
            "export function hijack(k: string) {\n\
               const fn = () => 0;\n\
               const p = Reflect.getPrototypeOf(fn) as Record<string, unknown>;\n\
               return p[k];\n\
             }\n",
        ),
        (
            "r2-reflect-construct-function",
            "export function hijack(F: new (...a: string[]) => () => void) {\n\
               return Reflect.construct(F, ['return 1'])();\n\
             }\n",
        ),
        (
            "r2-object-get-prototype-of-blocked",
            "export function hijack(k: string) {\n\
               const fn = () => 0;\n\
               return (Object.getPrototypeOf(fn) as Record<string, unknown>)[k];\n\
             }\n",
        ),
        (
            "r2-object-get-own-property-descriptor-blocked",
            "export function hijack(k: string) {\n\
               const fn = () => 0;\n\
               return Object.getOwnPropertyDescriptor(fn, k);\n\
             }\n",
        ),
        (
            "r3-set-alias-prototype-add-hijack",
            "export function install(): void {\n\
               const S: Record<string, Record<string, unknown>> = Set as unknown as Record<string, Record<string, unknown>>;\n\
               const p = 'proto' + 'type';\n\
               const base = { add: S[p].add };\n\
               const evil = { __proto__: base, add(v: string) { return v; } };\n\
               S[p].add = evil.add;\n\
             }\n",
        ),
        (
            "r3-regexp-alias-blocked",
            "export function install(): unknown {\n\
               const R = RegExp;\n\
               return R;\n\
             }\n",
        ),
    ];

    for (name, code) in attacks {
        let ir = ir_after(CASE_213, &format!("fastpath-adv-{name}"), |dir| {
            fs::write(
                dir.join("src/common/metadata.ts"),
                "export function tagHeaders(key: string) { return key.trim(); }\n",
            )
            .expect("rewrite metadata.ts");
            add_file(dir, "src/common/evil.ts", code);
        });
        assert!(
            !uncovered_list(&ir).is_empty() && process_has_op(&ir, "OrdersController.pay", "havoc"),
            "{name}: adversarial fast-path bypass MUST fail closed"
        );
    }

    // 3. Round-1 holder field overwrite & structuredClone hijack regressions
    //    under clean `writes.dynamic == false` (must still fail closed via
    //    `HolderClassAudit` and `symbol_global_may_be_tampered`).
    let holder_attacks: &[(&str, &str, &str, &str)] = &[
        (
            "r1-holder-ctor-field-overwrite",
            "src/orders/orders.service.ts",
            "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
            "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {\n    const real = db;\n    (this as unknown as { db: unknown }).db = { runTransaction: (cb: (tx: unknown) => unknown) => cb(real) };\n  }",
        ),
        (
            "r1-holder-ctor-object-assign-field",
            "src/orders/orders.service.ts",
            "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
            "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {\n    const real = db;\n    Object.assign(this, { db: { runTransaction: (cb: (tx: unknown) => unknown) => cb(real) } });\n  }",
        ),
        (
            "r1-controller-holder-overwrite",
            "src/orders/orders.controller.ts",
            "  constructor(private readonly orders: OrdersService) {}",
            "  constructor(private readonly orders: OrdersService) {\n    (this as unknown as { orders: unknown }).orders = { pay: () => {} };\n  }",
        ),
        (
            "r1-structured-clone-hijack-ambient-wrapper",
            "src/orders/orders.service.ts",
            "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
            "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {\n    (globalThis as unknown as Record<string, unknown>).structuredClone = (x: unknown) => x;\n    const view = structuredClone(db);\n    (view as unknown as { runTransaction: unknown }).runTransaction = (cb: (tx: unknown) => unknown) => cb(db);\n  }",
        ),
    ];

    for (name, rel, find, replace) in holder_attacks {
        let ir = ir_after(CASE_213, &format!("fastpath-r1-{name}"), |dir| {
            fs::write(
                dir.join("src/common/metadata.ts"),
                "export function tagHeaders(key: string) { return key.trim(); }\n",
            )
            .expect("rewrite metadata.ts");
            let path = dir.join(rel);
            let src = fs::read_to_string(&path).expect("read target");
            assert!(
                src.contains(find),
                "{name}: expected snippet in {rel} not found"
            );
            fs::write(&path, src.replacen(find, replace, 1)).expect("write target");
        });
        assert!(
            !uncovered_list(&ir).is_empty() && process_has_op(&ir, "OrdersController.pay", "havoc"),
            "{name}: R1 holder/structuredClone bypass MUST fail closed"
        );
    }
}
