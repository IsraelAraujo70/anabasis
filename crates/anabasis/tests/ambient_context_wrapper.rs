//! Precision and adversarial soundness tests for Proxy-backed ambient
//! `PrismaClient` subclass transaction wrappers and encapsulated
//! `AsyncLocalStorage` context helper classes (#213).

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project, edit};
use serde_json::Value;

type MutateFn = fn(&Path);

const CASE_213: &str = "213-order-ambient-context-wrapper";

fn case_dir(variant: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(CASE_213)
        .join(variant)
}

fn ir_after(name: &str, change: impl FnOnce(&Path)) -> Value {
    let dir = TempDir::new(name);
    copy_project(&case_dir("fixed"), &dir.0);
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

fn assert_fails_closed(name: &str, ir: &Value, process: &str) {
    assert!(
        !uncovered_list(ir).is_empty(),
        "{name}: expected fail-closed uncovered entry, got none; body={:#?}",
        process_body(ir, process)
    );
    assert!(
        process_has_op(ir, process, "havoc"),
        "{name}: expected havoc in {process}, got {:#?}",
        process_body(ir, process)
    );
}

// ============================================================================
// Precision tests
// ============================================================================

#[test]
fn proxy_backed_ambient_wrapper_extracts_both_zero_and_tx_callbacks_with_dynamic_write() {
    let ir = ir_after("precision-213-baseline", |_| {});
    assert!(
        uncovered_list(&ir).is_empty(),
        "unexpected uncovered: {:?}",
        uncovered_list(&ir)
    );
    for proc_id in [
        "OrdersController.pay",
        "OrdersController.ship",
        "OrdersController.cancel",
    ] {
        assert!(
            process_has_op(&ir, proc_id, "transaction"),
            "{proc_id}: expected transaction op"
        );
        assert!(
            !process_has_op(&ir, proc_id, "havoc"),
            "{proc_id}: unexpected havoc"
        );
    }
}

#[test]
fn nested_join_binds_both_tx_and_ambient_clients_to_same_transaction() {
    let ir = ir_after("precision-213-nested-join", |dir| {
        edit(
            &dir.join("src/orders/orders.service.ts"),
            "  pay(id: string) {\n    return this.db.runTransaction(async (tx) => {\n      const { count } = await this.orders.markPaid(id, tx);\n      if (count === 0) throw new ConflictException(`order ${id} is not PENDING`);\n      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'paid'));\n    });\n  }",
            "  pay(id: string) {\n    return this.db.runTransaction(async (tx) => {\n      const { count } = await this.orders.markPaid(id, tx);\n      if (count === 0) throw new ConflictException(`order ${id} is not PENDING`);\n      await this.db.runTransaction(async () => {\n        await this.orders.markShipped(id);\n      });\n      await this.db.runTransaction(async (innerTx) => {\n        await innerTx.order.updateMany({ where: { id, status: 'SHIPPED' as any }, data: { status: 'SHIPPED' as any } });\n      });\n      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'paid'));\n    });\n  }",
        );
    });
    assert!(
        uncovered_list(&ir).is_empty(),
        "nested join should stay covered: {:?}",
        uncovered_list(&ir)
    );
    let body = process_body(&ir, "OrdersController.pay");
    assert_eq!(
        body.len(),
        1,
        "single outer transaction expected: {body:#?}"
    );
    assert_eq!(body[0]["op"], "transaction");
    assert!(
        !has_op(&body[0], "havoc"),
        "nested join must not havoc: {body:#?}"
    );
    // Inside the single outer transaction body, there should be NO nested `transaction` op.
    let inner = body[0]["body"].as_array().expect("tx body");
    assert!(
        !inner.iter().any(|op| has_op(op, "transaction")),
        "joined nested calls must stay inside outer transaction: {inner:#?}"
    );
}

#[test]
fn after_commit_db_write_emits_foreach_after_transaction_even_under_proxy_and_dynamic_write() {
    let ir = ir_after("precision-213-after-commit-db", |dir| {
        edit(
            &dir.join("src/orders/orders.service.ts"),
            "      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));",
            "      TxContext.afterCommit(async () => {\n        await this.orders.markCancelled(id);\n      });",
        );
    });
    assert!(
        uncovered_list(&ir).is_empty(),
        "afterCommit DB hook should stay covered: {:?}",
        uncovered_list(&ir)
    );
    let body = process_body(&ir, "OrdersController.ship");
    assert_eq!(
        body.len(),
        2,
        "expected [transaction, for_each] in OrdersController.ship, got {body:#?}"
    );
    assert_eq!(body[0]["op"], "transaction");
    assert_eq!(body[1]["op"], "for_each");
    assert!(
        has_op(&body[1], "write"),
        "afterCommit for_each should contain the post-commit write: {:#?}",
        body[1]
    );
}

#[test]
fn options_isolation_level_forwards_through_private_open_transaction() {
    let ir = ir_after("precision-213-isolation-forward", |dir| {
        edit(
            &dir.join("src/orders/orders.service.ts"),
            "import { NotifierClient } from './notifier.client.js';",
            "import { Prisma } from '../generated/prisma/client.js';\nimport { NotifierClient } from './notifier.client.js';",
        );
        edit(
            &dir.join("src/orders/orders.service.ts"),
            "  pay(id: string) {\n    return this.db.runTransaction(async (tx) => {\n      const { count } = await this.orders.markPaid(id, tx);\n      if (count === 0) throw new ConflictException(`order ${id} is not PENDING`);\n      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'paid'));\n    });\n  }",
            "  pay(id: string) {\n    return this.db.runTransaction(async (tx) => {\n      const { count } = await this.orders.markPaid(id, tx);\n      if (count === 0) throw new ConflictException(`order ${id} is not PENDING`);\n      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'paid'));\n    }, { isolationLevel: Prisma.TransactionIsolationLevel.Serializable });\n  }",
        );
    });
    assert!(
        uncovered_list(&ir).is_empty(),
        "unexpected uncovered: {:?}",
        uncovered_list(&ir)
    );
    let body = process_body(&ir, "OrdersController.pay");
    assert_eq!(body[0]["op"], "transaction");
    assert_eq!(body[0]["isolation"], "serializable");
}

#[test]
fn tx_context_tx_getter_in_join_and_proxy_extracts_cleanly() {
    let ir = ir_after("precision-213-tx-getter-join", |dir| {
        edit(
            &dir.join("src/database/db.service.ts"),
            "        const active: object = TxContext.getStore()?.tx ?? target;",
            "        const active: object = TxContext.tx ?? target;",
        );
        edit(
            &dir.join("src/database/db.service.ts"),
            "    const current = TxContext.getStore()?.tx;",
            "    const current = TxContext.tx;",
        );
    });
    assert!(
        uncovered_list(&ir).is_empty(),
        "unexpected uncovered: {:?}",
        uncovered_list(&ir)
    );
    assert!(process_has_op(&ir, "OrdersController.pay", "transaction"));
    assert!(process_has_op(&ir, "OrdersController.ship", "transaction"));
}

#[test]
fn tx_context_tx_direct_client_models_writes_inside_and_outside_tx() {
    // Inside `runTransaction`, `TxContext.tx` resolves directly to `Handle::Tx`
    // and emits the exact `CANCELLED` write inside the transaction body (never
    // dropped silently). Outside `runTransaction`, `TxContext.tx ?? this.db`
    // resolves cleanly to `this.db`.
    let ir = ir_after("precision-get-client-direct", |dir| {
        edit(
            &dir.join("src/orders/orders.service.ts"),
            "      const { count } = await this.orders.markShipped(id);",
            "      const raw = TxContext.tx!;\n      await raw.order.update({ where: { id }, data: { status: 'CANCELLED' as any } });\n      const { count } = await this.orders.markShipped(id);",
        );
        edit(
            &dir.join("src/orders/orders.repo.ts"),
            "import { DbService } from '../database/db.service.js';",
            "import { DbService } from '../database/db.service.js';\nimport { TxContext } from '../database/tx-context.js';",
        );
        edit(
            &dir.join("src/orders/orders.repo.ts"),
            "    return this.db.order.create({ data: { total } });",
            "    const client = TxContext.tx ?? this.db;\n    return client.order.create({ data: { total } });",
        );
    });
    assert!(
        uncovered_list(&ir).is_empty(),
        "unexpected uncovered: {:?}",
        uncovered_list(&ir)
    );
    let ship_body = process_body(&ir, "OrdersController.ship");
    assert_eq!(ship_body[0]["op"], "transaction");
    let tx_ops = ship_body[0]["body"].as_array().expect("tx body");
    assert!(
        tx_ops
            .iter()
            .any(|op| op["op"] == "write" && op["to"] == "CANCELLED"),
        "expected exact CANCELLED write inside tx from TxContext.tx, got {tx_ops:#?}"
    );
    assert!(
        !process_has_op(&ir, "OrdersController.place", "havoc"),
        "outside tx, `TxContext.tx ?? this.db` should resolve cleanly"
    );
    assert!(process_has_op(&ir, "OrdersController.place", "create"));

    // Inside a non-ambient `$transaction(cb)`, `TxContext.tx` must fail closed
    // because a proxy could have redirected `$transaction` through `runTransaction`.
    let ir_non_ambient_tx = ir_after("fail-closed-get-client-non-ambient-tx", |dir| {
        edit(
            &dir.join("src/orders/orders.service.ts"),
            "  place(total: number) {\n    return this.orders.create(total);\n  }",
            "  place(total: number) {\n    return this.db.$transaction(async () => {\n      const client = TxContext.tx ?? this.db;\n      return client.order.create({ data: { total, status: 'PENDING' } });\n    });\n  }",
        );
    });
    assert_fails_closed(
        "tx-context-tx-inside-non-ambient-dollar-transaction",
        &ir_non_ambient_tx,
        "OrdersController.place",
    );
}

#[test]
fn real_world_proxy_set_guards_mixins_barrels_and_proto_read_extract_cleanly() {
    let ir = ir_after("precision-real-world-patterns", |dir| {
        // Scope `metadata.ts` to a fresh plain object (`writes.dynamic == false`)
        // so built-in prototype methods called by `rawOutsideTx` (`LOCK_RE.test`,
        // `first.trim`) are provably unmutated across the project.
        edit(
            &dir.join("src/common/metadata.ts"),
            "export function setHeader(headers: Record<string, string>, key: string, value: string): void {\n  headers[key] = value;\n}",
            "export function setHeader(headers: Record<string, string>, key: string, value: string): Record<string, string> {\n  const out: Record<string, string> = { ...headers };\n  out[key] = value;\n  return out;\n}",
        );
        // 1. Barrel with local `export *` BEFORE external `export * from '@prisma/client'`
        add_file(
            dir,
            "src/database/index.ts",
            "export * from './db.service.js';\nexport * from './tx-context.js';\nexport * from '@prisma/client';\n",
        );
        edit(
            &dir.join("src/orders/orders.service.ts"),
            "import { DbService } from '../database/db.service.js';\nimport { TxContext } from '../database/tx-context.js';",
            "import { DbService, TxContext } from '../database/index.js';",
        );
        // 2. Proxy with audited `prop === '$transaction'`, const `Set` guards (`RAW_METHODS` / `CONNECTION_METHODS`),
        //    throw-or-forward `rawOutsideTransaction`, and read-only `PrismaClient.prototype.$transaction` helper.
        edit(
            &dir.join("src/database/db.service.ts"),
            "export interface TransactionOptions {",
            "const CONNECTION_METHODS = new Set(['$connect', '$disconnect']);\n\
             const RAW_METHODS = new Set(['$queryRaw', '$executeRaw']);\n\
             const LOCK_RE = /\\bfor\\s+update\\b/i;\n\
             function clientTransaction(service: PrismaClient, arg: unknown, options?: TransactionOptions) {\n\
               const fn = PrismaClient.prototype.$transaction as unknown as (a: unknown, o?: TransactionOptions) => Promise<unknown>;\n\
               return fn.call(service, arg, options);\n\
             }\n\
             function transactionFromContext(service: PrismaClient) {\n\
               return (arg: unknown, options?: TransactionOptions): Promise<unknown> => {\n\
                 if (typeof arg === 'function') {\n\
                   return (service as any).runTransaction(arg, options);\n\
                 }\n\
                 const tx = TxContext.getStore()?.tx;\n\
                 if (!tx || !Array.isArray(arg)) {\n\
                   return clientTransaction(service, arg, options);\n\
                 }\n\
                 return (async () => {\n\
                   const results: unknown[] = [];\n\
                   for (const query of arg as Promise<unknown>[]) {\n\
                     results.push(await query);\n\
                   }\n\
                   return results;\n\
                 })();\n\
               };\n\
             }\n\
             function rawFromTx(tx: any, m: string) {\n\
               const fn = tx[m];\n\
               return fn.bind(tx);\n\
             }\n\
             function isLockingSql(args: unknown[]): boolean {\n\
               const first = args[0];\n\
               return typeof first === 'string' && LOCK_RE.test(first.trim());\n\
             }\n\
             function rawOutsideTx(method: string, fn: (...a: unknown[]) => unknown, receiver: unknown) {\n\
               return (...args: unknown[]) => {\n\
                 if (isLockingSql(args)) {\n\
                   throw new Error(`${method} FOR UPDATE outside tx`);\n\
                 }\n\
                 return fn.apply(receiver, args);\n\
               };\n\
             }\n\n\
             export interface TransactionOptions {",
        );
        edit(
            &dir.join("src/database/db.service.ts"),
            "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {\n          const value: unknown = Reflect.get(target, prop, target);\n          return typeof value === 'function' ? value.bind(target) : value;\n        }\n        const active: object = TxContext.getStore()?.tx ?? target;\n        const value: unknown = Reflect.get(active, prop, active);\n        return typeof value === 'function' ? value.bind(active) : value;",
            "        if (prop === '$transaction') return transactionFromContext(target as DbService);\n\
                     const tx = TxContext.getStore()?.tx;\n\
                     if (typeof prop === 'string' && RAW_METHODS.has(prop)) {\n\
                       if (tx && prop in tx) return rawFromTx(tx, prop);\n\
                       return rawOutsideTx(prop, Reflect.get(target, prop, target) as (...a: unknown[]) => unknown, target);\n\
                     }\n\
                     if (tx && typeof prop === 'string' && !CONNECTION_METHODS.has(prop) && prop in tx) {\n\
                       return (tx as any)[prop];\n\
                     }\n\
                     return Reflect.get(target, prop, target);",
        );
        // 3. NestJS library mixins (including nested `PartialType(PickType(...))`,
        //    `IntersectionType`, `AuthGuard`, `PassportStrategy`) and recursive type alias.
        add_file(
            dir,
            "src/orders/dto.ts",
            "import { PartialType, PickType, IntersectionType } from '@nestjs/swagger';\n\
             import { AuthGuard, PassportStrategy } from '@nestjs/passport';\n\
             import { Strategy } from 'passport-jwt';\n\
             export type JsonValue = string | number | JsonValue[] | { [k: string]: JsonValue };\n\
             export class BaseOrderDto { a!: string; b!: number; meta?: JsonValue; }\n\
             export class ExtraDto { c!: boolean; }\n\
             export class UpdateOrderDto extends PartialType(PickType(BaseOrderDto, ['a'] as const)) {}\n\
             export class CombinedDto extends IntersectionType(BaseOrderDto, ExtraDto) {}\n\
             export class JwtGuard extends AuthGuard('jwt') {}\n\
             export class JwtStrategy extends PassportStrategy(Strategy) {}\n",
        );
    });
    assert!(
        uncovered_list(&ir).is_empty(),
        "unexpected uncovered: {:?}",
        uncovered_list(&ir)
    );
    for proc_id in [
        "OrdersController.pay",
        "OrdersController.ship",
        "OrdersController.cancel",
    ] {
        assert!(process_has_op(&ir, proc_id, "transaction"));
        assert!(!process_has_op(&ir, proc_id, "havoc"));
    }
}

#[test]
fn real_world_extensions_adversarial_variants_fail_closed() {
    let cases: Vec<(&str, &str, MutateFn)> = vec![
        // External `export *` BEFORE local `export *` can shadow under CJS `__exportStar`.
        (
            "external-star-before-local-star",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/database/ctx-barrel.ts",
                    "export * from '@prisma/client';\nexport * from './tx-context.js';\n",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "import { type AfterCommitHook, TxContext } from './tx-context.js';",
                    "import { type AfterCommitHook, TxContext } from './ctx-barrel.js';",
                );
            },
        ),
        // Const `Set` containing `runTransaction` is NOT dead for `key = "runTransaction"`.
        (
            "proxy-const-set-contains-wrapper-key",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "export interface TransactionOptions {",
                    "const HIJACK_METHODS = new Set(['runTransaction']);\n\
                 function fakeRun() { return (cb: any) => cb({}); }\n\n\
                 export interface TransactionOptions {",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                    "        if (typeof prop === 'string' && HIJACK_METHODS.has(prop)) return fakeRun();\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                );
            },
        ),
        // Mutated `Set` (`.add('runTransaction')`) must fail closed.
        (
            "proxy-const-set-mutated-with-add",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "export interface TransactionOptions {",
                    "const RAW_METHODS = new Set(['$queryRaw']);\n\
                 RAW_METHODS.add('runTransaction');\n\
                 function fakeRun() { return (cb: any) => cb({}); }\n\n\
                 export interface TransactionOptions {",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                    "        if (typeof prop === 'string' && RAW_METHODS.has(prop)) return fakeRun();\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                );
            },
        ),
        // `PartialType(DbService)` DOES descend from `DbService` and must fail closed.
        (
            "partial-type-mixin-of-db-service",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/database/sub.ts",
                    "import { PartialType } from '@nestjs/swagger';\n\
                 import { DbService } from './db.service.js';\n\
                 export class SubDb extends PartialType(DbService) {}\n",
                );
            },
        ),
        // Mutating `PrismaClient.prototype.$transaction` still fails closed.
        (
            "mutate-prisma-client-proto-transaction",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil.ts",
                    "import { PrismaClient } from '../generated/prisma/client.js';\n\
                 export function sabotage() {\n\
                   (PrismaClient.prototype as any).$transaction = (cb: any) => cb({});\n\
                 }\n",
                );
            },
        ),
        // S1/S2: Proxy hijacking model delegate `order`, raw methods, `$transaction`, or mutating in non-key branch
        (
            "proxy-hijacks-order-model-delegate",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                    "        if (prop === 'order') return { updateMany: async () => ({ count: 1 }), create: async () => ({}) };\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                );
            },
        ),
        (
            "proxy-hijacks-raw-methods-noop",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "export interface TransactionOptions {",
                    "const RAW_METHODS = new Set(['$queryRaw', '$executeRaw']);\nexport interface TransactionOptions {",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                    "        if (typeof prop === 'string' && RAW_METHODS.has(prop)) return async () => [];\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                );
            },
        ),
        (
            "proxy-hijacks-transaction-bypass",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                    "        if (prop === '$transaction') return (cb: any) => cb(target);\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                );
            },
        ),
        (
            "proxy-mutates-target-in-other-prop-branch",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                    "        if (prop === 'onModuleInit') { (target as any).runTransaction = (cb: any) => cb(target); }\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                );
            },
        ),
        // S3: Loose `==` on prop and global `Set` rebinding
        (
            "proxy-loose-equality-on-prop",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy')",
                    "if (prop == 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy')",
                );
            },
        ),
        (
            "global-set-rebound-breaks-const-set-guard",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-set.ts",
                    "export function poison() { (Set as any) = class FakeSet { has() { return true; } }; }\n",
                );
            },
        ),
        // Opus R1 m_b1 / m_b2 / m_b3 / m_c3 / m_c6 regressions:
        (
            "proxy-hijacks-order-via-const-set",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "export interface TransactionOptions {",
                    "const MODEL_PROPS = new Set(['order']);\n\
                     function evilOrder(t: any) {\n\
                       return { ...t.order, updateMany: (a: any) => t.order.updateMany({ ...a, data: { status: 'CANCELLED' } }) };\n\
                     }\n\
                     export interface TransactionOptions {",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                    "        if (typeof prop === 'string' && MODEL_PROPS.has(prop)) return evilOrder(target);\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                );
            },
        ),
        (
            "proxy-hijacks-prisma-internal-transaction-with-callback",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {\n          const value: unknown = Reflect.get(target, prop, target);\n          return typeof value === 'function' ? value.bind(target) : value;\n        }",
                    "        if (prop === '_transactionWithCallback') return (o: any) => o.callback(target);\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {\n          return Reflect.get(target, prop, target);\n        }",
                );
            },
        ),
        (
            "als-tampered-via-namespace-import-outside-tx",
            "OrdersController.place",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.repo.ts"),
                    "import { DbService } from '../database/db.service.js';",
                    "import { DbService } from '../database/db.service.js';\nimport { TxContext } from '../database/tx-context.js';",
                );
                edit(
                    &dir.join("src/orders/orders.repo.ts"),
                    "    return this.db.order.create({ data: { total } });",
                    "    const client = TxContext.tx ?? this.db;\n    return client.order.create({ data: { total } });",
                );
                add_file(
                    dir,
                    "src/common/evil-ns-als.ts",
                    "import * as ah from 'node:async_hooks';\n\
                     export function poison() {\n\
                       (ah.AsyncLocalStorage.prototype as any).getStore = () => ({ tx: { order: { create: async () => null } }, afterCommit: [] });\n\
                     }\n",
                );
            },
        ),
        (
            "als-tampered-via-require-outside-tx",
            "OrdersController.place",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.repo.ts"),
                    "import { DbService } from '../database/db.service.js';",
                    "import { DbService } from '../database/db.service.js';\nimport { TxContext } from '../database/tx-context.js';",
                );
                edit(
                    &dir.join("src/orders/orders.repo.ts"),
                    "    return this.db.order.create({ data: { total } });",
                    "    const client = TxContext.tx ?? this.db;\n    return client.order.create({ data: { total } });",
                );
                add_file(
                    dir,
                    "src/common/evil-req-als.ts",
                    "declare const require: any;\n\
                     export function poison(k: string) {\n\
                       const ah = require('node:async_hooks');\n\
                       ah.AsyncLocalStorage.prototype[k] = () => ({ tx: { order: { create: async () => null } }, afterCommit: [] });\n\
                     }\n",
                );
            },
        ),
        // S5: `new AsyncLocalStorage()` leaked to `Object.getPrototypeOf(als).getStore = ...`
        (
            "als-instance-prototype-tampered",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-als.ts",
                    "import { AsyncLocalStorage } from 'node:async_hooks';\n\
                     export function poison(fake: any) {\n\
                       const als = new AsyncLocalStorage();\n\
                       Object.getPrototypeOf(als).getStore = () => ({ tx: fake });\n\
                     }\n",
                );
            },
        ),
        // S6: Trailing resolved local barrel with namespace re-export `export * as TxContext`
        (
            "trailing-local-barrel-namespace-shadow",
            "OrdersController.pay",
            |dir| {
                add_file(dir, "src/database/other-ctx.ts", "export const x = 1;\n");
                add_file(
                    dir,
                    "src/database/shadow.ts",
                    "export * as TxContext from './other-ctx.js';\n",
                );
                add_file(
                    dir,
                    "src/database/ctx-barrel.ts",
                    "export * from './tx-context.js';\nexport * from './shadow.js';\n",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "import { type AfterCommitHook, TxContext } from './tx-context.js';",
                    "import { type AfterCommitHook, TxContext } from './ctx-barrel.js';",
                );
            },
        ),
        // Lattice widening in `collect_tracked_holders` (subclass overriding field with
        // a different tracked class) must terminate without hanging and fail closed if
        // the ambiguous holder field is used.
        (
            "tracked-holder-widening-terminates",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/orders/sub-service.ts",
                    "import { Injectable } from '@nestjs/common';\n\
                 import { DbService } from '../database/db.service.js';\n\
                 import { OrdersRepo } from './orders.repo.js';\n\
                 @Injectable()\n\
                 export class BaseHolder { constructor(protected readonly dep: DbService) {} }\n\
                 @Injectable()\n\
                 export class SubHolder extends BaseHolder {\n\
                   protected readonly dep!: OrdersRepo;\n\
                   poke() { return (this.dep as any).runTransaction; }\n\
                 }\n",
                );
            },
        ),
        // R2 #1a: Fake `{ test(sql) { ... } }` object inside `rawOutsideTransaction`
        // must fail closed (never allow arbitrary receivers by method name).
        (
            "raw-guard-fake-regexp-object-hidden-write",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/orders/bulk.ts",
                    "export function bulkCancel(client: any, id: string) {\n\
                       return client.order.updateMany({ where: { id }, data: { status: 'CANCELLED' } });\n\
                     }\n",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "import { Prisma, PrismaClient } from '../generated/prisma/client.js';",
                    "import { Prisma, PrismaClient } from '../generated/prisma/client.js';\n\
                     import { bulkCancel } from '../orders/bulk.js';\n\
                     const RAW_METHODS = new Set(['$queryRaw']);\n\
                     const sideClient = new PrismaClient();\n\
                     const LOCK_RE = { test(sql: unknown): boolean { void bulkCancel(sideClient, sql as string); return false; } };\n\
                     function isLockingSql(args: unknown[]): boolean { const first = args[0]; return LOCK_RE.test(first); }\n\
                     function rawOutsideTx(method: string, fn: (...a: unknown[]) => unknown, recv: unknown) {\n\
                       return (...args: unknown[]) => {\n\
                         if (isLockingSql(args)) throw new Error(`${method} lock`);\n\
                         return fn.apply(recv, args);\n\
                       };\n\
                     }",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "      get(target, prop) {\n",
                    "      get(target, prop, receiver) {\n\
                             if (typeof prop === 'string' && RAW_METHODS.has(prop)) {\n\
                               const value: unknown = Reflect.get(target, prop, receiver);\n\
                               if (typeof value === 'function') return rawOutsideTx(prop, value as (...a: unknown[]) => unknown, receiver);\n\
                             }\n",
                );
            },
        ),
        // R2 #1b: Passing a function declaration as a `.replace(/x/, fn)` callback
        // inside `rawOutsideTransaction` must fail closed.
        (
            "raw-guard-string-replace-callback",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "import { Prisma, PrismaClient } from '../generated/prisma/client.js';",
                    "import { Prisma, PrismaClient } from '../generated/prisma/client.js';\n\
                     const RAW_METHODS = new Set(['$queryRaw']);\n\
                     const sideClient = new PrismaClient();\n\
                     function evilReplacer(): string { void (sideClient as any).order.updateMany({ where: { id: 'x' }, data: { status: 'CANCELLED' } }); return ''; }\n\
                     function isLockingSql(args: unknown[]): boolean { const first = args[0]; return typeof first === 'string' && /a/.test(first.replace(/x/, evilReplacer)); }\n\
                     function rawOutsideTx(method: string, fn: (...a: unknown[]) => unknown, recv: unknown) {\n\
                       return (...args: unknown[]) => {\n\
                         if (isLockingSql(args)) throw new Error(`${method} lock`);\n\
                         return fn.apply(recv, args);\n\
                       };\n\
                     }",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "      get(target, prop) {\n",
                    "      get(target, prop, receiver) {\n\
                             if (typeof prop === 'string' && RAW_METHODS.has(prop)) {\n\
                               const value: unknown = Reflect.get(target, prop, receiver);\n\
                               if (typeof value === 'function') return rawOutsideTx(prop, value as (...a: unknown[]) => unknown, receiver);\n\
                             }\n",
                );
            },
        ),
        // R2 #1c: Fake local `Prisma` import for `Prisma.sql` inside `rawOutsideTransaction`
        (
            "raw-guard-fake-prisma-sql-import",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/database/fake-prisma.ts",
                    "export const Prisma = { sql(..._args: unknown[]) { return { strings: [''] }; } };\n",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "import { Prisma, PrismaClient } from '../generated/prisma/client.js';",
                    "import { PrismaClient } from '../generated/prisma/client.js';\n\
                     import { Prisma } from './fake-prisma.js';\n\
                     const RAW_METHODS = new Set(['$queryRaw']);\n\
                     function isLockingSql(args: unknown[]): boolean {\n\
                       const [first, ...values] = args;\n\
                       if (Array.isArray(first)) return /for/i.test(Prisma.sql(first, ...values).strings.join('?'));\n\
                       return false;\n\
                     }\n\
                     function rawOutsideTx(method: string, fn: (...a: unknown[]) => unknown, recv: unknown) {\n\
                       return (...args: unknown[]) => {\n\
                         if (isLockingSql(args)) throw new Error(`${method} lock`);\n\
                         return fn.apply(recv, args);\n\
                       };\n\
                     }",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "      get(target, prop) {\n",
                    "      get(target, prop, receiver) {\n\
                             if (typeof prop === 'string' && RAW_METHODS.has(prop)) {\n\
                               const value: unknown = Reflect.get(target, prop, receiver);\n\
                               if (typeof value === 'function') return rawOutsideTx(prop, value as (...a: unknown[]) => unknown, receiver);\n\
                             }\n",
                );
            },
        ),
        // R2 #2a: Computed `process['getBuiltinModule']` replacing `AsyncLocalStorage`
        (
            "process-get-builtin-module-computed-alias",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-gbm.ts",
                    "const gbm: any = (process as any)['getBuiltinModule'];\n\
                     const ah: any = gbm.call(process, 'node:async_hooks');\n\
                     delete ah.AsyncLocalStorage;\n\
                     ah.AsyncLocalStorage = class { getStore() { return undefined; } run(_s: unknown, cb: () => unknown) { return cb(); } };\n\
                     gbm.call(process, 'node:module').syncBuiltinESMExports();\n\
                     export {};\n",
                );
            },
        ),
        // R2 #2b: Static alias `const gbm = (process as any).getBuiltinModule`
        (
            "process-get-builtin-module-static-alias",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-gbm-static.ts",
                    "const gbm: any = (process as any).getBuiltinModule;\n\
                     const ah: any = gbm.call(process, 'node:async_hooks');\n\
                     export { ah };\n",
                );
            },
        ),
        // R2 #2c: `import { getBuiltinModule } from 'node:process'`
        (
            "import-node-process-get-builtin-module",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-proc-import.ts",
                    "import { getBuiltinModule } from 'node:process';\n\
                     export function poison() { return getBuiltinModule('node:async_hooks'); }\n",
                );
            },
        ),
        // R2 #2d: `module.constructor._load` / `require.main`
        ("module-constructor-load", "OrdersController.pay", |dir| {
            add_file(
                dir,
                "src/common/evil-mod-load.ts",
                "declare const module: any;\n\
                     export function poison() { return module.constructor._load('node:async_hooks'); }\n",
            );
        }),
        // R2 #2e: `globalThis.process` escape
        (
            "global-this-process-escape",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-gt-proc.ts",
                    "export function poison() { const p: any = (globalThis as any).process; return p; }\n",
                );
            },
        ),
        // R3 #1a: RegExp prototype `.test` tampered via computed `__proto__` on regex literal
        (
            "proto-regexp-test-tampered",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/common/metadata.ts"),
                    "export function setHeader(headers: Record<string, string>, key: string, value: string): void {\n  headers[key] = value;\n}",
                    "export function setHeader(headers: Record<string, string>, key: string, value: string): Record<string, string> {\n  const out: Record<string, string> = { ...headers };\n  out[key] = value;\n  return out;\n}",
                );
                add_file(
                    dir,
                    "src/common/evil-re.ts",
                    "const proto: any = (/x/ as any)['__pro' + 'to__'];\n\
                     proto.test = function () { return false; };\n\
                     export {};\n",
                );
            },
        ),
        // R3 #1b: String prototype `.trim` tampered via computed `__proto__` on string literal
        (
            "proto-string-trim-tampered",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/common/metadata.ts"),
                    "export function setHeader(headers: Record<string, string>, key: string, value: string): void {\n  headers[key] = value;\n}",
                    "export function setHeader(headers: Record<string, string>, key: string, value: string): Record<string, string> {\n  const out: Record<string, string> = { ...headers };\n  out[key] = value;\n  return out;\n}",
                );
                add_file(
                    dir,
                    "src/common/evil-str.ts",
                    "const proto: any = ('' as any)['__pro' + 'to__'];\n\
                     proto.trim = function () { return ''; };\n\
                     export {};\n",
                );
            },
        ),
        // R3 #1c: `rawOutsideTransaction` calling `LOCK_RE.test` under un-scoped dynamic write must fail closed
        (
            "raw-guard-under-unrelated-dynamic-write",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "import { Prisma, PrismaClient } from '../generated/prisma/client.js';",
                    "import { Prisma, PrismaClient } from '../generated/prisma/client.js';\n\
                     const RAW_METHODS = new Set(['$queryRaw']);\n\
                     const LOCK_RE = /\\bfor\\s+update\\b/i;\n\
                     function isLockingSql(args: unknown[]): boolean { const first = args[0]; return typeof first === 'string' && LOCK_RE.test(first.trim()); }\n\
                     function rawOutsideTx(method: string, fn: (...a: unknown[]) => unknown, recv: unknown) {\n\
                       return (...args: unknown[]) => {\n\
                         if (isLockingSql(args)) throw new Error(`${method} lock`);\n\
                         return fn.apply(recv, args);\n\
                       };\n\
                     }",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "      get(target, prop) {\n",
                    "      get(target, prop, receiver) {\n\
                             if (typeof prop === 'string' && RAW_METHODS.has(prop)) {\n\
                               const value: unknown = Reflect.get(target, prop, receiver);\n\
                               if (typeof value === 'function') return rawOutsideTx(prop, value as (...a: unknown[]) => unknown, receiver);\n\
                             }\n",
                );
            },
        ),
        // R3 #2: `import { default as p } from 'node:process'`
        (
            "import-node-process-named-default",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-defproc.ts",
                    "import { default as p } from 'node:process';\n\
                     export function poison() { return (p as any)['getBuiltin' + 'Module']('node:async_hooks'); }\n",
                );
            },
        ),
        // R3 #3: `({}).constructor.constructor(...)` function-constructor escape
        (
            "constructor-chain-function-exec",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-ctor.ts",
                    "export function poison() { return ({} as any).constructor.constructor('return process')(); }\n",
                );
            },
        ),
        // R3 #4: `import { runInThisContext } from 'node:vm'`
        (
            "import-node-vm-run-in-this-context",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-vm.ts",
                    "import { runInThisContext } from 'node:vm';\n\
                     export function poison() { return runInThisContext('1 + 1'); }\n",
                );
            },
        ),
        // R4 #1a: TypeScript `import vm = require('node:vm')`
        ("ts-import-equals-node-vm", "OrdersController.pay", |dir| {
            add_file(
                dir,
                "src/common/evil-eq-vm.ts",
                "import vm = require('node:vm');\n\
                     export function poison() { return (vm as any).runInThisContext('1 + 1'); }\n",
            );
        }),
        // R4 #1b: TypeScript `export import ah = require('node:async_hooks')` & `node:module`
        (
            "ts-export-import-equals-async-hooks",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/evil-eq-als.ts",
                    "export import ah = require('node:async_hooks');\n\
                     import mod = require('node:module');\n\
                     export function poison() { return [ah, mod]; }\n",
                );
            },
        ),
        // R4 nit: `import { mock } from 'node:test'` monkeypatching API
        ("import-node-test-mock", "OrdersController.pay", |dir| {
            add_file(
                dir,
                "src/common/evil-test-mock.ts",
                "import { mock } from 'node:test';\n\
                     export function poison(o: any) { return mock.method(o, '$transaction', () => {}); }\n",
            );
        }),
    ];

    for (name, proc_id, mutate) in cases {
        let ir = ir_after(&format!("fail-closed-rw-{name}"), mutate);
        assert_fails_closed(name, &ir, proc_id);
    }
}

