//! Precision and soundness tests for issue #200:
//! Closed-key-set preservation when conditional object spreads overflow
//! `MAX_COND_LEAVES` or carry non-pure / `Mutable` / helper-computed values.

mod common;

use std::fs;
use std::path::Path;

use anabasis::ir::{Op, To};

const SCHEMA: &str = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
  CANCELLED
}

enum ShipmentStatus {
  PENDING
  DISPATCHED
  DELIVERED
  CANCELLED
}

model Warehouse {
  id     String  @id @default(uuid())
  orders Order[]
}

model Batch {
  id     String  @id @default(uuid())
  orders Order[]
}

model Order {
  id          String      @id @default(uuid())
  externalRef String?     @unique
  invoiceCode String?     @unique
  warehouseId String?
  warehouse   Warehouse?  @relation(fields: [warehouseId], references: [id])
  batchId     String?
  batch       Batch?      @relation(fields: [batchId], references: [id])
  amountCents Int         @default(0)
  settledAt   DateTime?
  updatedAt   DateTime    @updatedAt
  meta        String?
  note        String?
  status      OrderStatus @default(PENDING)
  shipments   Shipment[]
}

model Shipment {
  id      String         @id @default(uuid())
  orderId String
  order   Order          @relation(fields: [orderId], references: [id])
  status  ShipmentStatus @default(PENDING)
}
"#;

const CONFIG: &str = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]

[entities.Shipment]
terminal = ["DELIVERED", "CANCELLED"]
"#;

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

fn write_project(dir: &Path, controller: &str) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src")).expect("src dir");
    fs::write(dir.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(dir.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(dir.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma service");
    fs::write(dir.join("src/orders.controller.ts"), controller).expect("controller");
}

fn collect_ops<'a>(ops: &'a [Op], out: &mut Vec<&'a Op>) {
    for op in ops {
        out.push(op);
        match op {
            Op::If {
                then, otherwise, ..
            } => {
                collect_ops(then, out);
                collect_ops(otherwise, out);
            }
            Op::ForEach { body, .. } | Op::Transaction { body, .. } | Op::Block { body, .. } => {
                collect_ops(body, out);
            }
            _ => {}
        }
    }
}

fn proc_ops<'a>(ir: &'a anabasis::ir::Ir, id: &str) -> Vec<&'a Op> {
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == id)
        .unwrap_or_else(|| panic!("missing process {id}"));
    let mut ops = Vec::new();
    collect_ops(&proc.body, &mut ops);
    ops
}

fn has_havoc_on(ops: &[&Op], entity: &str) -> bool {
    ops.iter()
        .any(|op| matches!(op, Op::Havoc { entity: e, .. } if e == entity))
}

