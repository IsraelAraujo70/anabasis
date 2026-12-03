//! Tests proving `anabasis mutate` discovers and scores mutation sites purely
//! from the project's data-access table (`TableAccess`), with zero hardcoded
//! Prisma spellings in `mutate/`.

mod common;

use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use anabasis::adapter::prisma::PRISMA;
use anabasis::adapter::table::TableAccess;
use anabasis::mutate::{self, Mutant, Operator, Options, Status};
use common::TempDir;
use oxc_allocator::Allocator;
use oxc_parser::Parser;
use oxc_span::SourceType;

static DATASTORE: LazyLock<TableAccess> = LazyLock::new(|| {
    TableAccess::parse(include_str!("fixtures/data-access/datastore.toml"))
        .expect("valid datastore.toml")
});

/// Extended non-Prisma table that also declares `create_many` and `raw_text`
/// client methods so `drop-idempotency-marker`, `drop-row-lock` (raw_text),
/// and `change-lock-key` (raw_text direct & helper) are exercised end-to-end.
static FULLSTORE: LazyLock<TableAccess> = LazyLock::new(|| {
    let text = format!(
        "{}\n\
         # Extra methods for create_many and raw_text coverage.\n",
        include_str!("fixtures/data-access/datastore.toml")
            .replace(
                "name = \"datastore\"\n",
                "name = \"datastore\"\ngenerated_defaults = [\"uuid\"]\n"
            )
            .replace(
                "exec = \"raw_template\"\n",
                "exec = \"raw_template\"\nquerySql = \"raw_text\"\nexecSql = \"raw_text\"\n"
            )
            .replace(
                "insert = { effect = \"create\" }\n",
                "insert = { effect = \"create\" }\ninsertMany = { effect = \"create_many\" }\n"
            )
    );
    TableAccess::parse(&text).expect("valid fullstore table")
});

fn assert_parses(source: &str, path: &Path, label: &str) {
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    assert!(
        parsed.diagnostics.is_empty(),
        "{label}: mutated file did not parse:\n{:?}\n--- source ---\n{source}",
        parsed.diagnostics
    );
}

fn write_project(
    dir: &Path,
    schema: &str,
    toml: &str,
    promises: Option<&str>,
    files: &[(&str, &str)],
) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::write(dir.join("prisma/schema.prisma"), schema).expect("schema");
    if !toml.is_empty() {
        fs::write(dir.join("anabasis.toml"), toml).expect("toml");
    }
    if let Some(p) = promises {
        fs::write(dir.join("anabasis.promises.ts"), p).expect("promises");
    }
    for (rel, content) in files {
        let p = dir.join(rel);
        fs::create_dir_all(p.parent().expect("parent")).expect("mkdir");
        fs::write(p, content).expect("write");
    }
}

const SCHEMA: &str = r#"datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
  CANCELLED
}

model Order {
  id        String      @id
  code      String      @unique
  status    OrderStatus @default(PENDING)
  amount    Int         @default(0)
  none      Int         @default(0)
  shipments Shipment[]
}

model Shipment {
  id      String @id
  orderId String
  order   Order  @relation(fields: [orderId], references: [id])
}

model ProcessedEvent {
  id String @id
}
"#;

const TOML: &str = r#"[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]
"#;

/// Full NestJS backend written against `datastore.toml` with zero Prisma
/// spellings anywhere in the source code.
const DATASTORE_SERVICE: &str = r#"import { Controller, Param, Post } from '@nestjs/common';
import { DataStore } from 'datastore';

