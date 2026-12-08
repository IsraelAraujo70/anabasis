//! Precision and soundness tests for issue #100 write shapes:
//! 1. Conditional spreads in `data` / `where`
//! 2. Compare-and-set and parent-relation filters through TS casts / `AND`
//! 3. Synchronous helpers over already-fetched rows called without `await`

mod common;

use std::fs;
use std::path::Path;

use anabasis::ir::{CreateStatus, Op, To, Where};

const SCHEMA: &str = r#"
datasource db {
  provider = "postgresql"
}

enum AccountStatus {
  ACTIVE
  FROZEN
  CLOSED
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
  CANCELLED
}

model Account {
  id     String        @id @default(uuid())
  status AccountStatus @default(ACTIVE)
  orders Order[]
}

model Order {
  id           String      @id @default(uuid())
  accountId    String
  account      Account     @relation(fields: [accountId], references: [id])
  trackingCode String?
  note         String?
  status       OrderStatus @default(PENDING)
}
"#;

const CONFIG: &str = r#"
[entities.Account]
terminal = ["CLOSED"]

[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]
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

fn collect_writes<'a>(ops: &'a [Op], out: &mut Vec<&'a Op>) {
    for op in ops {
        match op {
            Op::Write { .. } | Op::Create { .. } | Op::Havoc { .. } => out.push(op),
            Op::If {
                then, otherwise, ..
            } => {
                collect_writes(then, out);
                collect_writes(otherwise, out);
            }
            Op::ForEach { body, .. } | Op::Transaction { body, .. } | Op::Block { body, .. } => {
                collect_writes(body, out);
            }
            _ => {}
        }
    }
}

fn count_ifs(ops: &[Op]) -> usize {
    ops.iter()
        .map(|op| match op {
            Op::If {
                then, otherwise, ..
            } => 1 + count_ifs(then) + count_ifs(otherwise),
            Op::ForEach { body, .. } | Op::Transaction { body, .. } | Op::Block { body, .. } => {
                count_ifs(body)
            }
            _ => 0,
        })
        .sum()
}

#[test]
fn conditional_spread_precision_shapes() {
    let dir = common::TempDir::new("write-shapes-spreads");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('and-spread')
  async andSpread(id: string, markShipped: boolean) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(markShipped && { status: OrderStatus.SHIPPED }),
      },
    });
  }

  @Post('nested-spread')
  async nestedSpread(id: string, outer: boolean, ship: boolean) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(outer
          ? { ...(ship ? { status: OrderStatus.SHIPPED } : { status: OrderStatus.CANCELLED }) }
          : {}),
      },
    });
  }

  @Post('multi-field-and-nullish-spread')
  async multiFieldAndNullishSpread(id: string, markShipped: boolean, code?: string) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(markShipped ? { status: OrderStatus.SHIPPED, trackingCode: code ?? null } : undefined),
        ...(false && { status: OrderStatus.CANCELLED }),
      },
    });
  }

  @Post('create-spread')
  async createSpread(accountId: string, prePaid: boolean) {
    await this.prisma.order.create({
      data: {
        accountId,
        ...(prePaid ? { status: OrderStatus.PAID } : {}),
      },
    });
  }

  @Post('direct-cond-obj')
  async directCondObj(id: string, markShipped: boolean) {
    const patch = markShipped ? { status: OrderStatus.SHIPPED } : {};
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: patch,
    });
  }

  @Post('non-sensitive-no-branch')
  async nonSensitiveNoBranch(id: string, code?: string, note?: string) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: {
        status: OrderStatus.SHIPPED,
        ...(code ? { trackingCode: code } : {}),
        ...(note && { note }),
      },
    });
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "unexpected uncovered: {:?}",
        ir.uncovered
    );

    let proc_body = |id: &str| {
        &ir.processes
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing process {id}"))
            .body
    };

    // `andSpread`: one precise write to SHIPPED inside an `if`, no unknown writes.
    let mut ops = Vec::new();
    collect_writes(proc_body("OrdersController.andSpread"), &mut ops);
    assert_eq!(ops.len(), 1);
    assert!(matches!(
        ops[0],
        Op::Write {
            to: Some(To::State(s)),
            ..
        } if s == "SHIPPED"
    ));

    // `nestedSpread`: two precise writes (SHIPPED and CANCELLED), zero unknown/havoc.
    ops.clear();
    collect_writes(proc_body("OrdersController.nestedSpread"), &mut ops);
    let states: Vec<&str> = ops
        .iter()
        .filter_map(|op| match op {
            Op::Write {
                to: Some(To::State(s)),
                ..
            } => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(states, vec!["SHIPPED", "CANCELLED"]);

    // `multiFieldAndNullishSpread`: only SHIPPED (the `false &&` spread never sets CANCELLED).
    ops.clear();
    collect_writes(
        proc_body("OrdersController.multiFieldAndNullishSpread"),
        &mut ops,
    );
    assert_eq!(ops.len(), 1);
    assert!(matches!(
        ops[0],
        Op::Write {
            to: Some(To::State(s)),
            ..
        } if s == "SHIPPED"
    ));

    // `createSpread`: creates PAID on one branch and default on the other.
    ops.clear();
    collect_writes(proc_body("OrdersController.createSpread"), &mut ops);
    assert_eq!(ops.len(), 2);
    assert!(matches!(
        ops[0],
        Op::Create {
            status: CreateStatus::State(s),
            ..
        } if s == "PAID"
    ));
    assert!(matches!(
        ops[1],
        Op::Create {
            status: CreateStatus::Default,
            ..
        }
    ));

    // `directCondObj`: direct conditional object in `data` branches cleanly to SHIPPED.
    ops.clear();
    collect_writes(proc_body("OrdersController.directCondObj"), &mut ops);
    assert_eq!(ops.len(), 1);
    assert!(matches!(
        ops[0],
        Op::Write {
            to: Some(To::State(s)),
            ..
        } if s == "SHIPPED"
    ));

    // `nonSensitiveNoBranch`: non-sensitive conditional spreads collapse without adding `if`s.
    assert_eq!(
        count_ifs(proc_body("OrdersController.nonSensitiveNoBranch")),
        0
    );
}

#[test]
fn proto_in_conditional_spread_collapses_soundly() {
    let dir = common::TempDir::new("write-shapes-proto");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('proto-spread')
  async protoSpread(id: string, cond: boolean, proto: object) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(cond ? { __proto__: proto, status: OrderStatus.SHIPPED } : {}),
      },
    });
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        !ir.uncovered.is_empty(),
        "__proto__ in conditional spread must be reported uncovered"
    );
    let body = &ir.processes[0].body;
    let mut ops = Vec::new();
    collect_writes(body, &mut ops);
    assert!(
        ops.iter().any(|op| matches!(
            op,
            Op::Write {
                to: Some(To::Unknown),
                ..
            } | Op::Havoc { .. }
        )),
        "expected unknown write or havoc for __proto__ spread, got {ops:?}"
    );
}