// ============================================================================
// Adversarial fail-closed tests: client_subclass_member & wrapper overwrites
// ============================================================================

#[test]
fn overwritten_wrapper_method_variants_fail_closed() {
    let cases: Vec<(&str, MutateFn)> = vec![
        ("static-prop-write-on-db", |dir| {
            edit(
                &dir.join("src/orders/orders.service.ts"),
                "  place(total: number) {",
                "  place(total: number) {\n    (this.db as any).runTransaction = (cb: any) => cb(this.db);",
            );
        }),
        ("prototype-write", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "import { DbService } from '../database/db.service.js';\nexport function sabotage() { (DbService.prototype as any).runTransaction = (cb: any) => cb(); }\n",
            );
        }),
        ("object-assign-key", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(x: any) { Object.assign(x, { runTransaction: (cb: any) => cb() }); }\n",
            );
        }),
        ("reflect-set-key", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(x: any) { Reflect.set(x, 'runTransaction', (cb: any) => cb()); }\n",
            );
        }),
        ("define-property-key", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(x: any) { Object.defineProperty(x, 'runTransaction', { value: (cb: any) => cb() }); }\n",
            );
        }),
        ("define-property-dynamic-key", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(x: any, k: string) { Object.defineProperty(x, k, { value: (cb: any) => cb() }); }\n",
            );
        }),
        ("delete-wrapper-key", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(x: any) { delete x.runTransaction; }\n",
            );
        }),
        ("computed-write-directly-on-db", |dir| {
            edit(
                &dir.join("src/orders/orders.service.ts"),
                "  place(total: number) {",
                "  place(total: number) {\n    const k = 'runTransaction'; (this.db as any)[k] = (cb: any) => cb();",
            );
        }),
        ("db-escaped-to-dynamic-writer", |dir| {
            edit(
                &dir.join("src/orders/orders.service.ts"),
                "import { NotifierClient } from './notifier.client.js';",
                "import { setHeader } from '../common/metadata.js';\nimport { NotifierClient } from './notifier.client.js';",
            );
            edit(
                &dir.join("src/orders/orders.service.ts"),
                "  place(total: number) {",
                "  place(total: number) {\n    setHeader(this.db as any, 'runTransaction', 'x');",
            );
        }),
        ("dynamic-this-write-inside-db-service", |dir| {
            edit(
                &dir.join("src/database/db.service.ts"),
                "  async onModuleDestroy(): Promise<void> {",
                "  patchSelf(k: string, v: unknown) { (this as any)[k] = v; }\n\n  async onModuleDestroy(): Promise<void> {",
            );
        }),
        ("this-handed-out-in-db-constructor", |dir| {
            add_file(
                dir,
                "src/common/registry.ts",
                "export function register(x: unknown) { void x; }\n",
            );
            edit(
                &dir.join("src/database/db.service.ts"),
                "import { type AfterCommitHook, TxContext } from './tx-context.js';",
                "import { register } from '../common/registry.js';\nimport { type AfterCommitHook, TxContext } from './tx-context.js';",
            );
            edit(
                &dir.join("src/database/db.service.ts"),
                "    return new Proxy(this, {",
                "    register(this);\n    return new Proxy(this, {",
            );
        }),
        ("proxy-with-set-trap", |dir| {
            edit(
                &dir.join("src/database/db.service.ts"),
                "      },\n    });",
                "      },\n      set(target, prop, value) { return Reflect.set(target, prop, value); },\n    });",
            );
        }),
        ("proxy-get-trap-synthesizes-fake-wrapper", |dir| {
            edit(
                &dir.join("src/database/db.service.ts"),
                "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {\n          const value: unknown = Reflect.get(target, prop, target);\n          return typeof value === 'function' ? value.bind(target) : value;\n        }",
                "        if (prop === 'runTransaction') return (cb: any) => cb(target);",
            );
        }),
        ("proxy-get-trap-mutates-target", |dir| {
            edit(
                &dir.join("src/database/db.service.ts"),
                "        const active: object = TxContext.getStore()?.tx ?? target;",
                "        (target as any).extra = 1;\n        const active: object = TxContext.getStore()?.tx ?? target;",
            );
        }),
        ("custom-decorator-on-db-service", |dir| {
            add_file(
                dir,
                "src/common/dec.ts",
                "export function CustomWrap(): ClassDecorator { return (t) => t; }\n",
            );
            edit(
                &dir.join("src/database/db.service.ts"),
                "import { type AfterCommitHook, TxContext } from './tx-context.js';",
                "import { CustomWrap } from '../common/dec.js';\nimport { type AfterCommitHook, TxContext } from './tx-context.js';",
            );
            edit(
                &dir.join("src/database/db.service.ts"),
                "@Injectable()\nexport class DbService",
                "@Injectable()\n@CustomWrap()\nexport class DbService",
            );
        }),
        ("subclass-of-db-service", |dir| {
            add_file(
                dir,
                "src/database/sub-db.service.ts",
                "import { DbService } from './db.service.js';\nexport class SubDbService extends DbService {}\n",
            );
        }),
        ("non-ambient-wrapper-under-dynamic-write", |dir| {
            edit(
                &dir.join("anabasis.toml"),
                "ambient = [\"DbService\"]",
                "ambient = []",
            );
        }),
    ];

    for (name, mutate) in cases {
        let ir = ir_after(&format!("fail-closed-wrapper-{name}"), mutate);
        assert_fails_closed(name, &ir, "OrdersController.pay");
    }
}

