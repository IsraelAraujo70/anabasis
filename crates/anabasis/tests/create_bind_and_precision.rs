//! Precision and soundness tests for:
//! - `Op::Create { bind }` row-identity tracking across downstream writes and outbox messages
//! - logical scalar links (`rows<OutboxMessage>(m => m.routingKey === o.id && m.topic === '...')`)
//!   and `Decimal` `.sum(...)` promises
//! - `Value::Guarded` + `typeof` primitive narrowing + ternary-`await` splitting
//! - redundant parent FK equality filters in `Aggregate`
//! - local `tracked_objs`, shallow spread copy (`{ ...obj }` + `delete copy.extra`),
//!   and `is_straight_line_local` (including fail-closed loop/mutation boundaries)
//! - `[...pushed_array].sort(pureCmp)` + `for..of` unrolling (and fail-closed impure sort)
//! - `CondStr` transition-table splitting for predecessor guards

mod common;

use std::fs;
use std::path::Path;

use anabasis::check::{Checker, Verdict};
use common::TempDir;
use serde_json::Value;

fn write(root: &Path, rel: &str, content: &str) {
    let p = root.join(rel);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(p, content).unwrap();
}

fn base_project(name: &str) -> TempDir {
    let dir = TempDir::new(name);
    let root = &dir.0;
    write(
        root,
        "package.json",
        r#"{ "name": "create-bind-precision-test", "type": "module", "dependencies": { "@nestjs/common": "^10.0.0", "@prisma/client": "^6.0.0" } }"#,
    );
    write(
        root,
        "tsconfig.json",
        r#"{ "compilerOptions": { "target": "ES2022", "module": "NodeNext", "moduleResolution": "NodeNext", "experimentalDecorators": true, "emitDecoratorMetadata": true, "strict": true } }"#,
    );
    write(
        root,
        "prisma/schema.prisma",
        r#"
datasource db {
  provider = "postgresql"
  url      = env("DATABASE_URL")
}

generator client {
  provider = "prisma-client-js"
}

enum OrderStatus {
  PENDING
  PROCESSING
  APPROVED
  FAILED
  CANCELLED
}

enum EntryKind {
  DEBIT
  REVERSAL
}

model Account {
  id        String       @id @default(uuid())
  available Decimal      @default(0) @db.Decimal(18, 4)
  orders    Order[]
  entries   LedgerLine[]
  refunds   Refund[]
}

model Order {
  id            String       @id @default(uuid())
  accountId     String
  externalId    String?      @unique
  referenceCode String?      @unique
  status        OrderStatus  @default(PENDING)
  amount        Decimal      @db.Decimal(18, 4)
  account       Account      @relation(fields: [accountId], references: [id])
  lines         LedgerLine[]
  refunds       Refund[]
}

model LedgerLine {
  id        String    @id @default(uuid())
  accountId String
  orderId   String
  kind      EntryKind
  amount    Decimal   @db.Decimal(18, 4)
  account   Account   @relation(fields: [accountId], references: [id])
  order     Order     @relation(fields: [orderId], references: [id])
}

model Refund {
  id        String  @id @default(uuid())
  accountId String
  orderId   String
  amount    Decimal @db.Decimal(18, 4)
  account   Account @relation(fields: [accountId], references: [id])
  order     Order   @relation(fields: [orderId], references: [id])
}

model OutboxMessage {
  id         String @id @default(uuid())
  routingKey String
  topic      String
}
"#,
    );
    write(
        root,
        "anabasis.toml",
        r#"
[entities.Order]
terminal = ["APPROVED", "FAILED", "CANCELLED"]
"#,
    );
    write(
        root,
        "src/prisma.service.ts",
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from '@prisma/client';

@Injectable()
export class PrismaService extends PrismaClient {}
"#,
    );
    dir
}

fn process_body<'a>(ir: &'a Value, id: &str) -> &'a [Value] {
    ir["processes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"].as_str() == Some(id))
        .unwrap_or_else(|| panic!("missing process {id}"))["body"]
        .as_array()
        .unwrap()
}