#[test]
fn casts_in_where_and_narrowing_preserve_filters() {
    let dir = common::TempDir::new("write-shapes-casts");
    write_project(
        &dir.0,
        r#"
import { ConflictException, Controller, Post } from '@nestjs/common';
import { AccountStatus, OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('cast-in-array')
  async castInArray(id: string) {
    await this.prisma.order.updateMany({
      where: ({
        id,
        status: { in: [OrderStatus.PENDING, OrderStatus.PAID] as const },
      } satisfies Record<string, unknown>)!,
      data: { status: OrderStatus.CANCELLED },
    });
  }

  @Post('cast-cas-and-parent')
  async castCasAndParent(id: string, accountId: string, note?: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if ((order.status as OrderStatus) !== OrderStatus.PAID) {
      throw new ConflictException('not paid');
    }
    const accountFilter = { status: AccountStatus.ACTIVE } satisfies Record<string, unknown>;
    await this.prisma.order.updateMany({
      where: <Record<string, unknown>>{
        id,
        accountId,
        AND: [
          { account: { isNot: { status: AccountStatus.CLOSED } } },
          { status: order.status as OrderStatus },
          { account: accountFilter },
        ],
        ...(note ? { note } : {}),
      }!,
      data: { status: OrderStatus.SHIPPED },
    });
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "unexpected uncovered: {:?}",
        ir.uncovered
    );

    let cast_in = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.castInArray")
        .expect("castInArray");
    let mut ops = Vec::new();
    collect_writes(&cast_in.body, &mut ops);
    assert!(matches!(
        ops.as_slice(),
        [Op::Write {
            filter: Where::In(states),
            to: Some(To::State(to)),
            ..
        }] if states == &["PENDING", "PAID"] && to == "CANCELLED"
    ));

    let cas = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.castCasAndParent")
        .expect("castCasAndParent");
    ops.clear();
    collect_writes(&cas.body, &mut ops);
    assert_eq!(ops.len(), 1);
    match ops[0] {
        Op::Write {
            filter: Where::SameAs(bind),
            related,
            to: Some(To::State(to)),
            ..
        } => {
            assert_eq!(to, "SHIPPED");
            assert_eq!(bind, "order");
            assert_eq!(related.len(), 1);
            assert_eq!(related[0].entity, "Account");
        }
        other => panic!("expected guarded CAS + parent-filtered write, got {other:?}"),
    }
}

#[test]
fn sync_helpers_over_fetched_rows_do_not_havoc() {
    let dir = common::TempDir::new("write-shapes-sync-helpers");
    write_project(
        &dir.0,
        r#"
import { ConflictException, Controller, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

function summarizeRows(rows: { id: string; status: OrderStatus }[]) {
  const ids = rows.map((r) => r.id);
  const paidCount = rows.filter((r) => r.status === OrderStatus.PAID).length;
  return { ids, paidCount };
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  private hasCancelled(orders: { status: OrderStatus }[]): boolean {
    for (const order of orders) {
      if (order.status === OrderStatus.CANCELLED) {
        return true;
      }
    }
    return false;
  }

  private assertAllPaid(orders: { status: OrderStatus }[]): void {
    for (const order of orders) {
      if (order.status !== OrderStatus.PAID) {
        throw new ConflictException('not all paid');
      }
    }
  }

  @Post('ship-batch')
  async shipBatch(accountId: string) {
    const orders = await this.prisma.order.findMany({ where: { accountId } });
    const summary = summarizeRows(orders);
    if (this.hasCancelled(orders) || summary.paidCount === 0) {
      throw new ConflictException('batch cannot ship');
    }
    this.assertAllPaid(orders);
    for (const order of orders) {
      await this.prisma.order.updateMany({
        where: { id: order.id, status: OrderStatus.PAID },
        data: { status: OrderStatus.SHIPPED },
      });
    }
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "pure sync helpers over rows must not report uncovered: {:?}",
        ir.uncovered
    );
    let ship = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.shipBatch")
        .expect("shipBatch");
    let mut ops = Vec::new();
    collect_writes(&ship.body, &mut ops);
    assert!(
        !ops.iter().any(|op| matches!(op, Op::Havoc { .. })),
        "pure sync helpers over rows must not emit havoc: {ops:?}"
    );
    assert_eq!(ops.len(), 1);
}

/// R2 #3: `cond ? { set: new Date() } : null` must preserve `Value::Null` on
/// the `else` branch (writing `null` to clear a lease) instead of turning it
/// into `Value::Undefined` (omitting the column write).
#[test]
fn conditional_null_value_preserves_null_write() {
    let dir = common::TempDir::new("write-shapes-cond-null");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.0.join("src")).expect("src dir");
    fs::write(
        dir.0.join("anabasis.toml"),
        "[entities.Job]\nterminal = [\"DONE\"]\n",
    )
    .expect("config");
    fs::write(
        dir.0.join("prisma/schema.prisma"),
        r#"
datasource db {
  provider = "postgresql"
}

enum JobStatus {
  QUEUED
  RUNNING
  DONE
}

model Job {
  id       String    @id @default(uuid())
  status   JobStatus @default(QUEUED)
  leasedAt DateTime?
}
"#,
    )
    .expect("schema");
    fs::write(
        dir.0.join("anabasis.promises.ts"),
        r#"
import { lease } from './anabasis';
import type { Job } from './src/generated/prisma/client';

lease<Job>('job-lease', (j) => j.leasedAt, 30_000);
"#,
    )
    .expect("promises");
    fs::write(dir.0.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    fs::write(
        dir.0.join("src/jobs.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('jobs')
export class JobsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('touch-lease')
  async touchLease(id: string, renew: boolean) {
    await this.prisma.job.update({
      where: { id },
      data: {
        leasedAt: renew ? { set: new Date() } : null,
      },
    });
  }
}
"#,
    )
    .expect("controller");

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "unexpected uncovered: {:?}",
        ir.uncovered
    );
    let body = &ir.processes[0].body;
    let mut writes = Vec::new();
    collect_writes(body, &mut writes);
    assert_eq!(
        writes.len(),
        2,
        "expected both renew (now) and release (null) writes, got {writes:?}"
    );
    let has_null_set = writes.iter().any(|op| {
        matches!(
            op,
            Op::Write { set, .. } if matches!(set.get("leasedAt"), Some(anabasis::ir::Update::Set(anabasis::ir::Val::Null)))
        )
    });
    assert!(
        has_null_set,
        "expected else branch to emit leasedAt = null, got {writes:?}"
    );
}

#[test]
fn object_values_enum_filter_and_some_resolves_concrete_in_guard() {
    let dir = common::TempDir::new("write-shapes-enum-values-filter");
    write_project(
        &dir.0,
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

enum OrderStatusModel {
  PENDING = 'PENDING',
  PAID = 'PAID',
  SHIPPED = 'SHIPPED',
  CANCELLED = 'CANCELLED',
}

const TRANSITIONS: readonly (readonly [OrderStatusModel, OrderStatusModel])[] = [
  [OrderStatusModel.PENDING, OrderStatusModel.CANCELLED],
  [OrderStatusModel.PAID, OrderStatusModel.CANCELLED],
];

function statusesInto(target: OrderStatusModel): OrderStatusModel[] {
  return Object.values(OrderStatusModel).filter((from) =>
    TRANSITIONS.some(([s, t]) => s === from && t === target),
  );
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('cancel')
  async cancel(id: string) {
    await this.prisma.order.updateMany({
      where: { id, status: { in: statusesInto(OrderStatusModel.CANCELLED) } },
      data: { status: OrderStatusModel.CANCELLED },
    });
  }
}
"#,
    );

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "unexpected uncovered: {:?}",
        ir.uncovered
    );
    let mut writes = Vec::new();
    collect_writes(&ir.processes[0].body, &mut writes);
    assert_eq!(writes.len(), 1, "expected 1 write, got {writes:?}");
    match writes[0] {
        Op::Write {
            filter: anabasis::ir::Where::In(states),
            ..
        } => {
            assert_eq!(states, &["PENDING", "PAID"]);
        }
        other => panic!("expected concrete Where::In([PENDING, PAID]), got {other:?}"),
    }
}