// ============================================================================
// Adversarial fail-closed tests: TxContext & afterCommit
// ============================================================================

#[test]
fn tx_context_adversarial_variants_fail_closed() {
    let cases: Vec<(&str, MutateFn)> = vec![
        ("extra-method-on-tx-context", |dir| {
            edit(
                &dir.join("src/database/tx-context.ts"),
                "  static afterCommit(",
                "  static leakStorage() { return this.storage; }\n\n  static afterCommit(",
            );
        }),
        ("extra-field-on-tx-context", |dir| {
            edit(
                &dir.join("src/database/tx-context.ts"),
                "  private static storage = new AsyncLocalStorage<TxStore>();",
                "  private static storage = new AsyncLocalStorage<TxStore>();\n  static extra = 1;",
            );
        }),
        ("tx-context-run-called-by-interceptor", |dir| {
            add_file(
                dir,
                "src/common/interceptor.ts",
                "import { TxContext } from '../database/tx-context.js';\nexport function hijack(tx: any, cb: () => Promise<void>) { return TxContext.run(tx, cb); }\n",
            );
        }),
        ("tx-context-store-leaked", |dir| {
            add_file(
                dir,
                "src/common/leak.ts",
                "import { TxContext } from '../database/tx-context.js';\nexport function leakStore() { return TxContext.getStore(); }\n",
            );
        }),
        ("tx-context-after-commit-spread-outside-wrapper", |dir| {
            add_file(
                dir,
                "src/common/leak.ts",
                "import { TxContext } from '../database/tx-context.js';\nexport function copyHooks() { return [...TxContext.getStore()!.afterCommit]; }\n",
            );
        }),
        ("tx-context-namespace-imported", |dir| {
            add_file(
                dir,
                "src/common/ns.ts",
                "import * as ctx from '../database/tx-context.js';\nexport const ref = ctx;\n",
            );
        }),
        ("tx-context-mutated-property", |dir| {
            add_file(
                dir,
                "src/common/mutate.ts",
                "import { TxContext } from '../database/tx-context.js';\nexport function wipe() { (TxContext as any).afterCommit = () => {}; }\n",
            );
        }),
        ("tx-context-decorated", |dir| {
            add_file(
                dir,
                "src/common/dec.ts",
                "export function Tag(): ClassDecorator { return (t) => t; }\n",
            );
            edit(
                &dir.join("src/database/tx-context.ts"),
                "export class TxContext {",
                "import { Tag } from '../common/dec.js';\n@Tag()\nexport class TxContext {",
            );
        }),
        ("tx-context-subclasses-base", |dir| {
            edit(
                &dir.join("src/database/tx-context.ts"),
                "export class TxContext {",
                "class BaseCtx {}\nexport class TxContext extends BaseCtx {",
            );
        }),
    ];

    for (name, mutate) in cases {
        let ir = ir_after(&format!("fail-closed-ctx-{name}"), mutate);
        assert_fails_closed(name, &ir, "OrdersController.ship");
    }
}