fn count_ops(v: &Value, op: &str) -> usize {
    match v {
        Value::Object(m) => {
            usize::from(m.get("op").and_then(Value::as_str) == Some(op))
                + m.values().map(|c| count_ops(c, op)).sum::<usize>()
        }
        Value::Array(xs) => xs.iter().map(|c| count_ops(c, op)).sum(),
        _ => 0,
    }
}

/// Creating a row and using its returned `id` in downstream `LedgerLine.create`,
/// `OutboxMessage.create`, and `Order.update` (even after shallow-copying the
/// created object and deleting a property on the copy, and reassigning a
/// straight-line `let` local) preserves exact row identity and satisfies
/// `debit-at-most-once` and `failed-has-outbox`.
#[test]
fn create_bind_tracked_objs_shallow_spread_and_logical_outbox_link() {
    let dir = base_project("pr7-create-bind-outbox");
    let root = &dir.0;

    write(
        root,
        "anabasis.promises.ts",
        r#"
import { promise, rows } from 'anabasis';
import type { LedgerLine, Order, OutboxMessage } from '@prisma/client';
import { EntryKind, OrderStatus } from '@prisma/client';

promise<Order>('debit-at-most-once', (o) =>
  rows<LedgerLine>((l) => l.orderId === o.id && l.kind === EntryKind.DEBIT).count() <= 1,
);

promise<Order>('failed-has-outbox', (o) =>
  o.status !== OrderStatus.FAILED ||
  rows<OutboxMessage>((m) => m.routingKey === o.id && m.topic === 'order.failed').count() >= 1,
);
"#,
    );

    write(
        root,
        "src/orders.controller.ts",
        r#"
import { Body, Controller, Post } from '@nestjs/common';
import { EntryKind, OrderStatus } from '@prisma/client';
import { PrismaService } from './prisma.service.js';

function toPayload(order: { id: string; accountId: string; extra?: string }) {
  const copy = { ...order };
  delete copy.extra;
  return copy;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  async createOrder(@Body() body: { accountId: string; amount: string; fail: boolean }) {
    let created = await this.prisma.order.create({
      data: {
        accountId: body.accountId,
        amount: body.amount,
        status: OrderStatus.PENDING,
      },
    });
    const mapped = { id: created.id, accountId: created.accountId, extra: 'drop-me' };
    toPayload(mapped);
    created = { ...created };

    await this.prisma.$transaction(async (tx) => {
      await tx.ledgerLine.create({
        data: {
          accountId: mapped.accountId,
          orderId: mapped.id,
          kind: EntryKind.DEBIT,
          amount: body.amount,
        },
      });
      if (body.fail) {
        await tx.order.update({
          where: { id: created.id },
          data: { status: OrderStatus.FAILED },
        });
        await tx.outboxMessage.create({
          data: {
            routingKey: mapped.id,
            topic: 'order.failed',
          },
        });
      }
    });
  }
}
"#,
    );

    write(
        root,
        "src/app.module.ts",
        r#"
import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { OrdersController } from './orders.controller.js';

@Module({
  controllers: [OrdersController],
  providers: [PrismaService],
})
export class AppModule {}
"#,
    );

    let ir = anabasis::extract(root).expect("extract");
    let v = serde_json::to_value(&ir).expect("json");
    let body = Value::Array(process_body(&v, "OrdersController.createOrder").to_vec());
    let body_str = body.to_string();
    assert_eq!(count_ops(&body, "havoc"), 0, "unexpected havoc: {body:#}");
    assert!(
        body_str.contains("\"bind\":\"created\"") || body_str.contains("\"bind\":\"order\""),
        "Op::Create must bind created row: {body:#}"
    );
    assert!(
        !body_str.contains("\"orderId\":\"?\""),
        "LedgerLine.orderId must stay bound to created.id: {body:#}"
    );
    assert!(
        !body_str.contains("\"routingKey\":\"?\""),
        "OutboxMessage.routingKey must stay bound to created.id: {body:#}"
    );

    let report = anabasis::check_project(root, Checker::everystate(), None).expect("check");
    for name in ["debit-at-most-once", "failed-has-outbox"] {
        let p = report
            .promises
            .iter()
            .find(|p| p.promise == name)
            .unwrap_or_else(|| panic!("missing verdict for {name}"));
        assert_eq!(p.verdict, Verdict::Holds, "{name} should hold: {p:?}");
        if name == "refunds-capped-by-amount" {
            assert!(
                p.states > 10,
                "refunds-capped-by-amount must explore real refund transitions, not hold vacuously: {p:?}"
            );
        }
    }
}

