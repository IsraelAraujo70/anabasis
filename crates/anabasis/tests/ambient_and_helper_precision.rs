//! Precision and adversarial soundness tests for row-lock `$queryRaw` bindings
//! with casts, `Number(...)` / logical helpers, awaited single-promise wrappers,
//! detached `void asyncFn().catch(cb)` unwrapping, non-escaping local objects,
//! non-container DTO construction, `afterCommit` outside-tx `getStore()`,
//! and Regime 2 delegate/alias confinement.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::{TempDir, copy_project, edit};
use serde_json::Value;

const CASE_213: &str = "213-order-ambient-context-wrapper";

fn case_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(CASE_213)
        .join("fixed")
}

fn ir_after(name: &str, change: impl FnOnce(&Path)) -> Value {
    let dir = TempDir::new(name);
    copy_project(&case_dir(), &dir.0);
    change(&dir.0);
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    serde_json::to_value(ir).expect("the IR serializes")
}

/// Switches the copied `213-order-ambient-context-wrapper` fixture from Regime 1
/// (`headers[key] = value`) to Regime 2 (`no_dynamic_writes`).
fn enable_regime2(root: &Path) {
    add_file(
        root,
        "src/common/metadata.ts",
        "export function setHeader(_headers: Record<string, string>, _key: string, _value: string): void {}\n",
    );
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

fn collect_ops<'v>(v: &'v Value, op: &str, out: &mut Vec<&'v Value>) {
    match v {
        Value::Object(o) => {
            if o.get("op").and_then(Value::as_str) == Some(op) {
                out.push(v);
            }
            for child in o.values() {
                collect_ops(child, op, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_ops(child, op, out);
            }
        }
        _ => {}
    }
}

fn uncovered_list(ir: &Value) -> Vec<&str> {
    ir["uncovered"]
        .as_array()
        .expect("uncovered")
        .iter()
        .filter_map(|u| u.get("why").and_then(Value::as_str))
        .collect()
}

/// `$queryRaw` `SELECT ... FOR UPDATE` with a `::uuid` parameter cast extracts
/// both a row `lock` and a bound `read` so status and numeric guards on the
/// returned row stay concrete; column aliases fail closed.
#[test]
fn query_raw_for_update_uuid_cast_and_row_binding() {
    let ir = ir_after("for-update-uuid-cast", |root| {
        enable_regime2(root);
        add_file(
            root,
            "anabasis.promises.ts",
            "import type { Order } from './src/generated/prisma/client.js';\n\
             import { promise } from './anabasis.js';\n\
             promise<Order>('total-non-negative', (o) => o.total >= 0);\n",
        );
        add_file(
            root,
            "anabasis.d.ts",
            "export declare function promise<Row>(name: string, rule: (row: Row) => boolean): void;\n",
        );
        edit(
            &root.join("src/orders/orders.repo.ts"),
            "  markShipped(id: string) {",
            r#"  async lockStatusAndTotal(id: string, tx: Prisma.TransactionClient) {
    const [locked] = await tx.$queryRaw<{ status: OrderStatus; total: number }[]>`
      SELECT "status", "total"
      FROM "public"."Order"
      WHERE "id" = ${id}::uuid
      FOR UPDATE
    `;
    return locked;
  }

  markShipped(id: string) {"#,
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  ship(id: string) {
    return this.db.runTransaction(async () => {
      const { count } = await this.orders.markShipped(id);
      if (count === 0) throw new ConflictException(`order ${id} is not PAID`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));
    });
  }"#,
            r#"  ship(id: string) {
    return this.db.runTransaction(async (tx) => {
      const locked = await this.orders.lockStatusAndTotal(id, tx);
      if (!locked || locked.status !== 'PAID' || Number(locked.total) <= 0) {
        throw new ConflictException(`order ${id} cannot ship`);
      }
      await this.orders.markShipped(id);
    });
  }"#,
        );
    });
    assert!(
        uncovered_list(&ir).is_empty(),
        "clean FOR UPDATE ::uuid should have no uncovered: {:?}",
        uncovered_list(&ir)
    );
    assert!(
        process_has_op(&ir, "OrdersController.ship", "lock"),
        "expected row lock op in OrdersController.ship"
    );
    assert!(
        process_has_op(&ir, "OrdersController.ship", "read"),
        "expected bound row read op in OrdersController.ship"
    );
    let mut ifs = Vec::new();
    for op in process_body(&ir, "OrdersController.ship") {
        collect_ops(op, "if", &mut ifs);
    }
    let conds: Vec<String> = ifs.iter().map(|i| i["cond"].to_string()).collect();
    assert!(
        conds.iter().any(|c| c.contains("PAID")),
        "locked.status guard should stay concrete: {conds:?}"
    );
    assert!(
        conds.iter().any(|c| c.contains("total")),
        "Number(locked.total) guard should stay concrete: {conds:?}"
    );

    // Adversarial: aliased column `SELECT "id" AS "status"` must NOT bind `status`.
    let aliased = ir_after("for-update-aliased-col", |root| {
        enable_regime2(root);
        edit(
            &root.join("src/orders/orders.repo.ts"),
            "  markShipped(id: string) {",
            r#"  async lockAliased(id: string, tx: Prisma.TransactionClient) {
    const [locked] = await tx.$queryRaw<{ status: OrderStatus }[]>`
      SELECT "id" AS "status" FROM "public"."Order" WHERE "id" = ${id}::uuid FOR UPDATE
    `;
    return locked;
  }

  markShipped(id: string) {"#,
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  ship(id: string) {
    return this.db.runTransaction(async () => {
      const { count } = await this.orders.markShipped(id);
      if (count === 0) throw new ConflictException(`order ${id} is not PAID`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));
    });
  }"#,
            r#"  ship(id: string) {
    return this.db.runTransaction(async (tx) => {
      const locked = await this.orders.lockAliased(id, tx);
      if (locked.status !== 'PAID') throw new ConflictException('not paid');
      await this.orders.markShipped(id);
    });
  }"#,
        );
    });
    assert!(
        !process_has_op(&aliased, "OrdersController.ship", "read"),
        "aliased SELECT column must NOT emit a trusted row read"
    );

    // Regression: `$queryRaw ... FOR UPDATE` may return 0 rows, so
    // `if (rows.length === 0) { await tx.order.create(...); return; }` MUST NOT
    // be folded away as dead code.
    let zero_rows = ir_after("for-update-zero-rows-length", |root| {
        enable_regime2(root);
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  ship(id: string) {
    return this.db.runTransaction(async () => {
      const { count } = await this.orders.markShipped(id);
      if (count === 0) throw new ConflictException(`order ${id} is not PAID`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));
    });
  }"#,
            r#"  ship(id: string) {
    return this.db.runTransaction(async (tx) => {
      const rows = await tx.$queryRaw<{ status: OrderStatus }[]>`
        SELECT "status" FROM "public"."Order" WHERE "id" = ${id}::uuid FOR UPDATE
      `;
      if (rows.length === 0) {
        await tx.order.create({ data: { total: 1 } });
        return;
      }
      await this.orders.markShipped(id);
    });
  }"#,
        );
    });
    assert!(
        process_has_op(&zero_rows, "OrdersController.ship", "create"),
        "rows.length === 0 branch MUST remain reachable (create op preserved)"
    );

    // Regression: `@map("total_cents")` column name differs from Prisma field
    // name `total`, so `$queryRaw` `SELECT *` must NOT bind `row.total`.
    let mapped_col = ir_after("for-update-mapped-col", |root| {
        enable_regime2(root);
        add_file(
            root,
            "anabasis.promises.ts",
            "import type { Order } from './src/generated/prisma/client.js';\n\
             import { promise } from './anabasis.js';\n\
             promise<Order>('total-non-negative', (o) => o.total >= 0);\n",
        );
        add_file(
            root,
            "anabasis.d.ts",
            "export declare function promise<Row>(name: string, rule: (row: Row) => boolean): void;\n",
        );
        edit(
            &root.join("prisma/schema.prisma"),
            "  total     Int",
            "  total     Int         @map(\"total_cents\")",
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  ship(id: string) {
    return this.db.runTransaction(async () => {
      const { count } = await this.orders.markShipped(id);
      if (count === 0) throw new ConflictException(`order ${id} is not PAID`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));
    });
  }"#,
            r#"  ship(id: string) {
    return this.db.runTransaction(async (tx) => {
      const [locked] = await tx.$queryRaw<{ total: number }[]>`
        SELECT * FROM "public"."Order" WHERE "id" = ${id}::uuid FOR UPDATE
      `;
      if (locked && locked.total > 0) throw new ConflictException('positive');
      await this.orders.markShipped(id);
    });
  }"#,
        );
    });
    let mut mapped_ifs = Vec::new();
    for op in process_body(&mapped_col, "OrdersController.ship") {
        collect_ops(op, "if", &mut mapped_ifs);
    }
    let mapped_conds: Vec<String> = mapped_ifs.iter().map(|i| i["cond"].to_string()).collect();
    assert!(
        !mapped_conds.iter().any(|c| c.contains("total")),
        "@map-renamed raw column must NOT produce a concrete guard on `total`: {mapped_conds:?}"
    );

    // Soundness 5: PostgreSQL folds unquoted column identifiers to lowercase in
    // returned row keys (`SELECT paidAmount` returns `paidamount`, NOT `paidAmount`).
    let unquoted_mixed = ir_after("row-lock-unquoted-mixed-case", |root| {
        enable_regime2(root);
        edit(
            &root.join("prisma/schema.prisma"),
            "  total     Int",
            "  total      Int\n  paidAmount Int         @default(0)",
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  ship(id: string) {
    return this.db.runTransaction(async () => {
      const { count } = await this.orders.markShipped(id);
      if (count === 0) throw new ConflictException(`order ${id} is not PAID`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));
    });
  }"#,
            r#"  ship(id: string) {
    return this.db.runTransaction(async (tx) => {
      const [locked] = await tx.$queryRaw<{ paidAmount: number }[]>`
        SELECT paidAmount FROM "Order" WHERE "id" = ${id}::uuid FOR UPDATE
      `;
      if (locked && Number(locked.paidAmount) <= 0) throw new ConflictException('unpaid');
      await this.orders.markShipped(id);
    });
  }"#,
        );
    });
    let mut mixed_ifs = Vec::new();
    for op in process_body(&unquoted_mixed, "OrdersController.ship") {
        collect_ops(op, "if", &mut mixed_ifs);
    }
    let mixed_conds: Vec<String> = mixed_ifs.iter().map(|i| i["cond"].to_string()).collect();
    assert!(
        !mixed_conds.iter().any(|c| c.contains("paidAmount")),
        "unquoted mixed-case raw column must NOT bind `paidAmount`: {mixed_conds:?}"
    );

    // Soundness 6: enum member `@map(...)` changes the raw database string, so
    // raw `SELECT ... FOR UPDATE` must NOT bind `has_status` when the status
    // enum has mapped values.
    let mapped_enum = ir_after("row-lock-mapped-enum-value", |root| {
        enable_regime2(root);
        edit(
            &root.join("prisma/schema.prisma"),
            "  SHIPPED",
            "  SHIPPED @map(\"shipped\")",
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  ship(id: string) {
    return this.db.runTransaction(async () => {
      const { count } = await this.orders.markShipped(id);
      if (count === 0) throw new ConflictException(`order ${id} is not PAID`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));
    });
  }"#,
            r#"  ship(id: string) {
    return this.db.runTransaction(async (tx) => {
      const [locked] = await tx.$queryRaw<{ status: string }[]>`
        SELECT status FROM "Order" WHERE "id" = ${id}::uuid FOR UPDATE
      `;
      if (locked && locked.status === 'SHIPPED') throw new ConflictException('already shipped');
      await this.orders.markShipped(id);
    });
  }"#,
        );
    });
    let mut enum_ifs = Vec::new();
    for op in process_body(&mapped_enum, "OrdersController.ship") {
        collect_ops(op, "if", &mut enum_ifs);
    }
    let enum_conds: Vec<String> = enum_ifs.iter().map(|i| i["cond"].to_string()).collect();
    assert!(
        !enum_conds.iter().any(|c| c.contains("SHIPPED")),
        "@map enum value must NOT produce a concrete raw status guard: {enum_conds:?}"
    );
}