#[test]
fn overflow_and_non_clean_conditional_spreads_preserve_closed_key_set() {
    let dir = common::TempDir::new("cond-spread-closed-precision");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

interface PartialOrderInput {
  externalRef?: string;
  invoiceCode?: string;
  warehouseId?: string;
  batchId?: string;
  updatedAt?: Date;
  amountCents?: number;
  settledAt?: Date;
  meta?: Record<string, string>;
  note?: string;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  private serializeMeta(meta: Record<string, string>) {
    const bag: Record<string, string> = {};
    bag.source = 'api';
    return bag;
  }

  private formatNote(note: string, flag: boolean): string {
    if (flag) {
      return note.trim();
    }
    return note;
  }

  // >5 conditional spreads (5+ sensitive keys overflowing MAX_COND_LEAVES=8)
  // plus a helper returning a Mutable object, with no status write.
  @Post('patch-no-status')
  async patchNoStatus(id: string, input: PartialOrderInput) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(input.externalRef !== undefined && { externalRef: input.externalRef }),
        ...(input.invoiceCode !== undefined && { invoiceCode: input.invoiceCode }),
        ...(input.warehouseId !== undefined && { warehouseId: input.warehouseId }),
        ...(input.batchId !== undefined && { batchId: input.batchId }),
        ...(input.updatedAt !== undefined && { updatedAt: input.updatedAt }),
        ...(input.amountCents !== undefined && { amountCents: input.amountCents }),
        ...(input.meta !== undefined && { meta: this.serializeMeta(input.meta) as unknown as string }),
      },
    });
  }

  // Unconditional status + overflow spreads + ternary non-clean spread + cast.
  @Post('confirm-with-overflow')
  async confirmWithOverflow(id: string, input: PartialOrderInput, flag: boolean) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: {
        status: OrderStatus.PAID,
        ...(input.externalRef !== undefined && { externalRef: input.externalRef }),
        ...(input.invoiceCode !== undefined && { invoiceCode: input.invoiceCode }),
        ...(input.warehouseId !== undefined && { warehouseId: input.warehouseId }),
        ...(input.batchId !== undefined && { batchId: input.batchId }),
        ...(input.updatedAt !== undefined && { updatedAt: input.updatedAt }),
        ...((input.meta !== undefined
          ? { meta: this.serializeMeta(input.meta) as unknown as string }
          : { note: this.formatNote(input.note ?? '', flag) }) as Record<string, unknown>),
      },
    });
  }

  // Nested conditional spreads + rest-destructuring absent preservation.
  @Post('rest-plus-non-clean-spread')
  async restPlusNonCleanSpread(
    id: string,
    payload: {
      shipments: unknown;
      warehouse: unknown;
      batch: unknown;
      status: unknown;
      note?: string;
    },
    input: PartialOrderInput,
  ) {
    const { shipments, warehouse, batch, status, ...rest } = payload;
    void shipments;
    void warehouse;
    void batch;
    void status;
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: {
        ...rest,
        status: OrderStatus.PAID,
        ...(input.meta !== undefined && { meta: this.serializeMeta(input.meta) as unknown as string }),
      },
    });
  }

  // Budget exhaustion across `where` (4 leaves) and `data` (4 leaves) in expand_model_call.
  @Post('where-and-data-budget-exhaustion')
  async whereAndDataBudgetExhaustion(
    id: string,
    w1: boolean,
    w2: boolean,
    d1: boolean,
    d2: boolean,
    d3: boolean,
    input: PartialOrderInput,
  ) {
    await this.prisma.order.updateMany({
      where: {
        id,
        status: OrderStatus.PENDING,
        ...(w1 && { externalRef: input.externalRef }),
        ...(w2 && { invoiceCode: input.invoiceCode }),
      },
      data: {
        status: OrderStatus.PAID,
        ...(d1 && { warehouseId: input.warehouseId }),
        ...(d2 && { batchId: input.batchId }),
        ...(d3 && { updatedAt: input.updatedAt }),
      },
    });
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "closed conditional spreads must not produce uncovered entries: {:?}",
        ir.uncovered
    );

    // 1. patchNoStatus: no status write, zero havoc on Shipment or Order.
    let ops = proc_ops(&ir, "OrdersController.patchNoStatus");
    assert!(
        !has_havoc_on(&ops, "Shipment"),
        "patchNoStatus must not havoc Shipment: {ops:?}"
    );
    assert!(
        !has_havoc_on(&ops, "Order"),
        "patchNoStatus must not havoc Order: {ops:?}"
    );
    assert!(
        !ops.iter()
            .any(|op| matches!(op, Op::Write { to: Some(_), .. })),
        "patchNoStatus must not invent a status write: {ops:?}"
    );

    // 2. confirmWithOverflow: exact PAID status write, zero havoc on Shipment or Order.
    let ops = proc_ops(&ir, "OrdersController.confirmWithOverflow");
    assert!(
        !has_havoc_on(&ops, "Shipment"),
        "confirmWithOverflow must not havoc Shipment: {ops:?}"
    );
    assert!(
        !has_havoc_on(&ops, "Order"),
        "confirmWithOverflow must not havoc Order: {ops:?}"
    );
    let writes: Vec<&Op> = ops
        .iter()
        .copied()
        .filter(|op| matches!(op, Op::Write { .. }))
        .collect();
    assert_eq!(writes.len(), 1, "expected 1 write, got {writes:?}");
    assert!(matches!(
        writes[0],
        Op::Write {
            to: Some(To::State(s)),
            ..
        } if s == "PAID"
    ));

    // 3. restPlusNonCleanSpread: absent `shipments` survives non-clean spread.
    let ops = proc_ops(&ir, "OrdersController.restPlusNonCleanSpread");
    assert!(
        !has_havoc_on(&ops, "Shipment"),
        "restPlusNonCleanSpread must preserve absent shipments: {ops:?}"
    );

    // 4. whereAndDataBudgetExhaustion: exhausting expand_model_call budget preserves closed `data`.
    let ops = proc_ops(&ir, "OrdersController.whereAndDataBudgetExhaustion");
    assert!(
        !has_havoc_on(&ops, "Shipment"),
        "budget exhaustion on closed data must not havoc Shipment: {ops:?}"
    );
    assert!(
        !has_havoc_on(&ops, "Order"),
        "budget exhaustion on closed data must not havoc Order: {ops:?}"
    );
}