/// Mutating the original tracked object's `id` property in place MUST invalidate
/// its tracked scalar so we never falsely bind a mutated id.
#[test]
fn tracked_obj_mutation_fails_closed() {
    let dir = base_project("pr7-tracked-obj-mutation");
    let root = &dir.0;

    write(
        root,
        "anabasis.promises.ts",
        r#"
import { promise, rows } from 'anabasis';
import type { LedgerLine, Order } from '@prisma/client';
import { EntryKind } from '@prisma/client';

promise<Order>('debit-at-most-once', (o) =>
  rows<LedgerLine>((l) => l.orderId === o.id && l.kind === EntryKind.DEBIT).count() <= 1,
);
"#,
    );

    write(
        root,
        "src/orders.controller.ts",
        r#"
import { Body, Controller, Post } from '@nestjs/common';
import { EntryKind, OrderStatus } from '@prisma/client';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  async createMutated(@Body() body: { accountId: string; otherOrderId: string; amount: string }) {
    const created = await this.prisma.order.create({
      data: {
        accountId: body.accountId,
        amount: body.amount,
        status: OrderStatus.PENDING,
      },
    });
    const obj = { id: created.id, accountId: body.accountId };
    obj.id = body.otherOrderId;
    await this.prisma.ledgerLine.create({
      data: {
        accountId: obj.accountId,
        orderId: obj.id,
        kind: EntryKind.DEBIT,
        amount: body.amount,
      },
    });
  }
}
"#,
    );

    write(
        root,
        "src/app.module.ts",
        r#"
import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { OrdersController } from './orders.controller.js';

@Module({
  controllers: [OrdersController],
  providers: [PrismaService],
})
export class AppModule {}
"#,
    );

    let report = anabasis::check_project(root, Checker::everystate(), None).expect("check");
    let p = report
        .promises
        .iter()
        .find(|p| p.promise == "debit-at-most-once")
        .expect("debit-at-most-once");
    assert_eq!(
        p.verdict,
        Verdict::Violated,
        "mutated obj.id can debit an arbitrary existing order more than once"
    );
}