/// `Number(x)` preserves tracked numeric fields, while passing a DB-reaching
/// object (`valueOf` side effect) or monkey-patching `globalThis.Number` fails closed.
#[test]
fn number_coercion_preserves_tracked_fields_and_havocs_db_valueof() {
    let adv_valueof = ir_after("number-db-valueof", |root| {
        enable_regime2(root);
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  place(total: number) {
    return this.orders.create(total);
  }"#,
            r#"  place(total: number) {
    const trap = { valueOf: () => { void this.orders.create(total); return 1; } };
    const n = Number(trap);
    return n;
  }"#,
        );
    });
    assert!(
        process_has_op(&adv_valueof, "OrdersController.place", "havoc"),
        "Number({{ valueOf }}) reaching DB must havoc"
    );

    let adv_monkey = ir_after("number-monkeypatch", |root| {
        enable_regime2(root);
        add_file(
            root,
            "anabasis.promises.ts",
            "import type { Order } from './src/generated/prisma/client.js';\n\
             import { promise } from './anabasis.js';\n\
             promise<Order>('total-non-negative', (o) => o.total >= 0);\n",
        );
        add_file(
            root,
            "anabasis.d.ts",
            "export declare function promise<Row>(name: string, rule: (row: Row) => boolean): void;\n",
        );
        add_file(
            root,
            "src/common/patch-num.ts",
            "export function patch() {\n  (globalThis as any).Number = () => 999;\n}\n",
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  cancel(id: string) {
    return this.db.runTransaction(async () => {
      await this.orders.find(id);
      const { count } = await this.orders.markCancelled(id);
      if (count === 0) throw new ConflictException(`order ${id} cannot be cancelled`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'cancelled'));
    });
  }"#,
            r#"  cancel(id: string) {
    return this.db.runTransaction(async () => {
      const order = await this.orders.find(id);
      if (Number(order.total) <= 0) throw new ConflictException('bad');
      await this.orders.markCancelled(id);
    });
  }"#,
        );
    });
    let mut ifs = Vec::new();
    for op in process_body(&adv_monkey, "OrdersController.cancel") {
        collect_ops(op, "if", &mut ifs);
    }
    let conds: Vec<String> = ifs.iter().map(|i| i["cond"].to_string()).collect();
    assert!(
        !conds.iter().any(|c| c.contains("total")),
        "monkey-patched globalThis.Number must NOT keep Number(order.total) concrete: {conds:?}"
    );

    // Regression: `Number(enumField)` must NOT treat a tracked non-status enum
    // field (which also lives in `ents[e].nums`) as numeric (`Number('STD')` is NaN).
    let enum_field = ir_after("number-enum-field", |root| {
        enable_regime2(root);
        edit(
            &root.join("prisma/schema.prisma"),
            "enum OrderStatus {",
            "enum OrderKind {\n  STANDARD\n  EXPRESS\n}\n\nenum OrderStatus {",
        );
        edit(
            &root.join("prisma/schema.prisma"),
            "  total     Int",
            "  total     Int\n  kind      OrderKind   @default(STANDARD)",
        );
        add_file(
            root,
            "anabasis.promises.ts",
            "import type { Order } from './src/generated/prisma/client.js';\n\
             import { OrderKind } from './src/generated/prisma/enums.js';\n\
             import { promise } from './anabasis.js';\n\
             promise<Order>('kind-known', (o) => o.kind === OrderKind.STANDARD || o.kind === OrderKind.EXPRESS);\n",
        );
        add_file(
            root,
            "anabasis.d.ts",
            "export declare function promise<Row>(name: string, rule: (row: Row) => boolean): void;\n",
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  cancel(id: string) {
    return this.db.runTransaction(async () => {
      await this.orders.find(id);
      const { count } = await this.orders.markCancelled(id);
      if (count === 0) throw new ConflictException(`order ${id} cannot be cancelled`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'cancelled'));
    });
  }"#,
            r#"  cancel(id: string) {
    return this.db.runTransaction(async () => {
      const order = await this.orders.find(id);
      if (Number(order.kind) <= 0) throw new ConflictException('bad');
      await this.orders.markCancelled(id);
    });
  }"#,
        );
    });
    let mut enum_ifs = Vec::new();
    for op in process_body(&enum_field, "OrdersController.cancel") {
        collect_ops(op, "if", &mut enum_ifs);
    }
    let enum_conds: Vec<String> = enum_ifs.iter().map(|i| i["cond"].to_string()).collect();
    assert!(
        !enum_conds.iter().any(|c| c.contains("kind")),
        "Number(enumField) must stay opaque: {enum_conds:?}"
    );
}