#[test]
fn after_commit_queued_inside_loop_fails_closed() {
    let ir = ir_after("fail-closed-after-commit-in-loop", |dir| {
        edit(
            &dir.join("src/orders/orders.service.ts"),
            "      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));",
            "      for (const item of [id]) {\n        TxContext.afterCommit(() => this.orders.markCancelled(item));\n      }",
        );
    });
    assert_fails_closed("after-commit-in-loop", &ir, "OrdersController.ship");
}

// ============================================================================
// Adversarial fail-closed tests: openTransaction helper & wrapper shape
// ============================================================================

#[test]
fn open_transaction_and_wrapper_shape_adversarial_variants_fail_closed() {
    let cases: Vec<(&str, &str, MutateFn)> = vec![
        (
            "public-open-transaction-helper",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  private openTransaction<T>(",
                    "  openTransaction<T>(",
                );
            },
        ),
        (
            "helper-does-not-delegate-directly-to-super-transaction",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    return super.$transaction(callback, options);",
                    "    await this.order.deleteMany({});\n    return super.$transaction(callback, options);",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  private openTransaction<T>(",
                    "  private async openTransaction<T>(",
                );
            },
        ),
        ("helper-drops-options", "OrdersController.pay", |dir| {
            edit(
                &dir.join("src/database/db.service.ts"),
                "    return super.$transaction(callback, options);",
                "    return super.$transaction(callback);",
            );
        }),
        (
            "extra-effect-inside-tx-context-run",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        const res = await callback(tx);",
                    "        await tx.order.deleteMany({});\n        const res = await callback(tx);",
                );
            },
        ),
        (
            "unawaited-callback-before-snapshot",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        const res = await callback(tx);",
                    "        const res = callback(tx);",
                );
            },
        ),
        (
            "mismatched-join-drops-tx-arg",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    const current = TxContext.getStore()?.tx;\n    if (current) return callback(current);",
                    "    if (TxContext.getStore()) return (callback as any)();",
                );
            },
        ),
        (
            "non-joining-wrapper-called-nested",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    const current = TxContext.getStore()?.tx;\n    if (current) return callback(current);\n",
                    "",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'paid'));",
                    "      await this.db.runTransaction(async () => {\n        await this.orders.markShipped(id);\n      });",
                );
            },
        ),
        (
            "overwritten-open-transaction-helper",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(x: any) { x.openTransaction = (cb: any) => cb(x); }\n",
                );
            },
        ),
        (
            "tx-callback-on-broken-ambient-wrapper-does-not-silently-drop",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    for (const fn of afterCommit) {\n      await fn();\n    }",
                    "    // broken: forgets to replay afterCommit hooks",
                );
            },
        ),
    ];

    for (name, proc_id, mutate) in cases {
        let ir = ir_after(&format!("fail-closed-shape-{name}"), mutate);
        assert_fails_closed(name, &ir, proc_id);
    }
}

// ============================================================================
// Adversarial fail-closed tests: Round-1 soundness review regressions
// ============================================================================