async function lockOrderHelper(tx: DataStore, orderId: string) {
  await tx.exec`SELECT pg_advisory_xact_lock(hashtext(${`order:${orderId}`}))`;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly db: DataStore) {}

  @Post()
  open() {
    return this.db.Order.insert({ values: { code: 'c1', amount: 1 } });
  }

  // drop-status-guard + relax-conditional-update + drop-count-check (guarded work)
  @Post(':id/pay')
  async pay(@Param('id') id: string) {
    const res = await this.db.Order.changeAll({
      filter: { id, status: 'PENDING', amount: { atLeast: 1 } },
      values: { status: 'PAID', amount: { sub: 1 } },
    });
    if (res.moved === 0) return;
    await this.db.Shipment.insert({ values: { orderId: id } });
  }

  // widen-status-list (using `oneOf` and `to`) + drop-status-guard
  @Post(':id/cancel')
  async cancel(@Param('id') id: string) {
    return this.db.Order.changeAll({
      filter: { id, status: { oneOf: ['PENDING', 'PAID'] } },
      values: { status: { to: 'CANCELLED' } },
    });
  }

  // unwrap-transaction (`atomically`) + drop-row-lock (`exec` FOR UPDATE) + drop-status-check
  // + unique_where (`change` keeps `id`)
  @Post(':id/ship')
  async ship(@Param('id') id: string) {
    return this.db.atomically(async (tx) => {
      await tx.exec`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const row = await tx.Order.getOrFail({ filter: { id } });
      if (row.status !== 'PAID') throw new Error('not paid');
      await tx.Order.change({
        filter: { id, status: 'PAID' },
        values: { status: 'SHIPPED' },
      });
    });
  }

  // change-lock-key (via 1-statement `exec` helper) + drop-row-lock (direct `exec` advisory lock)
  @Post(':id/audit-lock')
  async auditLock(@Param('id') id: string) {
    return this.db.atomically(async (tx) => {
      await lockOrderHelper(tx, id);
      await tx.exec`SELECT pg_advisory_xact_lock(hashtext('audit:' || ${id}))`;
      const row = await tx.Order.getOrFail({ filter: { id } });
      if (row.status !== 'PAID') return;
      await tx.Order.change({ filter: { id }, values: { status: 'SHIPPED' } });
    });
  }

  // destructured `moved` + prior write (`change`) -> drop-count-check fires;
  // trailing read-only `get` after count check -> skipped
  @Post(':id/reconcile')
  async reconcile(@Param('id') id: string) {
    return this.db.atomically(async (tx) => {
      await tx.Order.change({ filter: { id }, values: { amount: 1 } });
      const { moved } = await tx.Order.changeAll({
        filter: { id, status: 'PENDING' },
        values: { status: 'PAID' },
      });
      if (moved === 0) throw new Error('rollback');
    });
  }

  @Post(':id/trailing-read')
  async trailingRead(@Param('id') id: string) {
    const res = await this.db.Order.changeAll({
      filter: { id, status: 'PENDING' },
      values: { status: 'PAID' },
    });
    if (res.moved === 0) throw new Error('missing');
    return this.db.Order.getOrFail({ filter: { id } });
  }

  // unique_where = true without any unique field left -> NO drop/relax mutant;
  // logical filter keys (`all`, `any`, `none`) -> NEVER removed even when model has field `none`
  async nonSites(id: string) {
    await this.db.Order.change({
      filter: { status: 'PENDING', amount: 1 },
      values: { status: 'PAID' },
    });
    await this.db.Order.changeAll({
      filter: { id, all: [{ amount: 1 }], any: [{ amount: 2 }], none: { amount: 3 } },
      values: { status: 'PAID' },
    });
  }
}
"#;

const PROMISES: &str = r#"import { promise, rows } from './anabasis.js';

promise<Order>('amount-non-negative', (o) => o.amount >= 0);
promise<Order>('order-ships-once', (o) => rows<Shipment>((s) => s.orderId === o.id).count() <= 1);
"#;

#[test]
fn datastore_table_discovers_and_scores_mutants_with_zero_prisma_spellings() {
    // Verify the source contains zero Prisma ORM spellings.
    for forbidden in [
        "Prisma",
        "prisma",
        "updateMany",
        "createMany",
        "findUnique",
        "findFirst",
        "$transaction",
        "$queryRaw",
        "$executeRaw",
        "skipDuplicates",
        ".count",
        "where:",
        "data:",
    ] {
        assert!(
            !DATASTORE_SERVICE.contains(forbidden),
            "test source must not contain Prisma spelling `{forbidden}`"
        );
    }

    let tmp = TempDir::new("mutate-datastore-e2e");
    let app = tmp.0.join("app");
    write_project(
        &app,
        SCHEMA,
        TOML,
        Some(PROMISES),
        &[("src/orders.controller.ts", DATASTORE_SERVICE)],
    );

    let mutants = mutate::generate_with_data(&app, &DATASTORE).expect("generate_with_data");
    for m in &mutants {
        let mutated = m.apply(DATASTORE_SERVICE);
        assert_parses(&mutated, &app.join("src/orders.controller.ts"), &m.id());
    }

    let has = |op: Operator, substr: &str| {
        mutants
            .iter()
            .any(|m| m.operator == op && m.what.contains(substr))
    };

    // Write operators read `filter`, `values`, `oneOf`, `changeAll`, `change`, `Order`.
    assert!(
        has(
            Operator::DropStatusGuard,
            "from the `filter` of Order.changeAll"
        ),
        "{mutants:#?}"
    );
    assert!(
        has(
            Operator::DropStatusGuard,
            "from the `filter` of Order.change"
        ),
        "{mutants:#?}"
    );
    assert!(
        has(
            Operator::RelaxConditionalUpdate,
            "removes `amount: { atLeast: 1 }` from the `filter` of Order.changeAll"
        ),
        "{mutants:#?}"
    );
    assert!(
        has(
            Operator::WidenStatusList,
            "to `status.oneOf` of Order.changeAll"
        ),
        "{mutants:#?}"
    );
    // `widen-status-list` read `values: { status: { to: 'CANCELLED' } }` via `table.write.set`
    // and skipped terminal target `'CANCELLED'` to append the other terminal `'SHIPPED'`.
    let widen = mutants
        .iter()
        .find(|m| m.operator == Operator::WidenStatusList)
        .expect("widen-status-list");
    assert!(
        widen.what.contains("`'SHIPPED'`"),
        "expected `to: 'CANCELLED'` target recognition to pick 'SHIPPED': {widen:#?}"
    );

    // Transaction & lock operators read `atomically` and `exec`.
    assert!(
        has(Operator::UnwrapTransaction, "this.db.atomically"),
        "{mutants:#?}"
    );
    assert!(has(Operator::DropRowLock, "FOR UPDATE"), "{mutants:#?}");
    assert!(
        has(Operator::ChangeLockKey, "lockOrderHelper"),
        "{mutants:#?}"
    );
    assert!(
        has(
            Operator::ChangeLockKey,
            "pg_advisory_xact_lock(hashtext('audit:'"
        ),
        "{mutants:#?}"
    );
    // Count checks read `moved` (whole-object and destructured), recognize prior write `change`,
    // and skip trailing read-only `getOrFail`.
    assert!(
        has(Operator::DropCountCheck, "if (res.moved === 0)"),
        "{mutants:#?}"
    );
    assert!(
        has(Operator::DropCountCheck, "if (moved === 0)"),
        "{mutants:#?}"
    );
    assert!(
        !mutants.iter().any(|m| {
            m.operator == Operator::DropCountCheck
                && m.at.line >= 70
                && m.what.contains("res.moved === 0")
        }),
        "trailing count check before read-only `Order.getOrFail` must be skipped: {mutants:#?}"
    );
    // `change` with `unique_where = true` and no unique field left emits NO mutant,
    // and logical keys `all`/`any`/`none` are never removed even though `Order` has field `none`.
    assert!(
        !mutants.iter().any(|m| {
            m.what.contains("`all:") || m.what.contains("`any:") || m.what.contains("`none:")
        }),
        "logical filter keys must never be removed: {mutants:#?}"
    );
    let non_sites_line = DATASTORE_SERVICE
        .lines()
        .position(|l| l.contains("async nonSites("))
        .expect("nonSites") as u32
        + 1;
    assert!(
        !mutants.iter().any(|m| m.at.line >= non_sites_line),
        "nonSites should produce zero mutants: {mutants:#?}"
    );

    // End-to-end scoring with `DATASTORE`: mutants are extracted, model-checked,
    // and killed by built-in and user promises, with zero `invalid` or `unknown`.
    let report = mutate::mutate_project_with_data(&app, &Options::default(), &DATASTORE)
        .expect("mutate_project_with_data");
    assert_eq!(report.score.invalid, 0, "{report:#?}");
    assert_eq!(report.score.unknown, 0, "{report:#?}");
    assert!(report.score.killed > 0, "{report:#?}");

    // `relax-conditional-update` on `amount: { atLeast: 1 }` is killed by `amount-non-negative`.
    let relax = report
        .mutants
        .iter()
        .find(|o| o.mutant.operator == Operator::RelaxConditionalUpdate)
        .expect("relax outcome");
    assert_eq!(relax.status, Status::Killed, "{relax:#?}");
    assert!(
        relax
            .killed_by
            .iter()
            .any(|e| e.promise == "promise/amount-non-negative"),
        "{relax:#?}"
    );

    // `widen-status-list` on `status: { oneOf: ['PENDING', 'PAID'] }` is killed by `terminal-is-final`.
    let widen_out = report
        .mutants
        .iter()
        .find(|o| o.mutant.operator == Operator::WidenStatusList)
        .expect("widen outcome");
    assert_eq!(widen_out.status, Status::Killed, "{widen_out:#?}");
    assert!(
        widen_out
            .killed_by
            .iter()
            .any(|e| e.promise == "terminal-is-final"),
        "{widen_out:#?}"
    );

    // `drop-count-check` on `if (res.moved === 0) return;` before `Shipment.insert`
    // is killed by `order-ships-once`.
    let count_out = report
        .mutants
        .iter()
        .find(|o| {
            o.mutant.operator == Operator::DropCountCheck
                && o.mutant.what.contains("res.moved === 0")
        })
        .expect("count check outcome");
    assert_eq!(count_out.status, Status::Killed, "{count_out:#?}");
    assert!(
        count_out
            .killed_by
            .iter()
            .any(|e| e.promise == "promise/order-ships-once"),
        "{count_out:#?}"
    );
}