#[test]
fn conditional_spread_including_relation_key_still_havocs_related_entity() {
    let dir = common::TempDir::new("cond-spread-relation-havoc");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  private serializeMeta(meta: Record<string, string>) {
    const bag: Record<string, string> = {};
    bag.raw = '1';
    return bag;
  }

  @Post('overflow-with-relation')
  async overflowWithRelation(
    id: string,
    cond: boolean,
    input: {
      externalRef?: string;
      invoiceCode?: string;
      warehouseId?: string;
      batchId?: string;
      updatedAt?: Date;
      meta?: Record<string, string>;
    },
  ) {
    await this.prisma.order.update({
      where: { id },
      data: {
        status: OrderStatus.PAID,
        ...(input.externalRef !== undefined && { externalRef: input.externalRef }),
        ...(input.invoiceCode !== undefined && { invoiceCode: input.invoiceCode }),
        ...(input.warehouseId !== undefined && { warehouseId: input.warehouseId }),
        ...(input.batchId !== undefined && { batchId: input.batchId }),
        ...(input.updatedAt !== undefined && { updatedAt: input.updatedAt }),
        ...(input.meta !== undefined && { meta: this.serializeMeta(input.meta) as unknown as string }),
        ...(cond && { shipments: { create: {} } }),
      },
    });
  }

  @Post('non-clean-with-relation')
  async nonCleanWithRelation(id: string, cond: boolean, meta: Record<string, string>) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(cond
          ? {
              meta: this.serializeMeta(meta) as unknown as string,
              shipments: { create: {} },
            }
          : {}),
      },
    });
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    for name in [
        "OrdersController.overflowWithRelation",
        "OrdersController.nonCleanWithRelation",
    ] {
        let ops = proc_ops(&ir, name);
        assert!(
            has_havoc_on(&ops, "Shipment"),
            "{name} conditionally spreads `shipments` and MUST havoc Shipment: {ops:?}"
        );
    }
}

#[test]
fn opaque_branch_computed_key_accessor_proto_and_or_coalesce_fail_closed() {
    let dir = common::TempDir::new("cond-spread-fail-closed");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('and-opaque-dto')
  async andOpaqueDto(id: string, cond: boolean, dto: Record<string, unknown>) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(cond && dto),
      },
    });
  }

  @Post('ternary-opaque-dto')
  async ternaryOpaqueDto(id: string, cond: boolean, dto: Record<string, unknown>) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(cond ? dto : {}),
      },
    });
  }

  @Post('nested-opaque-spread')
  async nestedOpaqueSpread(id: string, cond: boolean, dto: Record<string, unknown>) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(cond && { note: 'x', ...dto }),
      },
    });
  }

  @Post('computed-key-in-branch')
  async computedKeyInBranch(id: string, cond: boolean, dynKey: string) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(cond && { [dynKey]: { create: {} } }),
      },
    });
  }

  @Post('accessor-in-branch')
  async accessorInBranch(id: string, cond: boolean) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(cond && {
          get note() {
            return 'x';
          },
        }),
      },
    });
  }

  @Post('proto-in-branch')
  async protoInBranch(id: string, cond: boolean, proto: object) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(cond && { __proto__: proto, note: 'x' }),
      },
    });
  }

  @Post('or-opaque-lhs')
  async orOpaqueLhs(id: string, maybeDto: Record<string, unknown> | undefined) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(maybeDto || { note: 'fallback' }),
      },
    });
  }

  @Post('coalesce-opaque-lhs')
  async coalesceOpaqueLhs(id: string, maybeDto: Record<string, unknown> | undefined) {
    await this.prisma.order.update({
      where: { id },
      data: {
        ...(maybeDto ?? { note: 'fallback' }),
      },
    });
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    for name in [
        "OrdersController.andOpaqueDto",
        "OrdersController.ternaryOpaqueDto",
        "OrdersController.nestedOpaqueSpread",
        "OrdersController.computedKeyInBranch",
        "OrdersController.accessorInBranch",
        "OrdersController.protoInBranch",
        "OrdersController.orOpaqueLhs",
        "OrdersController.coalesceOpaqueLhs",
    ] {
        let ops = proc_ops(&ir, name);
        assert!(
            has_havoc_on(&ops, "Shipment"),
            "{name} MUST fail closed and havoc Shipment: {ops:?}"
        );
    }
}