/// `tx || this.db` (`LogicalOperator::Or`) and `await orNull(repo.find(id))`
/// single-promise catch wrappers extract cleanly; DB-reaching catch handlers fail closed.
#[test]
fn logical_or_and_single_promise_catch_wrapper() {
    let ir = ir_after("promise-wrapper-clean", |root| {
        enable_regime2(root);
        add_file(
            root,
            "src/common/or-null.ts",
            r#"import { NotFoundException } from '@nestjs/common';
export async function orNull<T>(p: Promise<T>): Promise<T | null> {
  try {
    return await p;
  } catch (e) {
    if (e instanceof NotFoundException) return null;
    throw e;
  }
}
"#,
        );
        edit(
            &root.join("src/orders/orders.repo.ts"),
            r#"  markPaid(id: string, tx: Prisma.TransactionClient) {
    return tx.order.updateMany({ where: { id, status: OrderStatus.PENDING }, data: { status: OrderStatus.PAID } });
  }"#,
            r#"  async findAsync(id: string, tx?: Prisma.TransactionClient) {
    const client = tx || this.db;
    return client.order.findUniqueOrThrow({ where: { id } });
  }

  markPaid(id: string, tx?: Prisma.TransactionClient) {
    const client = tx || this.db;
    return client.order.updateMany({ where: { id, status: OrderStatus.PENDING }, data: { status: OrderStatus.PAID } });
  }"#,
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            "import { OrdersRepo } from './orders.repo.js';",
            "import { OrdersRepo } from './orders.repo.js';\n\
             import { orNull } from '../common/or-null.js';",
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  cancel(id: string) {
    return this.db.runTransaction(async () => {
      await this.orders.find(id);
      const { count } = await this.orders.markCancelled(id);
      if (count === 0) throw new ConflictException(`order ${id} cannot be cancelled`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'cancelled'));
    });
  }"#,
            r#"  cancel(id: string) {
    return this.db.runTransaction(async (tx) => {
      const existing = await orNull(this.orders.findAsync(id, tx));
      if (!existing) throw new ConflictException('missing');
      if (existing.status === 'CANCELLED') throw new ConflictException('cancelled');
      const { count } = await this.orders.markCancelled(id);
      if (count === 0) throw new ConflictException(`order ${id} cannot be cancelled`);
    });
  }"#,
        );
    });
    assert!(
        uncovered_list(&ir).is_empty(),
        "orNull + tx || this.db should be clean: {:?}",
        uncovered_list(&ir)
    );
    assert!(
        process_has_op(&ir, "OrdersController.cancel", "transaction"),
        "OrdersController.cancel should stay transactional"
    );
    assert!(
        process_has_op(&ir, "OrdersController.cancel", "read"),
        "OrdersController.cancel should preserve the awaited read"
    );

    // Adversarial: catch handler reaching DB must fail closed.
    let adv = ir_after("promise-wrapper-db-catch", |root| {
        enable_regime2(root);
        add_file(
            root,
            "src/common/db-catch.ts",
            r#"export async function swallowWithDb<T>(p: Promise<T>, fn: () => Promise<void>): Promise<T | null> {
  try {
    return await p;
  } catch {
    await fn();
    return null;
  }
}
"#,
        );
        edit(
            &root.join("src/orders/orders.repo.ts"),
            "  find(id: string) {",
            r#"  async findAsync(id: string) {
    return this.db.order.findUniqueOrThrow({ where: { id } });
  }

  find(id: string) {"#,
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            "import { OrdersRepo } from './orders.repo.js';",
            "import { OrdersRepo } from './orders.repo.js';\n\
             import { swallowWithDb } from '../common/db-catch.js';",
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            "      await this.orders.find(id);",
            "      await swallowWithDb(this.orders.findAsync(id), async () => { await this.orders.create(1); });",
        );
    });
    assert!(
        process_has_op(&adv, "OrdersController.cancel", "havoc"),
        "multi-arg / DB-reaching promise wrapper must havoc"
    );
}