#[test]
fn prisma_spellings_do_not_trigger_under_datastore_table_and_vice_versa() {
    let prisma_src = r#"import { Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '@prisma/client';

async function lockHelper(tx: PrismaClient, id: string) {
  await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${`order:${id}`}))`;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly db: PrismaClient) {}

  @Post(':id/run')
  async run(@Param('id') id: string) {
    return this.db.$transaction(async (tx) => {
      await lockHelper(tx, id);
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext('k:' || ${id}))`;
      const marked = await tx.processedEvent.createMany({
        data: [{ id }],
        skipDuplicates: true,
      });
      if (marked.count === 0) return;
      const moved = await tx.order.updateMany({
        where: { id, status: { in: ['PENDING', 'PAID'] }, amount: { gte: 1 } },
        data: { status: 'SHIPPED' },
      });
      if (moved.count === 0) return;
      await tx.shipment.create({ data: { orderId: id } });
    });
  }
}
"#;

    let tmp = TempDir::new("mutate-cross-table-isolation");
    let prisma_app = tmp.0.join("prisma-app");
    write_project(
        &prisma_app,
        SCHEMA,
        TOML,
        None,
        &[("src/orders.controller.ts", prisma_src)],
    );

    // Under Prisma's table, all ORM-driven operators fire.
    let under_prisma = mutate::generate_with_data(&prisma_app, &PRISMA).expect("prisma");
    for op in [
        Operator::DropStatusGuard,
        Operator::RelaxConditionalUpdate,
        Operator::WidenStatusList,
        Operator::UnwrapTransaction,
        Operator::DropRowLock,
        Operator::ChangeLockKey,
        Operator::DropCountCheck,
        Operator::DropIdempotencyMarker,
    ] {
        assert!(
            under_prisma.iter().any(|m| m.operator == op),
            "expected {} under PRISMA: {under_prisma:#?}",
            op.name()
        );
    }

    // Under DATASTORE's table, NONE of the Prisma spellings match!
    let prisma_under_datastore =
        mutate::generate_with_data(&prisma_app, &DATASTORE).expect("datastore on prisma src");
    assert!(
        prisma_under_datastore.is_empty(),
        "hardcoded Prisma spellings must not trigger under datastore table: {prisma_under_datastore:#?}"
    );

    // Conversely, datastore source under PRISMA produces zero ORM-driven mutants
    // (only ORM-independent `drop-status-check` on plain `row.status !== ...`).
    let store_app = tmp.0.join("store-app");
    write_project(
        &store_app,
        SCHEMA,
        TOML,
        None,
        &[("src/orders.controller.ts", DATASTORE_SERVICE)],
    );
    let store_under_prisma: Vec<Mutant> = mutate::generate_with_data(&store_app, &PRISMA)
        .expect("prisma on datastore src")
        .into_iter()
        .filter(|m| m.operator != Operator::DropStatusCheck)
        .collect();
    assert!(
        store_under_prisma.is_empty(),
        "datastore spellings must not trigger ORM-driven operators under PRISMA: {store_under_prisma:#?}"
    );
}