#[test]
fn conditional_spread_preserves_db_side_effects_mutables_and_sql() {
    let dir = common::TempDir::new("cond-spread-taint-soundness");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { Prisma } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  private async logSideEffect(id: string): Promise<string> {
    await this.prisma.order.update({
      where: { id },
      data: { status: OrderStatus.CANCELLED },
    });
    return 'logged';
  }

  @Post('db-side-effect-in-branch')
  async dbSideEffectInBranch(id: string, cond: boolean) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: {
        status: OrderStatus.PAID,
        ...(cond && { note: await this.logSideEffect(id) }),
      },
    });
  }

  @Post('db-handle-in-branch')
  async dbHandleInBranch(cond: boolean, dynKey: string) {
    const obj: Record<string, any> = {
      ...(cond && { delegate: this.prisma.order }),
    };
    await obj[dynKey].update({ where: { id: '1' }, data: { status: OrderStatus.CANCELLED } });
  }

  @Post('mutable-in-branch-dynamic-read')
  async mutableInBranchDynamicRead(cond: boolean, dynKey: string) {
    const box: Record<string, any> = {};
    const obj: Record<string, any> = {
      ...(cond && { meta: box }),
    };
    const picked = obj[dynKey];
    box.run = async () => {
      await this.prisma.order.update({ where: { id: '1' }, data: { status: OrderStatus.CANCELLED } });
    };
    await picked.run();
  }

  @Post('sql-in-branch')
  async sqlInBranch(cond: boolean, dynKey: string) {
    const obj: Record<string, any> = {
      ...(cond && { q: Prisma.sql`AND 1=1` }),
    };
    await this.prisma.$executeRaw`SELECT id FROM "Order" WHERE id = '1' ${obj[dynKey]}`;
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");

    // 1. dbSideEffectInBranch: must emit the CANCELLED write from `logSideEffect` inside `If`.
    let ops = proc_ops(&ir, "OrdersController.dbSideEffectInBranch");
    assert!(
        ops.iter().any(|op| matches!(
            op,
            Op::Write {
                to: Some(To::State(s)),
                ..
            } if s == "CANCELLED"
        )),
        "dbSideEffectInBranch must preserve side-effect DB write: {ops:?}"
    );
    assert!(
        !has_havoc_on(&ops, "Shipment"),
        "dbSideEffectInBranch has closed keys and must not spuriously havoc Shipment: {ops:?}"
    );

    // 2. dbHandleInBranch: must havoc Order (and Shipment).
    let ops = proc_ops(&ir, "OrdersController.dbHandleInBranch");
    assert!(
        has_havoc_on(&ops, "Order"),
        "dbHandleInBranch must havoc Order when delegate escapes via conditional spread: {ops:?}"
    );

    // 3. mutableInBranchDynamicRead: must havoc Order via linked Mutable container.
    let ops = proc_ops(&ir, "OrdersController.mutableInBranchDynamicRead");
    assert!(
        has_havoc_on(&ops, "Order"),
        "mutableInBranchDynamicRead must preserve Mutable taint across dynamic read: {ops:?}"
    );

    // 4. sqlInBranch: must havoc Order (dynamic SQL passed to $executeRaw).
    let ops = proc_ops(&ir, "OrdersController.sqlInBranch");
    assert!(
        has_havoc_on(&ops, "Order"),
        "sqlInBranch must preserve Sql taint across conditional spread: {ops:?}"
    );
}