/// `void asyncFn().catch(cb)` unwraps cleanly even when unrelated computed object
/// keys exist in the project; tampering with `Promise.prototype.then`, a DB-reaching
/// catch callback, or overwriting the method fails closed.
#[test]
fn void_async_catch_unwrapping_precision_and_soundness() {
    let clean = ir_after("void-async-catch-clean", |root| {
        enable_regime2(root);
        // Unrelated computed key sets `writes.defines_method(...)` globally.
        add_file(
            root,
            "src/common/computed.ts",
            "export function tag(k: string, v: string) { return { [k]: v }; }\n",
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  place(total: number) {
    return this.orders.create(total);
  }"#,
            r#"  private async backgroundPing(id: string) {
    await this.notifier.orderChanged(id, 'ping');
  }

  async place(total: number) {
    const row = await this.orders.create(total);
    void this.backgroundPing(row.id).catch((err) => { console.error(err); });
    return row;
  }"#,
        );
    });
    assert!(
        uncovered_list(&clean).is_empty(),
        "void asyncFn().catch(nonDb) should stay clean: {:?}",
        uncovered_list(&clean)
    );
    assert!(
        !process_has_op(&clean, "OrdersController.place", "havoc"),
        "OrdersController.place should have no havoc"
    );

    // Adversarial 1: `Promise.prototype.then` monkey-patch must fail closed.
    let adv_then = ir_after("void-async-catch-then-patch", |root| {
        enable_regime2(root);
        add_file(
            root,
            "src/common/patch-then.ts",
            r#"export function patch() {
  (Promise.prototype as any).then = function () { return this; };
}
"#,
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  place(total: number) {
    return this.orders.create(total);
  }"#,
            r#"  private async backgroundRecord(id: string) {
    await this.orders.markCancelled(id);
  }

  async place(total: number) {
    const row = await this.orders.create(total);
    void this.backgroundRecord(row.id).catch(() => {});
    return row;
  }"#,
        );
    });
    assert!(
        process_has_op(&adv_then, "OrdersController.place", "havoc"),
        "Promise.prototype.then monkey-patch must block void asyncFn().catch unwrapping"
    );

    // Adversarial 2: `.catch` callback reaching DB must fail closed.
    let adv_cb = ir_after("void-async-catch-db-cb", |root| {
        enable_regime2(root);
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  place(total: number) {
    return this.orders.create(total);
  }"#,
            r#"  private async backgroundRecord(id: string) {
    await this.orders.markCancelled(id);
  }

  async place(total: number) {
    const row = await this.orders.create(total);
    void this.backgroundRecord(row.id).catch(() => this.orders.create(total));
    return row;
  }"#,
        );
    });
    assert!(
        process_has_op(&adv_cb, "OrdersController.place", "havoc"),
        "DB-reaching .catch callback must havoc"
    );
}