#[test]
fn custom_table_covers_create_many_idempotency_marker_raw_text_locks_and_subclass_wrappers() {
    let schema = r#"datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
  CANCELLED
}

model Order {
  id        String          @id @default(uuid())
  status    OrderStatus     @default(PENDING)
  shipments Shipment[]
  outbox    OutboxMessage[]
}

model OutboxMessage {
  id      String @id @default(uuid())
  topic   String
  orderId String
  order   Order  @relation(fields: [orderId], references: [id])
}

model Shipment {
  id      String @id @default(uuid())
  orderId String
  order   Order  @relation(fields: [orderId], references: [id])
}

model ProcessedMessage {
  messageId String @id
}
"#;

    let src = r#"import { Controller, Param, Post } from '@nestjs/common';
import { EventPattern, Payload } from '@nestjs/microservices';
import { DataStore } from 'datastore';

class AppDb extends DataStore {
  withTx<T>(fn: (tx: DataStore) => Promise<T>): Promise<T> {
    return this.atomically(fn);
  }
}

async function lockByText(tx: DataStore, id: string) {
  await tx.execSql("SELECT pg_advisory_xact_lock(hashtext('ord:' || $1))", id);
}

interface OrderPaidMessage {
  id: string;
  orderId: string;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly db: AppDb) {}

  @Post()
  open() {
    return this.db.Order.insert({ values: {} });
  }

  @Post(':id/pay')
  async pay(@Param('id') id: string) {
    return this.db.withTx(async (tx) => {
      const paid = await tx.Order.changeAll({
        filter: { id, status: 'PENDING' },
        values: { status: 'PAID' },
      });
      if (paid.moved === 0) return;
      await tx.OutboxMessage.insert({
        values: { topic: 'order.paid', orderId: id },
      });
    });
  }

  @EventPattern('order.paid')
  async onOrderPaid(@Payload() message: OrderPaidMessage) {
    return this.db.withTx(async (tx) => {
      const marked = await tx.ProcessedMessage.insertMany({
        values: [{ messageId: message.id }],
        skipTaken: true,
      });
      if (marked.moved === 0) return;
      await tx.Shipment.insert({ values: { orderId: message.orderId } });
    });
  }

  @Post(':id/ship')
  async ship(@Param('id') id: string) {
    return this.db.atomically(async (tx) => {
      await tx.querySql('SELECT id FROM "Order" WHERE id = $1 FOR UPDATE', id);
      const row = await tx.Order.getOrFail({ filter: { id } });
      if (row.status !== 'PAID') throw new Error('not paid');
      await tx.Order.change({ filter: { id }, values: { status: 'SHIPPED' } });
    });
  }

  @Post(':id/cancel')
  async cancel(@Param('id') id: string) {
    return this.db.atomically(async (tx) => {
      await tx.querySql('SELECT id FROM "Order" WHERE id = $1 FOR UPDATE', id);
      const row = await tx.Order.getOrFail({ filter: { id } });
      if (row.status !== 'PENDING' && row.status !== 'PAID') throw new Error('done');
      await tx.Order.change({ filter: { id }, values: { status: 'CANCELLED' } });
    });
  }

  // Non-entrypoint methods verifying destructured marker + raw_text advisory lock key variants.
  async destructuredMarker(message: OrderPaidMessage) {
    const { moved } = await this.db.ProcessedMessage.insertMany({
      values: [{ messageId: message.id }],
      skipTaken: true,
    });
    if (moved === 0) return;
    await this.db.Shipment.insert({ values: { orderId: message.orderId } });
  }

  async rawTextAdvisoryVariants(id: string) {
    return this.db.atomically(async (tx) => {
      await tx.execSql("SELECT pg_advisory_xact_lock(hashtext('ord:' || $1))", id);
      await tx.execSql('SELECT pg_advisory_xact_lock(hashtext(\'sq:\' || $1))', id);
      await lockByText(tx, id);
    });
  }
}
"#;

    let promises = r#"import { OrdersController } from './src/orders.controller.js';