#[test]
fn conditional_status_spread_on_collapse_never_assumes_status_definitely_set() {
    let dir = common::TempDir::new("cond-spread-status-uncertain");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  private serializeMeta(meta: Record<string, string>) {
    const bag: Record<string, string> = {};
    bag.k = 'v';
    return bag;
  }

  // Conditional status spread alongside overflow: `status` may be SHIPPED or omitted,
  // so after collapse it MUST be `To::Unknown` (never `To::State("SHIPPED")` or `None`),
  // while still NOT havocing Shipment!
  @Post('cond-status-overflow')
  async condStatusOverflow(
    id: string,
    markShipped: boolean,
    input: {
      externalRef?: string;
      invoiceCode?: string;
      warehouseId?: string;
      batchId?: string;
      updatedAt?: Date;
    },
  ) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(input.externalRef !== undefined && { externalRef: input.externalRef }),
        ...(input.invoiceCode !== undefined && { invoiceCode: input.invoiceCode }),
        ...(input.warehouseId !== undefined && { warehouseId: input.warehouseId }),
        ...(input.batchId !== undefined && { batchId: input.batchId }),
        ...(input.updatedAt !== undefined && { updatedAt: input.updatedAt }),
        ...(markShipped && { status: OrderStatus.SHIPPED }),
      },
    });
  }

  // Unconditional PAID conditionally overridden by SHIPPED inside a non-clean spread:
  // MUST collapse `status` to `To::Unknown` (never PAID or SHIPPED alone).
  @Post('override-status-non-clean')
  async overrideStatusNonClean(id: string, cond: boolean, meta: Record<string, string>) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: {
        status: OrderStatus.PAID,
        ...(cond && {
          status: OrderStatus.SHIPPED,
          meta: this.serializeMeta(meta) as unknown as string,
        }),
      },
    });
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        !ir.uncovered.is_empty(),
        "collapsed conditional status must report uncovered"
    );

    for name in [
        "OrdersController.condStatusOverflow",
        "OrdersController.overrideStatusNonClean",
    ] {
        let ops = proc_ops(&ir, name);
        assert!(
            ops.iter().any(|op| matches!(
                op,
                Op::Write {
                    to: Some(To::Unknown),
                    ..
                }
            )),
            "{name} must emit To::Unknown for uncertain status, got {ops:?}"
        );
        assert!(
            !ops.iter().any(|op| matches!(
                op,
                Op::Write {
                    to: Some(To::State(_)),
                    ..
                }
            )),
            "{name} must NOT assume status was definitely set to a concrete state: {ops:?}"
        );
        assert!(
            !has_havoc_on(&ops, "Shipment"),
            "{name} has closed keys without `shipments` and must not havoc Shipment: {ops:?}"
        );
    }
}