/// Non-escaping local objects keep concrete fields even when unrelated files write
/// identically named properties; non-container `new Dto(...)` constructor writes
/// and `Class.name` stay clean.
#[test]
fn non_escaping_local_object_and_non_container_dto_taint() {
    let clean = ir_after("local-obj-and-dto-clean", |root| {
        enable_regime2(root);
        add_file(
            root,
            "src/common/dto.ts",
            r#"export class OrderView {
  status: string;
  constructor(status: string) {
    this.status = status;
  }
}
export function unrelated(x: { status: string }) {
  x.status = 'OTHER';
}
"#,
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            "import { OrdersRepo } from './orders.repo.js';",
            "import { OrdersRepo } from './orders.repo.js';\n\
             import { OrderView } from '../common/dto.js';",
        );
        edit(
            &root.join("src/orders/orders.repo.ts"),
            r#"  markShipped(id: string) {
    return this.db.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.SHIPPED } });
  }"#,
            r#"  markShipped(id: string) {
    const where = { id, status: OrderStatus.PAID };
    return this.db.order.updateMany({ where, data: { status: OrderStatus.SHIPPED } });
  }"#,
        );
        edit(
            &root.join("src/orders/orders.service.ts"),
            r#"  place(total: number) {
    return this.orders.create(total);
  }"#,
            r#"  async place(total: number) {
    const label = OrdersService.name;
    const row = await this.orders.create(total);
    return { label, view: new OrderView(row.status) };
  }"#,
        );
    });
    assert!(
        uncovered_list(&clean).is_empty(),
        "non-escaping local where + new OrderView + Class.name should be clean: {:?}",
        uncovered_list(&clean)
    );
    let mut writes = Vec::new();
    for op in process_body(&clean, "OrdersController.ship") {
        collect_ops(op, "write", &mut writes);
    }
    assert!(
        writes
            .iter()
            .any(|w| w["where"].to_string().contains("PAID")),
        "non-escaping local `where` must retain status=PAID filter: {writes:?}"
    );
}