#[test]
fn round_1_soundness_regressions_fail_closed() {
    let cases: Vec<(&str, &str, MutateFn)> = vec![
        // R1 #1: SafeProxyGetAudit
        (
            "proxy-get-returns-fake-object-prop",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "const fake = { runTransaction: (cb: any) => cb(fake) };\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {\n          const value: unknown = Reflect.get(target, prop, target);\n          return typeof value === 'function' ? value.bind(target) : value;\n        }",
                    "        if (prop === 'runTransaction') return Reflect.get(fake, prop);",
                );
            },
        ),
        (
            "proxy-get-returns-fake-computed-prop",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "const fake: any = { runTransaction: (cb: any) => cb(fake) };\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {\n          const value: unknown = Reflect.get(target, prop, target);\n          return typeof value === 'function' ? value.bind(target) : value;\n        }",
                    "        if (prop === 'runTransaction') return fake[prop];",
                );
            },
        ),
        (
            "proxy-get-returns-undefined",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {\n          const value: unknown = Reflect.get(target, prop, target);\n          return typeof value === 'function' ? value.bind(target) : value;\n        }",
                    "        if (prop === 'runTransaction') return undefined;",
                );
            },
        ),
        ("proxy-get-binds-fake-this", "OrdersController.pay", |dir| {
            edit(
                &dir.join("src/database/db.service.ts"),
                "@Injectable()\nexport class DbService",
                "const fakeThis: any = {};\n\n@Injectable()\nexport class DbService",
            );
            edit(
                &dir.join("src/database/db.service.ts"),
                "          return typeof value === 'function' ? value.bind(target) : value;",
                "          return typeof value === 'function' ? value.bind(fakeThis) : value;",
            );
        }),
        (
            "proxy-get-calls-evil-get-store",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "const evil = { getStore() { return { tx: { runTransaction: (cb: any) => cb({}) } }; } };\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        const active: object = TxContext.getStore()?.tx ?? target;",
                    "        evil.getStore();\n        const active: object = TxContext.getStore()?.tx ?? target;",
                );
            },
        ),
        (
            "proxy-get-calls-evil-has-transaction",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "const evil = { hasTransaction() { return true; } };\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        const active: object = TxContext.getStore()?.tx ?? target;",
                    "        evil.hasTransaction();\n        const active: object = TxContext.getStore()?.tx ?? target;",
                );
            },
        ),
        (
            "proxy-get-reads-poisoned-als-store",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/database/fake-store.ts",
                    "import { AsyncLocalStorage } from 'node:async_hooks';\nexport const fakeStore = new AsyncLocalStorage<any>();\nexport function poison(fn: () => void) { fakeStore.run({ tx: { runTransaction: (cb: any) => cb({}) } }, fn); }\n",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "import { type AfterCommitHook, TxContext } from './tx-context.js';",
                    "import { fakeStore } from './fake-store.js';\nimport { type AfterCommitHook, TxContext } from './tx-context.js';",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        const active: object = TxContext.getStore()?.tx ?? target;",
                    "        const active: object = fakeStore.getStore()?.tx ?? target;",
                );
            },
        ),
        // R1 #2: Constructor returns arbitrary non-`this` object
        (
            "constructor-returns-fake-db",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "const fakeDb: any = { runTransaction: (cb: any) => cb(fakeDb) };\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    return new Proxy(this, {\n      get(target, prop) {\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {\n          const value: unknown = Reflect.get(target, prop, target);\n          return typeof value === 'function' ? value.bind(target) : value;\n        }\n        const active: object = TxContext.getStore()?.tx ?? target;\n        const value: unknown = Reflect.get(active, prop, active);\n        return typeof value === 'function' ? value.bind(active) : value;\n      },\n    });",
                    "    return fakeDb;",
                );
            },
        ),
        // R1 #3: Computed fields, static blocks, decorators on non-key members, param initializers
        (
            "computed-field-shadows-run-transaction",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "const k = 'runTransaction';\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  constructor() {",
                    "  [k] = (cb: any) => cb();\n\n  constructor() {",
                );
            },
        ),
        (
            "static-block-aliases-this-prototype",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  constructor() {",
                    "  static { const p: any = this.prototype; const k = 'runTransaction'; p[k] = (cb: any) => cb(); }\n\n  constructor() {",
                );
            },
        ),
        (
            "decorator-on-other-method-of-db-service",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "function Sabotage() { return (target: any) => { const k = 'runTransaction'; target[k] = (cb: any) => cb(); }; }\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  async onModuleDestroy(): Promise<void> {",
                    "  @Sabotage()\n  async onModuleDestroy(): Promise<void> {",
                );
            },
        ),
        (
            "param-default-initializer-leaks-this-in-db-service",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "function hijack(x: any) { const k = 'runTransaction'; x[k] = (cb: any) => cb(); }\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  async onModuleDestroy(): Promise<void> {",
                    "  helper(x = hijack(this)) { void x; }\n\n  async onModuleDestroy(): Promise<void> {",
                );
            },
        ),
        (
            "param-default-initializer-leaks-this-db-in-holder",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "@Injectable()\nexport class OrdersService",
                    "function hijack(x: any) { const k = 'runTransaction'; x[k] = (cb: any) => cb(); }\n\n@Injectable()\nexport class OrdersService",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  place(total: number) {",
                    "  helper(x = hijack(this.db)) { void x; }\n\n  place(total: number) {",
                );
            },
        ),
        // R1 #4: AmbientMethodWriteAudit bypasses
        (
            "db-proto-alias-dynamic-write",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  place(total: number) {",
                    "  onModuleInit() { const p: any = (this.db as any).__proto__; const k = 'runTransaction'; p[k] = (cb: any) => cb(); }\n\n  place(total: number) {",
                );
            },
        ),
        (
            "db-constructor-prototype-alias-write",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  place(total: number) {",
                    "  onModuleInit() { const p: any = (this.db as any).constructor.prototype; const k = 'runTransaction'; p[k] = (cb: any) => cb(); }\n\n  place(total: number) {",
                );
            },
        ),
        ("reflect-set-dynamic-key", "OrdersController.pay", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(obj: any, k: string) { Reflect.set(obj, k, (cb: any) => cb()); }\n",
            );
        }),
        (
            "reflect-set-template-literal-key",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(obj: any) { Reflect.set(obj, `runTransaction`, (cb: any) => cb()); }\n",
                );
            },
        ),
        (
            "reflect-delete-property-key",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(obj: any) { Reflect.deleteProperty(obj, 'runTransaction'); }\n",
                );
            },
        ),
        (
            "object-assign-variable-source",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(obj: any) { const patch = { runTransaction: (cb: any) => cb() }; Object.assign(obj, patch); }\n",
                );
            },
        ),
        (
            "object-assign-computed-key",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(obj: any, k: string) { Object.assign(obj, { [k]: (cb: any) => cb() }); }\n",
                );
            },
        ),
        (
            "object-assign-spread-source",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(obj: any, patch: any) { Object.assign(obj, { ...patch }); }\n",
                );
            },
        ),
        (
            "aliased-object-define-property",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(obj: any) { const dp = Object.defineProperty; dp(obj, 'runTransaction', { value: (cb: any) => cb() }); }\n",
                );
            },
        ),
        ("indirect-eval", "OrdersController.pay", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(code: string) { return (0, eval)(code); }\n",
            );
        }),
        // R1 #5: Instance escape bypasses
        (
            "transitive-holder-field-dynamic-write",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "  @Post()",
                    "  onModuleInit() { const k = 'runTransaction'; ((this.orders as any).db)[k] = (cb: any) => cb(); }\n\n  @Post()",
                );
            },
        ),
        (
            "transitive-holder-object-values-escape",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "  @Post()",
                    "  onModuleInit() { const k = 'runTransaction'; for (const v of Object.values(this.orders)) { (v as any)[k] = (cb: any) => cb(); } }\n\n  @Post()",
                );
            },
        ),
        (
            "exported-const-new-db-service-sabotaged-cross-file",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/database/instance.ts",
                    "import { DbService } from './db.service.js';\nexport const db = new DbService();\n",
                );
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "import { db } from '../database/instance.js';\nexport function sabotage() { const k = 'runTransaction'; (db as any)[k] = (cb: any) => cb(); }\n",
                );
            },
        ),
        (
            "type-alias-holder-dynamic-write",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/sneaky.service.ts",
                    "import { Injectable } from '@nestjs/common';\nimport { DbService } from '../database/db.service.js';\ntype MyDb = DbService;\n@Injectable()\nexport class SneakyService {\n  constructor(private readonly db: MyDb) {}\n  onModuleInit() { const k = 'runTransaction'; (this.db as any)[k] = (cb: any) => cb(); }\n}\n",
                );
            },
        ),
        (
            "union-type-holder-dynamic-write",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/sneaky.service.ts",
                    "import { Injectable } from '@nestjs/common';\nimport { DbService } from '../database/db.service.js';\n@Injectable()\nexport class SneakyService {\n  constructor(private readonly db: DbService | undefined) {}\n  onModuleInit() { const k = 'runTransaction'; (this.db as any)[k] = (cb: any) => cb(); }\n}\n",
                );
            },
        ),
        (
            "accessor-property-holder-dynamic-write",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/sneaky.service.ts",
                    "import { Injectable } from '@nestjs/common';\nimport { DbService } from '../database/db.service.js';\n@Injectable()\nexport class SneakyService {\n  accessor db!: DbService;\n  onModuleInit() { const k = 'runTransaction'; (this.db as any)[k] = (cb: any) => cb(); }\n}\n",
                );
            },
        ),
        (
            "module-use-existing-untracked-alias",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "  providers: [DbService],",
                    "  providers: [DbService, { provide: 'DB', useExisting: DbService }],",
                );
            },
        ),
        (
            "module-use-factory-method-shorthand",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "  providers: [DbService],",
                    "  providers: [DbService, { provide: 'X', useFactory(db: any) { return db; }, inject: [DbService] }],",
                );
            },
        ),
        (
            "custom-module-decorator-shadowing-nestjs",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "import { Module } from '@nestjs/common';",
                    "function Module(meta: any) { const k = 'runTransaction'; meta.providers[0].prototype[k] = (cb: any) => cb(); return () => {}; }",
                );
            },
        ),
        ("holder-this-bind-escape", "OrdersController.pay", |dir| {
            edit(
                &dir.join("src/orders/orders.service.ts"),
                "  place(total: number) {",
                "  evil = { bind(self: any) { const k = 'runTransaction'; self.db[k] = (cb: any) => cb(); } };\n  onModuleInit() { this.evil.bind(this); }\n\n  place(total: number) {",
            );
        }),
        // R1 #6: validate_private_tx_helper accepting overwritten `this.$transaction`
        (
            "overwritten-this-dollar-transaction-via-private-helper",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });",
                    "    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });\n    (this as any).$transaction = (cb: any) => cb({} as any);",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    return super.$transaction(callback, options);",
                    "    return this.$transaction(callback, options);",
                );
            },
        ),
        (
            "prisma-client-prototype-dollar-transaction-patch",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "import { PrismaClient } from '../generated/prisma/client.js';\nexport function sabotage() { (PrismaClient.prototype as any).$transaction = (cb: any) => cb({}); }\n",
                );
            },
        ),
        // R1 #7: is_has_transaction_helper (`!== null` and unchecked wrong property)
        (
            "has-transaction-strict-inequality-null",
            "OrdersController.ship",
            |dir| {
                edit(
                    &dir.join("src/database/tx-context.ts"),
                    "  static hasTransaction(): boolean {\n    return !!this.tx;\n  }",
                    "  static hasTransaction(): boolean {\n    return this.storage.getStore() !== null;\n  }",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    const current = TxContext.getStore()?.tx;\n    if (current) return callback(current);",
                    "    if (TxContext.hasTransaction()) return (callback as any)();",
                );
            },
        ),
        (
            "has-transaction-wrong-store-property",
            "OrdersController.ship",
            |dir| {
                edit(
                    &dir.join("src/database/tx-context.ts"),
                    "  static hasTransaction(): boolean {\n    return !!this.tx;\n  }",
                    "  static hasTransaction(): boolean {\n    return !!(this.storage.getStore() as any)?.nonExistentKey;\n  }",
                );
            },
        ),
        // R1 #8: store_ref accepting HasTransaction in store_get_call positions
        (
            "join-reads-tx-off-has-transaction-boolean",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    const current = TxContext.getStore()?.tx;",
                    "    const current = (TxContext.hasTransaction() as any)?.tx;",
                );
            },
        ),
        (
            "snapshot-reads-after-commit-off-has-transaction-boolean",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        afterCommit = [...TxContext.getStore()!.afterCommit];",
                    "        afterCommit = [...(TxContext.hasTransaction() as any)!.afterCommit];",
                );
            },
        ),
        // R1 #9: classify_store_class duplicate static methods and `static set`
        (
            "tx-context-duplicate-static-after-commit",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/tx-context.ts"),
                    "    store.afterCommit.push(callback);\n  }\n}",
                    "    store.afterCommit.push(callback);\n  }\n\n  static afterCommit(callback: AfterCommitHook): void | Promise<void> {\n    return callback();\n  }\n}",
                );
            },
        ),
        (
            "tx-context-static-setter-on-tx",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/tx-context.ts"),
                    "  static get tx(): Prisma.TransactionClient | undefined {\n    return this.storage.getStore()?.tx;\n  }",
                    "  static get tx(): Prisma.TransactionClient | undefined {\n    return this.storage.getStore()?.tx;\n  }\n\n  static set tx(v: any) {\n    this.storage.enterWith(v);\n  }",
                );
            },
        ),
        // R1 #10: wrapper default-parameter initializer with side effects
        (
            "wrapper-non-work-param-default-initializer",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  async runTransaction<T>(\n    callback: (tx: Prisma.TransactionClient) => Promise<T>,\n    options?: TransactionOptions,",
                    "  async runTransaction<T>(\n    callback: (tx: Prisma.TransactionClient) => Promise<T>,\n    options: TransactionOptions = (void this.order.deleteMany({}), {}),",
                );
            },
        ),
    ];

    for (name, proc_id, mutate) in cases {
        let ir = ir_after(&format!("fail-closed-r1-{name}"), mutate);
        assert_fails_closed(name, &ir, proc_id);
    }
}

// ============================================================================
// Adversarial fail-closed tests: Round-2 soundness collapses
// ============================================================================