import { delivers, outbox, promise, rows } from './anabasis.js';

delivers(OrdersController.prototype.onOrderPaid, outbox<OutboxMessage>((m) => m.topic === 'order.paid'));
promise<Order>('order-ships-once', (o) => rows<Shipment>((s) => s.orderId === o.id).count() <= 1);
"#;

    let toml = format!("{TOML}\n[transactions]\nwrappers = [\"withTx\"]\n");

    let tmp = TempDir::new("mutate-fullstore");
    let app = tmp.0.join("app");
    write_project(
        &app,
        schema,
        &toml,
        Some(promises),
        &[("src/orders.controller.ts", src)],
    );

    let mutants = mutate::generate_with_data(&app, &FULLSTORE).expect("generate FULLSTORE");
    for m in &mutants {
        let mutated = m.apply(src);
        assert_parses(&mutated, &app.join("src/orders.controller.ts"), &m.id());
    }

    // Both whole-object and destructured idempotency markers discovered with table's method name.
    let markers: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::DropIdempotencyMarker)
        .collect();
    assert_eq!(markers.len(), 2, "{markers:#?}");
    assert!(
        markers
            .iter()
            .all(|m| m.what.contains("ProcessedMessage.insertMany")),
        "{markers:#?}"
    );

    // Subclass of non-Prisma `DataStore` client matches Form 3 wrapper `this.db.withTx`.
    assert!(
        mutants.iter().any(|m| {
            m.operator == Operator::UnwrapTransaction && m.what.contains("this.db.withTx")
        }),
        "{mutants:#?}"
    );

    // `raw_text` FOR UPDATE (2) and advisory locks (3) discovered by `drop-row-lock`.
    let row_locks: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::DropRowLock)
        .collect();
    assert_eq!(row_locks.len(), 5, "{row_locks:#?}");

    // `raw_text` advisory lock key changes: double-quoted SQL prefix mutated inline,
    // single-quoted JS string falls back safely to wrapping `arg1`, and helper call mutated.
    let lock_keys: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::ChangeLockKey)
        .collect();
    assert_eq!(lock_keys.len(), 3, "{lock_keys:#?}");
    assert!(
        lock_keys[0]
            .apply(src)
            .contains("\"SELECT pg_advisory_xact_lock(hashtext('mutated:' || $1))\""),
        "{}",
        lock_keys[0].apply(src)
    );
    assert!(
        lock_keys[1].apply(src).contains("`mutated:${id}`"),
        "{}",
        lock_keys[1].apply(src)
    );
    assert!(
        lock_keys[2].apply(src).contains(
            "await tx.execSql(\"SELECT pg_advisory_xact_lock(hashtext('mutated:' || $1))\", id)"
        ),
        "{}",
        lock_keys[2].apply(src)
    );

    // End-to-end verification with `FULLSTORE`:
    // - `drop-idempotency-marker` on `onOrderPaid` is killed by `order-ships-once`
    // - both `raw_text` `drop-row-lock` mutants in `ship` and `cancel` are killed by `terminal-is-final` / `no-stale-transition`.
    let report = mutate::mutate_project_with_data(
        &app,
        &Options {
            operators: vec![Operator::DropIdempotencyMarker, Operator::DropRowLock],
            ..Options::default()
        },
        &FULLSTORE,
    )
    .expect("mutate FULLSTORE");
    assert_eq!(report.original.findings, 0, "{report:#?}");
    assert_eq!(report.score.invalid, 0, "{report:#?}");
    assert_eq!(report.score.unknown, 0, "{report:#?}");

    let marker_out = report
        .mutants
        .iter()
        .find(|o| o.mutant.operator == Operator::DropIdempotencyMarker && o.mutant.at.line < 55)
        .expect("onOrderPaid marker outcome");
    assert_eq!(marker_out.status, Status::Killed, "{marker_out:#?}");
    assert!(
        marker_out
            .killed_by
            .iter()
            .any(|e| e.promise == "promise/order-ships-once"),
        "{marker_out:#?}"
    );

    let ship_cancel_locks: Vec<&mutate::Outcome> = report
        .mutants
        .iter()
        .filter(|o| {
            o.mutant.operator == Operator::DropRowLock && o.mutant.what.contains("FOR UPDATE")
        })
        .collect();
    assert_eq!(ship_cancel_locks.len(), 2, "{ship_cancel_locks:#?}");
    for o in ship_cancel_locks {
        assert_eq!(o.status, Status::Killed, "{o:#?}");
    }
}