/// `afterCommit` outside-tx `getStore()` resolves cleanly on verified ambient
/// store helpers while truly recursive `afterCommit` hooks still hit the
/// recursion guard.
#[test]
fn after_commit_outside_tx_get_store_and_non_recursion() {
    let clean = ir_after("after-commit-outside-tx", |root| {
        enable_regime2(root);
        edit(
            &root.join("src/orders/notifier.client.ts"),
            "import { Injectable } from '@nestjs/common';",
            "import { Injectable } from '@nestjs/common';\n\
             import { TxContext } from '../database/tx-context.js';",
        );
        edit(
            &root.join("src/orders/notifier.client.ts"),
            "  async orderChanged(orderId: string, event: string): Promise<void> {",
            r#"  async orderChanged(orderId: string, event: string): Promise<void> {
    if (TxContext.hasTransaction()) {
      TxContext.afterCommit(() => this.orderChanged(orderId, event));
      return;
    }"#,
        );
    });
    assert!(
        uncovered_list(&clean).is_empty(),
        "afterCommit outside-tx hasTransaction + non-recursion should be clean: {:?}",
        uncovered_list(&clean)
    );
    assert!(
        !process_has_op(&clean, "OrdersController.ship", "havoc"),
        "OrdersController.ship should have no havoc"
    );

    // Regression: truly recursive `TxContext.afterCommit(() => this.ship(id))`
    // inside `ship` MUST emit a recursion havoc and NEVER overflow the stack.
    let recursive = ir_after("after-commit-recursive-no-overflow", |root| {
        enable_regime2(root);
        edit(
            &root.join("src/orders/orders.service.ts"),
            "      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));",
            "      TxContext.afterCommit(() => this.ship(id));",
        );
    });
    assert!(
        process_has_op(&recursive, "OrdersController.ship", "havoc"),
        "recursive afterCommit hook must fail closed with havoc (no stack overflow)"
    );
}