#[test]
fn round1_review_soundness_regressions_fail_closed() {
    let dir = common::TempDir::new("cond-spread-r1-regressions");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { Prisma } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  // R1 #1: opaque object with DB-written property + untainted Mutable in conditional spread.
  @Post('r1-opaque-mutable-prop-write')
  async r1OpaqueMutablePropWrite(
    alias: Record<string, any>,
    payload: { shipments: unknown; [k: string]: unknown },
    cond: boolean,
    dynKey: string,
  ) {
    alias.secret = this.prisma.order;
    const { shipments, ...rest } = payload;
    void shipments;
    const box: Record<string, any> = {};
    box.k = 1;
    const merged: Record<string, any> = {
      ...rest,
      ...(cond && { meta: box }),
    };
    const picked = merged[dynKey];
    await picked.update({ where: { id: '1' }, data: { status: OrderStatus.CANCELLED } });
  }

  // R1 #2a: computed-key destructuring of closed conditional-spread object holding Mutable.
  @Post('r1-destructure-mutable-in-branch')
  async r1DestructureMutableInBranch(cond: boolean, dynKey: string) {
    const box: Record<string, any> = {};
    const { [dynKey]: picked } = { ...(cond && { meta: box }) } as Record<string, any>;
    box.run = async () => {
      await this.prisma.order.update({ where: { id: '1' }, data: { status: OrderStatus.CANCELLED } });
    };
    await picked.run();
  }

  // R1 #2b: rest destructuring alongside computed key on closed conditional-spread object holding Mutable.
  @Post('r1-rest-computed-mutable')
  async r1RestComputedMutable(cond: boolean, dynKey: string) {
    const box: Record<string, any> = {};
    const { [dynKey]: _ignored, ...rest } = { ...(cond && { meta: box }) } as Record<string, any>;
    void _ignored;
    box.run = async () => {
      await this.prisma.order.update({ where: { id: '1' }, data: { status: OrderStatus.CANCELLED } });
    };
    await rest.meta.run();
  }

  // R1 #3: LogicalOperator::And with untainted Mutable LHS and opaque RHS carrying Sql.
  @Post('r1-and-mutable-left-sql-right')
  async r1AndMutableLeftSqlRight(cond: boolean, dto: Record<string, unknown>, dynKey: string) {
    const box: Record<string, any> = {};
    box.k = 1;
    const maybeBox: any = cond ? box : null;
    const obj: Record<string, any> = {
      ...(maybeBox && { ...dto, q: Prisma.sql`AND 1=1` }),
    };
    await this.prisma.$executeRaw`SELECT id FROM "Order" WHERE id = '1' ${obj[dynKey]}`;
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    for name in [
        "OrdersController.r1OpaqueMutablePropWrite",
        "OrdersController.r1DestructureMutableInBranch",
        "OrdersController.r1RestComputedMutable",
        "OrdersController.r1AndMutableLeftSqlRight",
    ] {
        let ops = proc_ops(&ir, name);
        assert!(
            has_havoc_on(&ops, "Order"),
            "{name} MUST fail closed and havoc Order: {ops:?}"
        );
    }
}

#[test]
fn round2_review_soundness_classes_collapse_to_havoc() {
    let dir = common::TempDir::new("cond-spread-r2-regressions");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  // R2 #1: DB-reaching property in conditional spread + opaque spread + untainted Mutable.
  @Post('r2-db-spread-plus-opaque-and-mutable')
  async r2DbSpreadPlusOpaqueAndMutable(
    id: string,
    cond: boolean,
    extra: Record<string, unknown>,
  ) {
    const box: Record<string, unknown> = {};
    box.tag = 'v1';
    const obj = {
      ...(cond && { db: this.prisma.order }),
      ...extra,
      b: box,
    };
    await (obj as any).db.update({
      where: { id },
      data: { status: OrderStatus.CANCELLED },
    });
  }

  // R2 #2a: method in ternary conditional spread calling `(this as any).db.update(...)`.
  @Post('r2-method-ternary-spread-this-db')
  async r2MethodTernarySpreadThisDb(id: string, cond: boolean) {
    await ({
      db: this.prisma.order,
      ...(cond
        ? {
            run() {
              return (this as any).db.update({
                where: { id },
                data: { status: OrderStatus.CANCELLED },
              });
            },
          }
        : {
            run() {
              return null;
            },
          }),
    }).run();
  }

  // R2 #2b: method in logical-AND conditional spread calling `(this as any).db.update(...)`.
  @Post('r2-method-and-spread-this-db')
  async r2MethodAndSpreadThisDb(id: string, cond: boolean) {
    await ({
      db: this.prisma.order,
      ...(cond && {
        run() {
          return (this as any).db.update({
            where: { id },
            data: { status: OrderStatus.CANCELLED },
          });
        },
      }),
    } as any).run();
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    for name in [
        "OrdersController.r2DbSpreadPlusOpaqueAndMutable",
        "OrdersController.r2MethodTernarySpreadThisDb",
        "OrdersController.r2MethodAndSpreadThisDb",
    ] {
        let ops = proc_ops(&ir, name);
        assert!(
            has_havoc_on(&ops, "Order"),
            "{name} MUST fail closed / havoc Order: {ops:?}"
        );
    }
}
