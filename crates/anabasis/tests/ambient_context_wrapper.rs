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