/// Ternary `await` row lookup, `typeof` / `Value::Guarded` Decimal amount guard,
/// and redundant parent FK filter in `aggregate` satisfy the `Decimal` `.sum(...)`
/// refund-cap promise and `available-never-negative`.
#[test]
fn ternary_await_guarded_decimal_and_redundant_fk_aggregate_verify_refund_cap() {
    let dir = base_project("pr7-refund-cap-precision");
    let root = &dir.0;

    write(
        root,
        "anabasis.promises.ts",
        r#"
import { promise, rows } from 'anabasis';
import type { Account, Order, Refund } from '@prisma/client';

promise<Account>('available-never-negative', (a) => a.available.gte(0));

promise<Order>('refunds-capped-by-amount', (o) =>
  rows<Refund>((r) => r.orderId === o.id).sum((r) => r.amount).lte(o.amount),
);
"#,
    );

    write(
        root,
        "src/refunds.controller.ts",
        r#"
import { Body, Controller, Post } from '@nestjs/common';
import { OrderStatus, Prisma } from '@prisma/client';
import { PrismaService } from './prisma.service.js';

function parsePositiveDecimal(raw: unknown): Prisma.Decimal | null {
  if (typeof raw !== 'string' && typeof raw !== 'number') {
    return null;
  }
  const value = new Prisma.Decimal(raw);
  return value.gt(0) ? value : null;
}

@Controller('refunds')
export class RefundsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('orders')
  async createOrder(@Body() body: { accountId: string; externalId: string; referenceCode: string; amount: unknown }) {
    const amount = parsePositiveDecimal(body.amount);
    if (!amount) {
      return null;
    }
    return this.prisma.order.create({
      data: {
        accountId: body.accountId,
        externalId: body.externalId,
        referenceCode: body.referenceCode,
        amount,
        status: OrderStatus.APPROVED,
      },
    });
  }

  @Post()
  async refund(@Body() body: { referenceCode?: string; externalId?: string; amount: unknown }) {
    const amount = parsePositiveDecimal(body.amount);
    if (!amount) {
      return null;
    }

    await this.prisma.$transaction(async (tx) => {
      const order = body.referenceCode
        ? await tx.order.findUnique({ where: { referenceCode: body.referenceCode } })
        : await tx.order.findUnique({ where: { externalId: body.externalId } });
      if (!order) {
        return null;
      }

      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${order.id}::uuid FOR UPDATE`;

      const fresh = await tx.order.findUnique({ where: { id: order.id } });
      if (!fresh || fresh.status !== OrderStatus.APPROVED) {
        return null;
      }

      const agg = await tx.refund.aggregate({
        where: {
          orderId: order.id,
          accountId: order.accountId,
        },
        _sum: { amount: true },
      });
      const refundedSoFar = agg._sum.amount ?? new Prisma.Decimal(0);
      if (refundedSoFar.add(amount).gt(fresh.amount)) {
        return null;
      }

      await tx.refund.create({
        data: {
          orderId: order.id,
          accountId: order.accountId,
          amount,
        },
      });
      await tx.account.update({
        where: { id: order.accountId },
        data: { available: { increment: amount } },
      });
      return true;
    });
  }
}
"#,
    );

    write(
        root,
        "src/app.module.ts",
        r#"
import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { RefundsController } from './refunds.controller.js';

@Module({
  controllers: [RefundsController],
  providers: [PrismaService],
})
export class AppModule {}
"#,
    );

    let ir = anabasis::extract(root).expect("extract");
    let v = serde_json::to_value(&ir).expect("json");
    let body = Value::Array(process_body(&v, "RefundsController.refund").to_vec());
    assert_eq!(count_ops(&body, "havoc"), 0, "unexpected havoc: {body:#}");

    let report = anabasis::check_project(root, Checker::everystate(), None).expect("check");
    for name in ["available-never-negative", "refunds-capped-by-amount"] {
        let p = report
            .promises
            .iter()
            .find(|p| p.promise == name)
            .unwrap_or_else(|| panic!("missing verdict for {name}"));
        assert_eq!(p.verdict, Verdict::Holds, "{name} should hold: {p:?}");
        if name == "refunds-capped-by-amount" {
            assert!(
                p.states > 10,
                "refunds-capped-by-amount must explore real refund transitions, not hold vacuously: {p:?}"
            );
        }
    }
}

/// `[...entries].sort(pureCmp)` + `for (const e of sorted)` unrolls cleanly
/// without losing element shapes, while an impure/DB-reaching comparator
/// invalidates the array and fails closed.
#[test]
fn pushed_array_spread_sort_and_for_of_unroll_and_impure_comparator_fails_closed() {
    let dir = base_project("pr7-pushed-array-sort-for-of");
    let root = &dir.0;

    write(
        root,
        "anabasis.promises.ts",
        r#"
import { promise } from 'anabasis';
import type { LedgerLine } from '@prisma/client';
import { EntryKind } from '@prisma/client';

promise<LedgerLine>('only-debits', (l) => l.kind === EntryKind.DEBIT);
"#,
    );

    write(
        root,
        "src/sorted.controller.ts",
        r#"
import { Body, Controller, Post } from '@nestjs/common';
import { EntryKind, Prisma } from '@prisma/client';
import { PrismaService } from './prisma.service.js';

@Controller('sorted')
export class SortedController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('pure')
  async pureSort(@Body() body: { accountId: string; orderId: string; amount: string }) {
    const entries: Prisma.LedgerLineUncheckedCreateInput[] = [];
    entries.push({
      accountId: body.accountId,
      orderId: body.orderId,
      kind: EntryKind.DEBIT,
      amount: body.amount,
    });
    const ordered = [...entries].sort((a, b) =>
      a.accountId < b.accountId ? -1 : a.accountId > b.accountId ? 1 : 0,
    );
    for (const entry of ordered) {
      await this.prisma.ledgerLine.create({ data: entry });
    }
  }
}
"#,
    );

    write(
        root,
        "src/app.module.ts",
        r#"
import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { SortedController } from './sorted.controller.js';

@Module({
  controllers: [SortedController],
  providers: [PrismaService],
})
export class AppModule {}
"#,
    );

    let ir = anabasis::extract(root).expect("extract");
    let v = serde_json::to_value(&ir).expect("json");
    let body = Value::Array(process_body(&v, "SortedController.pureSort").to_vec());
    assert_eq!(
        count_ops(&body, "havoc"),
        0,
        "pure sort should not havoc: {body:#}"
    );

    let report = anabasis::check_project(root, Checker::everystate(), None).expect("check");
    let p = report
        .promises
        .iter()
        .find(|p| p.promise == "only-debits")
        .expect("only-debits");
    assert_eq!(p.verdict, Verdict::Holds, "pureSort should hold: {p:?}");

    // Now replace the pure comparator with an impure one that mutates `entries`.
    write(
        root,
        "src/sorted.controller.ts",
        r#"
import { Body, Controller, Post } from '@nestjs/common';
import { EntryKind, Prisma } from '@prisma/client';
import { PrismaService } from './prisma.service.js';

@Controller('sorted')
export class SortedController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('impure')
  async impureSort(@Body() body: { accountId: string; orderId: string; amount: string }) {
    const entries: Prisma.LedgerLineUncheckedCreateInput[] = [];
    entries.push({
      accountId: body.accountId,
      orderId: body.orderId,
      kind: EntryKind.DEBIT,
      amount: body.amount,
    });
    const ordered = [...entries].sort((a, b) => {
      a.kind = EntryKind.REVERSAL;
      return a.accountId.localeCompare(b.accountId);
    });
    for (const entry of ordered) {
      await this.prisma.ledgerLine.create({ data: entry });
    }
  }
}
"#,
    );

    let report_impure = anabasis::check_project(root, Checker::everystate(), None).expect("check");
    let p_impure = report_impure
        .promises
        .iter()
        .find(|p| p.promise == "only-debits")
        .expect("only-debits");
    assert_eq!(
        p_impure.verdict,
        Verdict::Violated,
        "impure comparator mutating element must fail closed to Violated"
    );
}

/// Predecessor transition table + helper returning conditional action strings
/// (`'APPLY' | 'DISCARD'`) splits downstream `if`/`switch` cleanly so
/// `terminal-is-final` holds when guarded and violates when unguarded.
#[test]
fn transition_table_cond_str_guard_verifies_terminal_is_final() {
    let dir = base_project("pr7-transition-table-cond-str");
    let root = &dir.0;

    write(
        root,
        "src/transitions.ts",
        r#"
import { OrderStatus } from '@prisma/client';

const PREDECESSORS: Partial<Record<OrderStatus, readonly OrderStatus[]>> = {
  [OrderStatus.PROCESSING]: [OrderStatus.PENDING],
  [OrderStatus.APPROVED]: [OrderStatus.PENDING, OrderStatus.PROCESSING],
  [OrderStatus.FAILED]: [OrderStatus.PENDING, OrderStatus.PROCESSING],
  [OrderStatus.CANCELLED]: [OrderStatus.PENDING, OrderStatus.PROCESSING],
} as const;

export function classifyTransition(
  current: OrderStatus,
  target: OrderStatus,
): 'APPLY' | 'DISCARD' {
  if (current === target) {
    return 'DISCARD';
  }
  const allowed = PREDECESSORS[target];
  if (!allowed) {
    return 'DISCARD';
  }
  if (allowed.includes(current)) {
    return 'APPLY';
  }
  return 'DISCARD';
}
"#,
    );

    write(
        root,
        "src/webhook.controller.ts",
        r#"
import { Body, Controller, Post } from '@nestjs/common';
import { OrderStatus } from '@prisma/client';
import { PrismaService } from './prisma.service.js';
import { classifyTransition } from './transitions.js';

const EVENT_TO_STATUS = {
  processing: OrderStatus.PROCESSING,
  approved: OrderStatus.APPROVED,
  failed: OrderStatus.FAILED,
  cancelled: OrderStatus.CANCELLED,
} as const;

@Controller('webhooks')
export class WebhookController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  async onStatus(@Body() body: { id: string; event: keyof typeof EVENT_TO_STATUS }) {
    const target = EVENT_TO_STATUS[body.event];
    if (!target) {
      return null;
    }
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${body.id}::uuid FOR UPDATE`;
      const current = await tx.order.findUnique({ where: { id: body.id } });
      if (!current) {
        return null;
      }
      const decision = classifyTransition(current.status, target);
      if (decision !== 'APPLY') {
        return null;
      }
      await tx.order.update({
        where: { id: body.id },
        data: { status: target },
      });
      return true;
    });
  }
}
"#,
    );

    write(
        root,
        "src/app.module.ts",
        r#"
import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { WebhookController } from './webhook.controller.js';

@Module({
  controllers: [WebhookController],
  providers: [PrismaService],
})
export class AppModule {}
"#,
    );

    let report = anabasis::check_project(root, Checker::everystate(), None).expect("check");
    let order = report
        .entities
        .iter()
        .find(|e| e.entity == "Order")
        .expect("Order entity report");
    let terminal = order
        .promises
        .iter()
        .find(|p| p.promise == anabasis::check::Promise::TerminalIsFinal)
        .expect("terminal-is-final");
    assert_eq!(
        terminal.verdict,
        Verdict::Holds,
        "predecessor-guarded transition must satisfy terminal-is-final: {terminal:?}"
    );
}