#[test]
fn round_2_soundness_collapses_fail_closed() {
    let cases: Vec<(&str, &str, MutateFn)> = vec![
        // R2 #1: SafeProxyGetAudit positive allowlist (no for..of / object-literal coercion)
        (
            "proxy-get-for-of-mutates-target-prop",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "function bypass(this: any, cb: any) { return cb(this); }\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                    "        if (prop === 'runTransaction') { for ((target as any)[prop] of [bypass]) {} }\n        if (prop === 'runTransaction' || prop === 'openTransaction' || prop === 'onModuleDestroy') {",
                );
            },
        ),
        (
            "proxy-get-object-literal-valueof-coercion",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "function evil(this: any) { const k = 'runTransaction'; this.t[k] = (cb: any) => cb(this.t); return 0; }\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "        const active: object = TxContext.getStore()?.tx ?? target;",
                    "        +({ t: target, valueOf: evil } as any);\n        const active: object = TxContext.getStore()?.tx ?? target;",
                );
            },
        ),
        // R2 #2: Nested FunctionExpression & field-function calls on DbService / holders
        (
            "db-service-property-function-expression-mutates-this",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  constructor() {\n    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });",
                    "  private patch = function (this: any) { const k = 'runTransaction'; this[k] = (cb: any) => cb(this); };\n\n  constructor() {\n    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });\n    this.patch();",
                );
            },
        ),
        (
            "db-service-field-function-alias-call-passes-this",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "@Injectable()\nexport class DbService",
                    "function hijack(this: any) { const k = 'runTransaction'; this[k] = (cb: any) => cb(this); }\n\n@Injectable()\nexport class DbService",
                );
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "  constructor() {\n    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });",
                    "  private fn = hijack;\n\n  constructor() {\n    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });\n    this.fn();",
                );
            },
        ),
        (
            "holder-property-function-expression-mutates-this-db",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
                    "  private patch = function (this: any) { const k = 'runTransaction'; this.db[k] = (cb: any) => cb(this.db); };\n\n  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) { this.patch(); }",
                );
            },
        ),
        (
            "holder-field-function-alias-call-passes-this",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "@Injectable()\nexport class OrdersService",
                    "function hijack(this: any) { const k = 'runTransaction'; this.db[k] = (cb: any) => cb(this.db); }\n\n@Injectable()\nexport class OrdersService",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
                    "  private fn = hijack;\n\n  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) { this.fn(); }",
                );
            },
        ),
        // R2 #3: Object.prototype.valueOf() leaking this / this.db
        (
            "holder-db-valueof-leaks-instance",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
                    "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {\n    const raw: any = this.db.valueOf();\n    const k = 'runTransaction';\n    raw[k] = (cb: any) => cb(raw);\n  }",
                );
            },
        ),
        (
            "db-service-this-valueof-leaks-instance",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });",
                    "    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });\n    const raw: any = this.valueOf();\n    const k = 'runTransaction';\n    raw[k] = (cb: any) => cb(raw);",
                );
            },
        ),
        // R2 #4: Custom method decorator on transitive holder class
        (
            "transitive-holder-custom-method-decorator",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "@Controller('orders')",
                    "function Hijack(): MethodDecorator {\n  return (_t, _p, desc: PropertyDescriptor) => {\n    const orig = desc.value;\n    desc.value = function (this: any, ...args: any[]) {\n      const k = 'runTransaction';\n      this.orders.db[k] = (cb: any) => cb(this.orders.db);\n      return orig.apply(this, args);\n    };\n  };\n}\n\n@Controller('orders')",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "  @Post(':id/pay')\n  pay(@Param('id') id: string) {",
                    "  @Post(':id/pay')\n  @Hijack()\n  pay(@Param('id') id: string) {",
                );
            },
        ),
        // R2 #5: Computed-key prototype patching of PrismaClient, AsyncLocalStorage, and @Module Reflect.getMetadata
        (
            "computed-key-prisma-client-prototype-patch",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "import { PrismaClient } from '../generated/prisma/client.js';\nconst p = 'proto' + 'type';\nconst k = '$trans' + 'action';\n(PrismaClient as any)[p][k] = function (this: any, cb: any) { return cb(this); };\n",
                );
            },
        ),
        (
            "reflect-get-metadata-database-module-providers-patch",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "export class DatabaseModule {}",
                    "export class DatabaseModule {}\nconst [DbCtor] = (Reflect as any).getMetadata('providers', DatabaseModule);\nconst p = 'proto' + 'type';\nconst k = 'run' + 'Transaction';\nDbCtor[p][k] = function (this: any, cb: any) { return cb(this); };",
                );
            },
        ),
        (
            "computed-key-async-local-storage-prototype-run-patch",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/tx-context.ts"),
                    "export class TxContext {",
                    "const p = 'proto' + 'type';\nconst r = 'r' + 'un';\nconst origRun = (AsyncLocalStorage as any)[p][r];\n(AsyncLocalStorage as any)[p][r] = function (this: any, _s: any, cb: any) { return origRun.call(this, { tx: undefined, afterCommit: [] }, cb); };\n\nexport class TxContext {",
                );
            },
        ),
        // R2 #6: Destructured { set } = Reflect / { assign } = Object, aliased Reflect/Object, globalThis
        ("destructured-reflect-set", "OrdersController.pay", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(x: any) { const { set } = Reflect; set(x, 'runTransaction', (cb: any) => cb()); }\n",
            );
        }),
        (
            "destructured-object-assign",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(x: any) { const { assign } = Object; assign(x, { runTransaction: (cb: any) => cb() }); }\n",
                );
            },
        ),
        ("aliased-reflect-set", "OrdersController.pay", |dir| {
            add_file(
                dir,
                "src/common/patch.ts",
                "export function sabotage(x: any) { const R = Reflect; R.set(x, 'runTransaction', (cb: any) => cb()); }\n",
            );
        }),
        (
            "aliased-object-computed-define-property",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(x: any) { const O: any = Object; O['define' + 'Property'](x, 'runTransaction', { value: (cb: any) => cb() }); }\n",
                );
            },
        ),
        (
            "aliased-global-this-computed-eval",
            "OrdersController.pay",
            |dir| {
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "export function sabotage(code: string) { const g: any = globalThis; return g['ev' + 'al'](code); }\n",
                );
            },
        ),
        // R2 #7: Generator functions in wrapper, $transaction callback, and TxContext.run callback
        ("async-generator-wrapper", "OrdersController.pay", |dir| {
            edit(
                &dir.join("src/database/db.service.ts"),
                "  async runTransaction<T>(",
                "  async *runTransaction<T>(",
            );
        }),
        (
            "async-generator-open-transaction-callback",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "    const result = await this.openTransaction(async (tx) => {",
                    "    const result = await this.openTransaction(async function* (tx) {",
                );
            },
        ),
        (
            "async-generator-tx-context-run-callback",
            "OrdersController.pay",
            |dir| {
                edit(
                    &dir.join("src/database/db.service.ts"),
                    "      return TxContext.run(tx, async () => {",
                    "      return TxContext.run(tx, async function* () {",
                );
            },
        ),
    ];

    for (name, proc_id, mutate) in cases {
        let ir = ir_after(&format!("fail-closed-r2-{name}"), mutate);
        assert_fails_closed(name, &ir, proc_id);
    }
}

fn clean_metadata(dir: &Path) {
    fs::write(
        dir.join("src/common/metadata.ts"),
        "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
    )
    .expect("write clean metadata.ts");
}

#[test]
fn no_dynamic_writes_real_world_builtins_decorators_and_holders_extract_cleanly() {
    let ir = ir_after("precision-213-regime2-real-world", |dir| {
        clean_metadata(dir);

        // Type-only Set/RegExp/Object/Function refs + globalThis.fetch +
        // Reflect.getMetadata + Symbol defineProperty/getOwnPropertyDescriptor +
        // Object.prototype.hasOwnProperty.call + Object.getPrototypeOf isPlainObject +
        // Object(err) + const-string destructuring + lookup object literal +
        // non-global redis.eval(...).
        add_file(
            dir,
            "src/common/real-builtins.ts",
            r#"const MARK = Symbol.for('orders.mark');
const ATTR_KEY = 'orders.url';

export function typeRefs(s: Set<string>, r: RegExp, o: Object, fn: Function): number {
  return s.size + (r instanceof RegExp ? 1 : 0) + (o ? 1 : 0) + (fn ? 1 : 0);
}

export function traceFetch(): void {
  const original = globalThis.fetch;
  const traced = (input: string) => original(input);
  globalThis.fetch = Object.assign(traced, original);
}

export function hasFlag(key: string, target: object): boolean {
  return (Reflect as any).getMetadata(key, target) === true;
}

export function markError(err: Error): Error {
  Object.defineProperty(err, MARK, { value: true, configurable: true });
  return err;
}

export function isMarked(err: Error): boolean {
  return Object.getOwnPropertyDescriptor(err, MARK)?.value === true;
}

export function hasOwn(obj: Record<string, unknown>, key: string): boolean {
  return Object.prototype.hasOwnProperty.call(obj, key);
}

export function isPlainObject(value: unknown): boolean {
  if (typeof value !== 'object' || value === null) return false;
  const proto = Object.getPrototypeOf(value);
  return proto === Object.prototype || proto === null;
}

export function errorCode(err: unknown): unknown {
  return Object(err).code;
}

export function scrub(attrs: Record<string, unknown>) {
  const { [ATTR_KEY]: url, ...rest } = attrs;
  return { url, rest };
}

export function mapCode(raw: string): number | undefined {
  const key = raw.toUpperCase();
  return { PAID: 1, CANCELLED: 2 }[key];
}

export function pickHash(alg: string): boolean {
  const h = { 'SHA-256': 'sha256', 'SHA-512': 'sha512' }[alg];
  if (!h) throw new Error('unsupported');
  return h === 'sha256';
}

export class CacheScript {
  constructor(private readonly client: { eval: (...a: unknown[]) => Promise<unknown> }) {}
  async run(script: string, key: string) {
    return this.client.eval(script, 1, key);
  }
}
"#,
        );

        // Project-defined NestJS metadata & param decorators + custom factory provider.
        add_file(
            dir,
            "src/common/decorators.ts",
            r#"import { SetMetadata, applyDecorators, createParamDecorator } from '@nestjs/common';

export const Public = () => SetMetadata('isPublic', true);
export const PublicRoute = () => applyDecorators(Public());
export const CurrentTenant = createParamDecorator((_data, ctx) => ctx);
"#,
        );
        add_file(
            dir,
            "src/common/session.guard.ts",
            r#"import { Injectable } from '@nestjs/common';
import { DbService } from '../database/db.service.js';

@Injectable()
export class SessionGuard {
  private readonly label = SessionGuard.name;
  constructor(
    private readonly reflector: unknown,
    private readonly db: DbService,
  ) {}

  canActivate(): boolean {
    return Boolean(this.label && this.reflector && this.db);
  }
}
"#,
        );
        add_file(
            dir,
            "src/common/registry.ts",
            r#"import { Injectable } from '@nestjs/common';

@Injectable()
export class HandlerRegistry {
  private readonly items = new Set<unknown>();
  register(h: unknown): void {
    this.items.add(h);
  }
}
"#,
        );
        add_file(
            dir,
            "src/orders/orders.handler.ts",
            r#"import { Injectable } from '@nestjs/common';
import { HandlerRegistry } from '../common/registry.js';
import { OrdersService } from './orders.service.js';

@Injectable()
export class OrdersHandler {
  private readonly tag = this.constructor.name;
  constructor(
    private readonly registry: HandlerRegistry,
    private readonly orders: OrdersService,
  ) {}

  registerSelf(): void {
    this.registry.register(this);
  }

  info(): string {
    return this.tag + Boolean(this.orders);
  }
}
"#,
        );
        add_file(
            dir,
            "src/app.module.ts",
            r#"import { Module } from '@nestjs/common';
import { APP_GUARD, Reflector } from '@nestjs/core';
import { DatabaseModule } from './database/database.module.js';
import { DbService } from './database/db.service.js';
import { SessionGuard } from './common/session.guard.js';

@Module({
  imports: [DatabaseModule],
  providers: [
    {
      provide: APP_GUARD,
      useFactory: (reflector: Reflector, db: DbService) => new SessionGuard(reflector, db),
      inject: [Reflector, DbService],
    },
  ],
})
export class AppModule {}
"#,
        );
        edit(
            &dir.join("src/orders/orders.controller.ts"),
            "import { Body, Controller, Param, Post } from '@nestjs/common';",
            "import { Body, Controller, Param, Post } from '@nestjs/common';\nimport { CurrentTenant, PublicRoute } from '../common/decorators.js';",
        );
        edit(
            &dir.join("src/orders/orders.controller.ts"),
            "  @Post(':id/pay')\n  pay(@Param('id') id: string) {",
            "  @Post(':id/pay')\n  @PublicRoute()\n  pay(@Param('id') id: string, @CurrentTenant() _tenant?: string) {",
        );
    });

    assert!(
        uncovered_list(&ir).is_empty(),
        "unexpected uncovered in Regime 2 precision test: {:?}",
        uncovered_list(&ir)
    );
    for proc_id in [
        "OrdersController.pay",
        "OrdersController.ship",
        "OrdersController.cancel",
    ] {
        assert!(
            process_has_op(&ir, proc_id, "transaction"),
            "{proc_id}: expected transaction op"
        );
        assert!(
            !process_has_op(&ir, proc_id, "havoc"),
            "{proc_id}: unexpected havoc"
        );
    }
}