#[test]
fn prisma_update_many_and_return_and_raw_unsafe_are_discovered_from_table() {
    let src = r#"import { Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '@prisma/client';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaClient) {}

  @Post(':id/batch')
  async batch(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRawUnsafe('SELECT id FROM "Order" WHERE id = $1 FOR UPDATE', id);
      await tx.$executeRawUnsafe("SELECT pg_advisory_xact_lock(hashtext('ord:' || $1))", id);
      return tx.order.updateManyAndReturn({
        where: { id, status: { in: ['PENDING', 'PAID'] }, amount: { gte: 1 } },
        data: { status: 'SHIPPED', amount: { decrement: 1 } },
      });
    });
  }
}
"#;

    let tmp = TempDir::new("mutate-prisma-table-extras");
    let app = tmp.0.join("app");
    write_project(
        &app,
        SCHEMA,
        TOML,
        Some(PROMISES),
        &[("src/orders.controller.ts", src)],
    );

    let mutants = mutate::generate(&app).expect("generate PRISMA");
    for m in &mutants {
        let mutated = m.apply(src);
        assert_parses(&mutated, &app.join("src/orders.controller.ts"), &m.id());
    }

    // `updateManyAndReturn` is modeled as `effect = "update"` in `adapter/prisma/table.toml`.
    assert!(
        mutants.iter().any(|m| {
            m.operator == Operator::DropStatusGuard && m.what.contains("order.updateManyAndReturn")
        }),
        "{mutants:#?}"
    );
    assert!(
        mutants.iter().any(|m| {
            m.operator == Operator::RelaxConditionalUpdate
                && m.what.contains("order.updateManyAndReturn")
        }),
        "{mutants:#?}"
    );
    assert!(
        mutants.iter().any(|m| {
            m.operator == Operator::WidenStatusList && m.what.contains("order.updateManyAndReturn")
        }),
        "{mutants:#?}"
    );
    // `$queryRawUnsafe` and `$executeRawUnsafe` are modeled as `raw_text`.
    assert_eq!(
        mutants
            .iter()
            .filter(|m| m.operator == Operator::DropRowLock)
            .count(),
        2,
        "{mutants:#?}"
    );
    assert_eq!(
        mutants
            .iter()
            .filter(|m| m.operator == Operator::ChangeLockKey)
            .count(),
        1,
        "{mutants:#?}"
    );

    // End-to-end verification: `updateManyAndReturn` mutants are killed by the promises.
    let report = mutate::mutate_project(
        &app,
        &Options {
            operators: vec![
                Operator::DropStatusGuard,
                Operator::RelaxConditionalUpdate,
                Operator::WidenStatusList,
            ],
            ..Options::default()
        },
    )
    .expect("mutate PRISMA extras");
    assert_eq!(report.score.invalid, 0, "{report:#?}");
    assert_eq!(report.score.unknown, 0, "{report:#?}");
    assert_eq!(report.score.killed, 3, "{report:#?}");
}