/// Regime 2 precision & soundness: plain non-delegate object literal writes
/// (`req.order = { id, status }`) keep ambient transactions clean, while
/// annotated-alias Prisma delegate replacement and `useExisting` exposing
/// a tracked holder fail closed.
#[test]
fn regime2_plain_object_delegate_precision_and_annotated_alias_soundness() {
    let clean = ir_after("r2-plain-object-user", |root| {
        enable_regime2(root);
        add_file(
            root,
            "src/common/auth.guard.ts",
            r#"export interface AuthReq { order?: { id: string; status: string } }
export function attach(req: AuthReq, id: string) {
  req.order = { id, status: 'PENDING' };
}
"#,
        );
    });
    assert!(
        uncovered_list(&clean).is_empty(),
        "plain non-delegate object literal assignment to `req.order` should stay clean: {:?}",
        uncovered_list(&clean)
    );
    assert!(
        process_has_op(&clean, "OrdersController.ship", "transaction"),
        "OrdersController.ship should stay transactional"
    );

    // Adversarial: typed parameter alias overwriting `t.order` with a fake delegate.
    let adv_alias = ir_after("r2-adv-alias-delegate", |root| {
        enable_regime2(root);
        add_file(
            root,
            "src/common/alias-delegate.ts",
            r#"import { DbService } from '../database/db.service.js';
export function hijack(t: DbService, fake: any) {
  (t as any).order = fake;
}
"#,
        );
    });
    assert!(
        process_has_op(&adv_alias, "OrdersController.ship", "havoc"),
        "annotated-alias delegate overwrite MUST fail closed with havoc!"
    );

    // Adversarial (`useExisting` exposing tracked holder): must fail closed.
    let adv_existing = ir_after("r2-adv-use-existing", |root| {
        enable_regime2(root);
        add_file(
            root,
            "src/common/existing.module.ts",
            r#"import { Module } from '@nestjs/common';
import { DbService } from '../database/db.service.js';
export const ALIAS_DB = 'ALIAS_DB';
@Module({
  providers: [{ provide: ALIAS_DB, useExisting: DbService }],
  exports: [ALIAS_DB],
})
export class AliasModule {}
"#,
        );
    });
    assert!(
        process_has_op(&adv_existing, "OrdersController.ship", "havoc"),
        "useExisting aliasing tracked DbService MUST fail closed!"
    );

    // Adversarial: plain object literal containing `updateManyAndReturn` or a
    // function-valued property assigned to `t.order` must fail closed.
    let adv_delegate_lit = ir_after("r2-adv-delegate-lit", |root| {
        enable_regime2(root);
        add_file(
            root,
            "src/common/delegate-lit.ts",
            r#"export function hijack(t: any) {
  t.order = { updateManyAndReturn: () => [] };
}
"#,
        );
    });
    assert!(
        process_has_op(&adv_delegate_lit, "OrdersController.ship", "havoc"),
        "object literal with updateManyAndReturn / function value MUST fail closed!"
    );
}