/// Regression test: `compute_redundant_fks` and `Lowerer::aggregate` must only
/// treat `child.fk == root.parent_col` as redundant when `root` is a read or
/// create bind of the parent entity — NEVER when `root` is a DTO/request input
/// (either in `create` + `aggregate`, or in `aggregate` alone when `create`
/// uses a real parent read) nor when `parent.accountId` can be mutated.
#[test]
fn redundant_fk_rejects_dto_root_and_mutated_parent_fk() {
    // Case 1: DTO root (`body.order`) used in both `aggregate` and `create`.
    // Case 2: Valid parent read in `create`, but DTO root (`body.order`) in `aggregate`.
    // Case 3: Valid parent reads everywhere, but another endpoint mutates `Order.accountId`.
    let cases: &[(&str, &str)] = &[
        (
            "dto-both",
            r#"
  @Post('refund')
  async refund(@Body() body: { order: { id: string; accountId: string }; amount: unknown }) {
    const amount = parsePositiveDecimal(body.amount);
    if (!amount) return null;
    const order = body.order;
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${order.id}::uuid FOR UPDATE`;
      const fresh = await tx.order.findUnique({ where: { id: order.id } });
      if (!fresh || fresh.status !== OrderStatus.APPROVED) return null;
      const agg = await tx.refund.aggregate({
        where: { orderId: order.id, accountId: order.accountId },
        _sum: { amount: true },
      });
      const refundedSoFar = agg._sum.amount ?? new Prisma.Decimal(0);
      if (refundedSoFar.add(amount).gt(fresh.amount)) return null;
      await tx.refund.create({ data: { orderId: order.id, accountId: order.accountId, amount } });
      await tx.account.update({ where: { id: order.accountId }, data: { available: { increment: amount } } });
      return true;
    });
  }
"#,
        ),
        (
            "dto-aggregate-only",
            r#"
  @Post('refund')
  async refund(@Body() body: { order: { id: string; accountId: string }; externalId: string; amount: unknown }) {
    const amount = parsePositiveDecimal(body.amount);
    if (!amount) return null;
    const dto = body.order;
    await this.prisma.$transaction(async (tx) => {
      const found = await tx.order.findUnique({ where: { externalId: body.externalId } });
      if (!found) return null;
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${found.id}::uuid FOR UPDATE`;
      const fresh = await tx.order.findUnique({ where: { id: found.id } });
      if (!fresh || fresh.status !== OrderStatus.APPROVED) return null;
      const agg = await tx.refund.aggregate({
        where: { orderId: dto.id, accountId: dto.accountId },
        _sum: { amount: true },
      });
      const refundedSoFar = agg._sum.amount ?? new Prisma.Decimal(0);
      if (refundedSoFar.add(amount).gt(fresh.amount)) return null;
      await tx.refund.create({ data: { orderId: found.id, accountId: found.accountId, amount } });
      await tx.account.update({ where: { id: found.accountId }, data: { available: { increment: amount } } });
      return true;
    });
  }
"#,
        ),
        (
            "mutated-parent-fk",
            r#"
  @Post('reassign')
  async reassign(@Body() body: { orderId: string; accountId: string }) {
    await this.prisma.order.update({
      where: { id: body.orderId },
      data: { accountId: body.accountId },
    });
  }

  @Post('refund')
  async refund(@Body() body: { externalId: string; amount: unknown }) {
    const amount = parsePositiveDecimal(body.amount);
    if (!amount) return null;
    await this.prisma.$transaction(async (tx) => {
      const found = await tx.order.findUnique({ where: { externalId: body.externalId } });
      if (!found) return null;
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${found.id}::uuid FOR UPDATE`;
      const fresh = await tx.order.findUnique({ where: { id: found.id } });
      if (!fresh || fresh.status !== OrderStatus.APPROVED) return null;
      const agg = await tx.refund.aggregate({
        where: { orderId: found.id, accountId: found.accountId },
        _sum: { amount: true },
      });
      const refundedSoFar = agg._sum.amount ?? new Prisma.Decimal(0);
      if (refundedSoFar.add(amount).gt(fresh.amount)) return null;
      await tx.refund.create({ data: { orderId: found.id, accountId: found.accountId, amount } });
      await tx.account.update({ where: { id: found.accountId }, data: { available: { increment: amount } } });
      return true;
    });
  }
"#,
        ),
    ];

    for (label, methods) in cases {
        let dir = base_project(&format!("pr7-redundant-fk-sound-{label}"));
        let root = &dir.0;

        write(
            root,
            "anabasis.promises.ts",
            r#"
import { promise, rows } from 'anabasis';
import type { Account, Order, Refund } from '@prisma/client';

promise<Account>('available-never-negative', (a) => a.available.gte(0));

promise<Order>('refunds-capped-by-amount', (o) =>
  rows<Refund>((r) => r.orderId === o.id).sum((r) => r.amount).lte(o.amount),
);
"#,
        );

        write(
            root,
            "src/refunds.controller.ts",
            &format!(
                r#"
import {{ Body, Controller, Post }} from '@nestjs/common';
import {{ OrderStatus, Prisma }} from '@prisma/client';
import {{ PrismaService }} from './prisma.service.js';

function parsePositiveDecimal(raw: unknown): Prisma.Decimal | null {{
  if (typeof raw !== 'string' && typeof raw !== 'number') {{
    return null;
  }}
  const value = new Prisma.Decimal(raw);
  return value.gt(0) ? value : null;
}}

@Controller('refunds')
export class RefundsController {{
  constructor(private readonly prisma: PrismaService) {{}}

  @Post('orders')
  async createOrder(@Body() body: {{ accountId: string; externalId: string; amount: unknown }}) {{
    const amount = parsePositiveDecimal(body.amount);
    if (!amount) return null;
    return this.prisma.order.create({{
      data: {{
        accountId: body.accountId,
        externalId: body.externalId,
        amount,
        status: OrderStatus.APPROVED,
      }},
    }});
  }}
{methods}
}}
"#
            ),
        );

        write(
            root,
            "src/app.module.ts",
            r#"
import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { RefundsController } from './refunds.controller.js';

@Module({
  controllers: [RefundsController],
  providers: [PrismaService],
})
export class AppModule {}
"#,
        );

        let report = anabasis::check_project(root, Checker::everystate(), None).expect("check");
        let p = report
            .promises
            .iter()
            .find(|p| p.promise == "refunds-capped-by-amount")
            .expect("refunds-capped-by-amount");
        assert_eq!(
            p.verdict,
            Verdict::Violated,
            "[{label}] redundant-FK rule must NOT mask DTO/mutated-FK bug: {p:?}"
        );
    }
}