#[test]
fn raw_text_template_literal_handles_crlf_and_utf8_spans() {
    let src = "import { DataStore } from 'datastore';\r\n\
               export async function lockCrlf(tx: DataStore, id: string) {\r\n\
                 await tx.execSql(\r\n\
                   `SELECT\r\n\
                     pg_advisory_xact_lock(\r\n\
                       hashtext(\r\n\
                         'ação:' || $1\r\n\
                       )\r\n\
                     )`,\r\n\
                   id,\r\n\
                 );\r\n\
               }\r\n";

    let tmp = TempDir::new("mutate-raw-text-crlf");
    let app = tmp.0.join("app");
    write_project(&app, SCHEMA, TOML, None, &[("src/crlf.ts", src)]);

    let mutants = mutate::generate_with_data(&app, &FULLSTORE).expect("generate FULLSTORE");
    let lock_keys: Vec<&Mutant> = mutants
        .iter()
        .filter(|m| m.operator == Operator::ChangeLockKey)
        .collect();
    assert_eq!(lock_keys.len(), 1, "{mutants:#?}");

    let mutated = lock_keys[0].apply(src);
    assert_parses(&mutated, &app.join("src/crlf.ts"), &lock_keys[0].id());
    assert!(
        mutated.contains("'mutated:' || $1\r\n"),
        "expected exact CRLF-safe SQL prefix replacement:\n{mutated:?}"
    );
    assert!(
        !mutated.contains("|| ||"),
        "span drift must not duplicate `||`:\n{mutated:?}"
    );
}