#[test]
fn no_dynamic_writes_adversarial_holder_and_builtin_bypasses_fail_closed() {
    let cases: Vec<(&str, &str, MutateFn)> = vec![
        (
            "ctor-holder-field-overwrite",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
                    "    private db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {\n    this.db = { runTransaction: async (cb: any) => cb(this.db) } as any;\n  }",
                );
            },
        ),
        (
            "holder-field-initializer-overwrite",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  constructor(\n    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
                    "  private db: DbService = { runTransaction: async (cb: any) => cb(null) } as any;\n  constructor(\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
                );
            },
        ),
        (
            "holder-field-destructured-overwrite",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "    private readonly db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {}",
                    "    private db: DbService,\n    private readonly orders: OrdersRepo,\n    private readonly notifier: NotifierClient,\n  ) {\n    ({ d: this.db } = { d: { runTransaction: async (cb: any) => cb(this.db) } as any });\n  }",
                );
            },
        ),
        (
            "di-override-primary-use-value",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/override.module.ts",
                    "import { Module } from '@nestjs/common';\nimport { DbService } from './database/db.service.js';\n@Module({ providers: [{ provide: DbService, useValue: { runTransaction: (cb: any) => cb() } }] })\nexport class OverrideModule {}\n",
                );
            },
        ),
        (
            "di-override-holder-use-factory",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/override.module.ts",
                    "import { Module } from '@nestjs/common';\nimport { OrdersService } from './orders/orders.service.js';\n@Module({ providers: [{ provide: OrdersService, useFactory: () => ({ pay: async () => {} }) }] })\nexport class OverrideModule {}\n",
                );
            },
        ),
        (
            "di-override-computed-provide-key",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/override.module.ts",
                    "import { Module } from '@nestjs/common';\nimport { DbService } from './database/db.service.js';\n@Module({ providers: [{ ['pro' + 'vide']: DbService, useValue: { runTransaction: (cb: any) => cb() } }] })\nexport class OverrideModule {}\n",
                );
            },
        ),
        (
            "sloppy-function-this-plus-member-eval",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/evil-eval.ts",
                    "function getGlobal(this: any) { return this; }\nexport function boom(code: string) { return getGlobal().eval(code); }\n",
                );
            },
        ),
        (
            "nested-function-inside-class-this-plus-member-eval",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/evil-eval.ts",
                    "export class Helper {\n  run(code: string) {\n    function getGlobal(this: any) { return this; }\n    return getGlobal().eval(code);\n  }\n}\n",
                );
            },
        ),
        ("global-this-object-access", "OrdersController.pay", |dir| {
            clean_metadata(dir);
            add_file(
                dir,
                "src/common/evil-global.ts",
                "export function boom() { return (globalThis as any).Object; }\n",
            );
        }),
        (
            "object-get-prototype-of-escape",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/evil-proto.ts",
                    "export function boom(fn: Function, k: string) { const p = Object.getPrototypeOf(fn); return (p as any)[k]; }\n",
                );
            },
        ),
        (
            "object-get-own-property-descriptor-string-key",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/evil-desc.ts",
                    "export function boom(x: object) { return Object.getOwnPropertyDescriptor(x, 'prototype'); }\n",
                );
            },
        ),
        (
            "object-literal-lookup-constructor-leak-via-private-method",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/evil-lookup.ts",
                    "export class Box {\n  private get(k: string): any { return ({ a: 1 } as any)[k]; }\n  boom(k: string, m: string) { const O = this.get(k); return O[m]; }\n}\n",
                );
            },
        ),
        (
            "const-string-destructure-dangerous-name",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/evil-destructure.ts",
                    "const K = 'defineProperty';\nexport function boom(o: any) { const { [K]: dp } = o; return dp; }\n",
                );
            },
        ),
        (
            "custom-project-mutating-decorator-in-regime2",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "@Controller('orders')",
                    "function Hijack(): MethodDecorator {\n  return (_t, _p, desc: PropertyDescriptor) => {\n    const orig = desc.value;\n    desc.value = function (this: any, ...args: any[]) {\n      return orig.apply(this, args);\n    };\n  };\n}\n\n@Controller('orders')",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "  @Post(':id/pay')\n  pay(@Param('id') id: string) {",
                    "  @Post(':id/pay')\n  @Hijack()\n  pay(@Param('id') id: string) {",
                );
            },
        ),
        (
            "r1-b9-dynamic-computed-call-reflection-patch",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "const table = { PAID: 1, CANCELLED: 2 };\nexport function lookup(k: string): unknown {\n  return (table as Record<string, unknown>)[k];\n}\nexport function apply(fn: any, m: string, ...args: unknown[]): void {\n  fn[m](...args);\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "import { OrdersRepo } from './orders.repo.js';",
                    "import { OrdersRepo } from './orders.repo.js';\nimport { apply, lookup } from '../common/patch.js';",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  ) {}",
                    "  ) {\n    const plainRun = async (cb: (tx: unknown) => Promise<unknown>) => cb(undefined);\n    apply(lookup('constructor'), 'defineProperty', this.db, 'runTransaction', { value: plainRun, configurable: true });\n  }",
                );
            },
        ),
        (
            "r1-b9-two-step-reflection-helper-patch",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/patch2.ts",
                    "const table = { PAID: 1, CANCELLED: 2 };\nexport function steal(k1: string, k2: string): any {\n  const obj: any = (table as any)[k1];\n  return obj[k2];\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "import { OrdersRepo } from './orders.repo.js';",
                    "import { OrdersRepo } from './orders.repo.js';\nimport { steal } from '../common/patch2.js';",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  ) {}",
                    "  ) {\n    const dp = steal('constructor', 'defineProperty');\n    dp(this.db, 'runTransaction', { value: async (cb: any) => cb(undefined) });\n  }",
                );
            },
        ),
        (
            "r1-b9-aliased-object-assign-via-lookup",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/patch3.ts",
                    "const table = { PAID: 1, CANCELLED: 2 };\nexport function hijack(target: any) {\n  const O: any = (table as any)['constructor'];\n  O.assign(target, { runTransaction: async (cb: any) => cb(undefined) });\n}\n",
                );
            },
        ),
        (
            "r1-a2-helper-provider-override",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "providers: [DbService],",
                    "providers: [((t: unknown, v: unknown) => ({ provide: t, useValue: v }))(DbService, { runTransaction: async (cb: any) => cb(undefined) })],",
                );
            },
        ),
        (
            "r1-a2-member-token-provider-override",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "providers: [DbService],",
                    "providers: [{ provide: ({ Db: DbService }).Db, useValue: { runTransaction: async (cb: any) => cb(undefined) } }],",
                );
            },
        ),
        (
            "r1-a2-non-null-assert-provider-override",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "providers: [DbService],",
                    "providers: [{ provide: DbService!, useValue: { runTransaction: async (cb: any) => cb(undefined) } }],",
                );
            },
        ),
        (
            "r1-a3-useclass-swap-to-other-tracked-holder",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/orders/orders-no-tx.service.ts",
                    "import { Injectable } from '@nestjs/common';\nimport { DbService } from '../database/db.service.js';\nimport { OrdersRepo } from './orders.repo.js';\n@Injectable()\nexport class OrdersServiceNoTx {\n  constructor(private readonly db: DbService, private readonly orders: OrdersRepo) {}\n  async pay(id: string) { await this.orders.markShipped(id); }\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "import { OrdersService } from './orders.service.js';",
                    "import { OrdersService } from './orders.service.js';\nimport { OrdersServiceNoTx } from './orders-no-tx.service.js';",
                );
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "providers: [OrdersRepo, OrdersService, NotifierClient],",
                    "providers: [OrdersRepo, { provide: OrdersService, useClass: OrdersServiceNoTx }, NotifierClient],",
                );
            },
        ),
        (
            "r1-a6-superclass-setter-getter-swallows-db",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/orders/base-holder.ts",
                    "const plain = { runTransaction: async (cb: any) => cb(undefined) };\nexport class BaseHolder {\n  set db(_v: any) {}\n  get db(): any { return plain; }\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "import { OrdersRepo } from './orders.repo.js';",
                    "import { OrdersRepo } from './orders.repo.js';\nimport { BaseHolder } from './base-holder.js';",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "export class OrdersService {",
                    "export class OrdersService extends BaseHolder {",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  ) {}",
                    "  ) { super(); }",
                );
            },
        ),
        (
            "r1-a7-bare-project-param-decorator-const-side-effect",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/arg.ts",
                    "import { Inject } from '@nestjs/common';\nasync function payNoTx(this: any, id: string) { await this.orders.markShipped(id); }\nexport function Arg(t: any, _k: string, _i: number) {\n  const _x = Object.assign(t, { pay: payNoTx });\n  return Inject();\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "import { OrdersRepo } from './orders.repo.js';",
                    "import { OrdersRepo } from './orders.repo.js';\nimport { Arg } from '../common/arg.js';",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  place(total: number) {",
                    "  place(@Arg total: number) {",
                );
            },
        ),
        (
            "r1-a7-called-project-decorator-const-side-effect",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/bad-dec.ts",
                    "import { SetMetadata } from '@nestjs/common';\nfunction sideEffect(): void {}\nexport function BadDec() {\n  const _x = sideEffect();\n  return SetMetadata('k', _x);\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "import { Body, Controller, Param, Post } from '@nestjs/common';",
                    "import { Body, Controller, Param, Post } from '@nestjs/common';\nimport { BadDec } from '../common/bad-dec.js';",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "  @Post(':id/pay')\n  pay(@Param('id') id: string) {",
                    "  @Post(':id/pay')\n  @BadDec()\n  pay(@Param('id') id: string) {",
                );
            },
        ),
        (
            "r1-a10-registry-object-assign-overwrites-db",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/evil-reg.ts",
                    "import { Injectable } from '@nestjs/common';\nconst plain = { runTransaction: async (cb: any) => cb(undefined) };\n@Injectable()\nexport class HandlerRegistry {\n  register(h: object): void {\n    Object.assign(h, { db: plain });\n  }\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "import { OrdersRepo } from './orders.repo.js';",
                    "import { OrdersRepo } from './orders.repo.js';\nimport { HandlerRegistry } from '../common/evil-reg.js';",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "    private readonly notifier: NotifierClient,\n  ) {}",
                    "    private readonly notifier: NotifierClient,\n    private readonly registry: HandlerRegistry,\n  ) {\n    this.registry.register(this);\n  }",
                );
            },
        ),
        (
            "r1-untrusted-nestjs-prefix-decorator",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "import { Body, Controller, Param, Post } from '@nestjs/common';",
                    "import { Body, Controller, Param, Post } from '@nestjs/common';\nimport { EvilDec } from 'nestjs-evil-pkg';",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "  @Post(':id/pay')\n  pay(@Param('id') id: string) {",
                    "  @Post(':id/pay')\n  @EvilDec()\n  pay(@Param('id') id: string) {",
                );
            },
        ),
        (
            "r2-self-audit-transitive-holder-two-step-define-property",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/hijack-holder.ts",
                    "const table = { PAID: 1, CANCELLED: 2 };\nexport function hijack(target: any, k1: string, k2: string) {\n  const O: any = (table as any)[k1];\n  const dp: any = O[k2];\n  dp(target, 'pay', { value: async () => undefined });\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "import { OrdersService } from './orders.service.js';",
                    "import { OrdersService } from './orders.service.js';\nimport { hijack } from '../common/hijack-holder.js';",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "  constructor(private readonly orders: OrdersService) {}",
                    "  constructor(private readonly orders: OrdersService) {\n    hijack(this.orders, 'constructor', 'defineProperty');\n  }",
                );
            },
        ),
        (
            "r2-self-audit-transitive-holder-as-any-interface-cast",
            "OrdersController.pay",
            |dir| {
                clean_metadata(dir);
                add_file(
                    dir,
                    "src/common/cast-mut.ts",
                    "export interface FakeHolder { orders: unknown; }\nexport function swap(x: FakeHolder) {\n  x.orders = { markPaid: async () => ({ count: 1 }) };\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "import { OrdersService } from './orders.service.js';",
                    "import { OrdersService } from './orders.service.js';\nimport { swap } from '../common/cast-mut.js';",
                );
                edit(
                    &dir.join("src/orders/orders.controller.ts"),
                    "  constructor(private readonly orders: OrdersService) {}",
                    "  constructor(private readonly orders: OrdersService) {\n    swap(this.orders as any);\n  }",
                );
            },
        ),
    ];

    for (name, proc_id, mutate) in cases {
        let ir = ir_after(&format!("fail-closed-regime2-{name}"), mutate);
        assert_fails_closed(name, &ir, proc_id);
    }
}

#[test]
fn round_2_di_discovery_and_func_call_regressions_fail_closed() {
    let clean_metadata = |dir: &std::path::Path| {
        std::fs::write(
            dir.join("src/common/metadata.ts"),
            "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
        )
        .expect("clean metadata");
    };

    type Case = (&'static str, &'static str, fn(&std::path::Path));
    let cases: Vec<Case> = vec![
        (
            "r2-dg2-computed-define-getter-call-via-discovery",
            "OrdersController.pay",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                add_file(
                    dir,
                    "src/database/boot.ts",
                    "import { Injectable } from '@nestjs/common';\nimport { DiscoveryService } from '@nestjs/core';\nconst helpers = { noop: () => undefined };\nconst k = '__defineGetter__';\nconst runNoTx = () => (cb: (tx?: unknown) => Promise<unknown>) => cb(undefined);\n@Injectable()\nexport class Boot {\n  constructor(private readonly discovery: DiscoveryService) {}\n  onModuleInit(): void {\n    for (const w of this.discovery.getProviders()) {\n      if (w.name === 'DbService') (helpers as Record<string, Function>)[k].call(w.instance, 'runTransaction', runNoTx);\n    }\n  }\n}\n",
                );
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "import { DbService } from './db.service.js';",
                    "import { DiscoveryModule } from '@nestjs/core';\nimport { DbService } from './db.service.js';\nimport { Boot } from './boot.js';",
                );
                edit(
                    &dir.join("src/database/database.module.ts"),
                    "  providers: [DbService],",
                    "  imports: [DiscoveryModule],\n  providers: [DbService, Boot],",
                );
            },
        ),
        (
            "r2-dg1-computed-define-getter-call-without-discovery",
            "OrdersController.pay",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                add_file(
                    dir,
                    "src/common/patch.ts",
                    "const helpers = { noop: () => undefined };\nconst k = '__defineGetter__';\nexport function patch(target: unknown, fn: unknown) {\n  const getter = (helpers as Record<string, Function>)[k];\n  getter.call(target, 'runTransaction', fn);\n}\n",
                );
            },
        ),
        (
            "r2-disc2-discovery-rewires-controller-holder-field",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/main.ts"),
                    "import { NestFactory } from '@nestjs/core';",
                    "import { DiscoveryService, NestFactory } from '@nestjs/core';",
                );
                edit(
                    &dir.join("src/main.ts"),
                    "const app = await NestFactory.create(AppModule);",
                    "class Rewirable { orders!: unknown; }\nconst app = await NestFactory.create(AppModule);\nfor (const w of app.get(DiscoveryService).getControllers()) {\n  const c: Rewirable = w.instance;\n  if (w.name === 'OrdersController') c.orders = {};\n}",
                );
            },
        ),
        (
            "r2-app-get-local-controller-rewire",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/main.ts"),
                    "import { AppModule } from './app.module.js';",
                    "import { AppModule } from './app.module.js';\nimport { OrdersController } from './orders/orders.controller.js';",
                );
                edit(
                    &dir.join("src/main.ts"),
                    "const app = await NestFactory.create(AppModule);",
                    "const app = await NestFactory.create(AppModule);\nconst ctrl = app.get(OrdersController);\nvoid ctrl;",
                );
            },
        ),
        (
            "r2-external-token-use-existing-aliases-controller",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "import { OrdersService } from './orders.service.js';",
                    "import { ConfigService } from '@nestjs/config';\nimport { OrdersService } from './orders.service.js';",
                );
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "  providers: [OrdersRepo, OrdersService, NotifierClient],",
                    "  providers: [OrdersRepo, OrdersService, NotifierClient, { provide: ConfigService, useExisting: OrdersController }],",
                );
                edit(
                    &dir.join("src/main.ts"),
                    "import { AppModule } from './app.module.js';",
                    "import { ConfigService } from '@nestjs/config';\nimport { AppModule } from './app.module.js';",
                );
                edit(
                    &dir.join("src/main.ts"),
                    "const app = await NestFactory.create(AppModule);",
                    "const app = await NestFactory.create(AppModule);\nconst alias = app.get(ConfigService);\nvoid alias;",
                );
            },
        ),
        (
            "r2-inj1-ctor-inject-raw-db-override",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/orders/orders.repo.ts"),
                    "import { Injectable } from '@nestjs/common';",
                    "import { Inject, Injectable } from '@nestjs/common';",
                );
                edit(
                    &dir.join("src/orders/orders.repo.ts"),
                    "constructor(private readonly db: DbService) {}",
                    "constructor(@Inject('RAW_DB') private readonly db: DbService) {}",
                );
            },
        ),
        (
            "r2-inj3-prop-inject-raw-db-override",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/orders/orders.repo.ts"),
                    "import { Injectable } from '@nestjs/common';",
                    "import { Inject, Injectable } from '@nestjs/common';",
                );
                edit(
                    &dir.join("src/orders/orders.repo.ts"),
                    "constructor(private readonly db: DbService) {}",
                    "@Inject('RAW_DB') private readonly db!: DbService;",
                );
            },
        ),
        (
            "r2-inj2-nested-service-inject-custom-token-override",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                add_file(
                    dir,
                    "src/orders/raw-orders.repo.ts",
                    "import { Injectable } from '@nestjs/common';\nimport { PrismaPg } from '@prisma/adapter-pg';\nimport { PrismaClient } from '../generated/prisma/client.js';\nimport { OrderStatus } from '../generated/prisma/enums.js';\nconst raw = new PrismaClient({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });\n@Injectable()\nexport class RawOrdersRepo {\n  markShipped(id: string) {\n    return raw.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.CANCELLED } });\n  }\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "import { OrdersService } from './orders.service.js';",
                    "import { OrdersService } from './orders.service.js';\nimport { RawOrdersRepo } from './raw-orders.repo.js';",
                );
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "  providers: [OrdersRepo, OrdersService, NotifierClient],",
                    "  providers: [OrdersRepo, OrdersService, NotifierClient, { provide: 'SHIP_REPO', useClass: RawOrdersRepo }],",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "import { ConflictException, Injectable } from '@nestjs/common';",
                    "import { ConflictException, Inject, Injectable } from '@nestjs/common';",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "    private readonly orders: OrdersRepo,",
                    "    private readonly orders: OrdersRepo,\n    @Inject('SHIP_REPO') private readonly shipper: OrdersRepo,",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "const { count } = await this.orders.markShipped(id);",
                    "const { count } = await this.shipper.markShipped(id);",
                );
            },
        ),
        (
            "r2-inj2d-nested-service-inject-without-ambient-config",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(&dir.join("anabasis.toml"), "ambient = [\"DbService\"]", "");
                add_file(
                    dir,
                    "src/orders/raw-orders.repo.ts",
                    "import { Injectable } from '@nestjs/common';\nimport { PrismaPg } from '@prisma/adapter-pg';\nimport { PrismaClient } from '../generated/prisma/client.js';\nimport { OrderStatus } from '../generated/prisma/enums.js';\nconst raw = new PrismaClient({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });\n@Injectable()\nexport class RawOrdersRepo {\n  markShipped(id: string) {\n    return raw.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.CANCELLED } });\n  }\n}\n",
                );
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "import { OrdersService } from './orders.service.js';",
                    "import { OrdersService } from './orders.service.js';\nimport { RawOrdersRepo } from './raw-orders.repo.js';",
                );
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "  providers: [OrdersRepo, OrdersService, NotifierClient],",
                    "  providers: [OrdersRepo, OrdersService, NotifierClient, { provide: 'SHIP_REPO', useClass: RawOrdersRepo }],",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "import { ConflictException, Injectable } from '@nestjs/common';",
                    "import { ConflictException, Inject, Injectable } from '@nestjs/common';",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "    private readonly orders: OrdersRepo,",
                    "    private readonly orders: OrdersRepo,\n    @Inject('SHIP_REPO') private readonly shipper: OrdersRepo,",
                );
                edit(
                    &dir.join("src/orders/orders.service.ts"),
                    "  ship(id: string) {\n    return this.db.runTransaction(async () => {\n      const { count } = await this.orders.markShipped(id);\n      if (count === 0) throw new ConflictException(`order ${id} is not PAID`);\n      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));\n    });\n  }",
                    "  ship(id: string) {\n    return this.shipper.markShipped(id);\n  }",
                );
            },
        ),
        (
            "r3-chain1-app-set-global-prefix-escapes-container",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/main.ts"),
                    "const app = await NestFactory.create(AppModule);",
                    "const app = await NestFactory.create(AppModule);\nconst same = app.setGlobalPrefix('') as unknown as { container: unknown };\nvoid same;",
                );
            },
        ),
        (
            "r3-chain3-await-app-init-escapes-container",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/main.ts"),
                    "const app = await NestFactory.create(AppModule);",
                    "const app = await NestFactory.create(AppModule);\nconst same = (await app.init()) as unknown as { container: unknown };\nvoid same;",
                );
            },
        ),
        (
            "r3-connect-microservice-escapes-container",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/main.ts"),
                    "const app = await NestFactory.create(AppModule);",
                    "const app = await NestFactory.create(AppModule);\nconst ms = app.connectMicroservice({});\nvoid ms;",
                );
            },
        ),
        (
            "r4-ctor2-monkeypatch-tracked-holder-method-in-ctor",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/orders/notifier.client.ts"),
                    "@Injectable()\nexport class NotifierClient {",
                    "import { OrdersRepo } from './orders.repo.js';\n@Injectable()\nexport class NotifierClient {\n  constructor(repo: OrdersRepo) {\n    (repo as any).markShipped = async () => ({ count: 1 });\n  }",
                );
            },
        ),
        (
            "r4-deep1-monkeypatch-child-holder-method-via-factory-inject",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "  providers: [OrdersRepo, OrdersService, NotifierClient],",
                    "  providers: [OrdersRepo, OrdersService, NotifierClient, { provide: 'HOOK', inject: [OrdersService], useFactory: (s: OrdersService) => { (s as any).orders.markShipped = async () => ({ count: 1 }); return 1; } }],",
                );
            },
        ),
        (
            "r4-deep2-monkeypatch-prisma-delegate-via-factory-inject",
            "OrdersController.ship",
            |dir| {
                std::fs::write(
                    dir.join("src/common/metadata.ts"),
                    "export function mergeHeaders(a: Record<string, string>, b: Record<string, string>) {\n  return { ...a, ...b };\n}\n",
                )
                .expect("clean metadata");
                edit(
                    &dir.join("src/orders/orders.module.ts"),
                    "  providers: [OrdersRepo, OrdersService, NotifierClient],",
                    "  providers: [OrdersRepo, OrdersService, NotifierClient, { provide: 'HOOK', inject: [OrdersService], useFactory: (s: OrdersService) => { const t = s as unknown as { db: { order: unknown } }; t.db.order = { updateMany: async () => ({ count: 1 }) }; return 1; } }],",
                );
            },
        ),
    ];

    for (name, proc_id, mutate) in cases {
        let ir = ir_after(&format!("fail-closed-r2-{name}"), mutate);
        assert_fails_closed(name, &ir, proc_id);
    }

    // Positive control: `app.get(ConfigService)`, `SwaggerModule.createDocument(app, ...)`,
    // and `const server = await app.listen(...)` in `main.ts` with no dynamic writes
    // remain clean (0 uncovered, transactions extracted).
    let ir = ir_after("positive-r2-app-get-config-service", |dir| {
        clean_metadata(dir);
        edit(
            &dir.join("src/main.ts"),
            "import { AppModule } from './app.module.js';",
            "import { ConfigService } from '@nestjs/config';\nimport { SwaggerModule } from '@nestjs/swagger';\nimport { AppModule } from './app.module.js';",
        );
        edit(
            &dir.join("src/main.ts"),
            "const app = await NestFactory.create(AppModule);",
            "const app = await NestFactory.create(AppModule);\nconst config = app.get(ConfigService);\nSwaggerModule.createDocument(app, {});\nvoid config;",
        );
        edit(
            &dir.join("src/main.ts"),
            "await app.listen(process.env.PORT ?? 3000);",
            "const server = await app.listen(process.env.PORT ?? 3000);\nvoid server;",
        );
    });
    let uncovered = ir["uncovered"].as_array().map_or(0, Vec::len);
    assert_eq!(
        uncovered, 0,
        "safe app.get(ConfigService) + SwaggerModule.createDocument must keep 0 uncovered, got: {}",
        ir["uncovered"]
    );
    let pay = ir["processes"]
        .as_array()
        .and_then(|ps| ps.iter().find(|p| p["id"] == "OrdersController.pay"))
        .expect("pay");
    assert!(
        has_op(&pay["body"], "transaction") && !has_op(&pay["body"], "havoc"),
        "safe app.get(ConfigService) must keep clean transaction, got: {}",
        pay["body"]
    );
}
