//! Precision and adversarial fail-closed soundness tests for read-only
//! `Promise.all` / `Promise.allSettled`, batch `$transaction([...])`, and
//! `try`/`catch`/`finally` constructs (#60).

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use anabasis::check::report::PlaceFinding;
use anabasis::check::{self, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::{Ir, Op};

const SCHEMA: &str = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
  DELIVERED
  CANCELLED
}

model Customer {
  id    String @id @default(uuid())
  email String
}

model AuditLog {
  id      String @id @default(uuid())
  orderId String
  detail  String
}

model ProcessedEvent {
  key String @id
}

model Order {
  id         String      @id @default(uuid())
  customerId String
  note       String?
  status     OrderStatus @default(PENDING)
}
"#;

const CONFIG: &str = r#"
[entities.Order]
terminal = ["DELIVERED", "CANCELLED"]
"#;

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

const REPO_IFACE: &str = r#"
export interface OrderInspector {
  inspect(id: string): Promise<unknown>;
}
"#;

fn write_project(dir: &common::TempDir, controller: &str) {
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.0.join("src")).expect("src dir");
    fs::write(dir.0.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(dir.0.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(dir.0.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    fs::write(dir.0.join("src/inspector.repo.ts"), REPO_IFACE).expect("repo");
    fs::write(dir.0.join("src/orders.controller.ts"), controller).expect("controller");
}

fn check_with(ir: &Ir, checker: Checker) -> Report {
    check::check(
        ir,
        &Options {
            checker,
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .expect("check succeeds")
}

type Places = BTreeMap<String, BTreeSet<String>>;

fn reported(report: &Report, promise: Promise) -> Places {
    let mut out = Places::new();
    for entity in &report.entities {
        for p in entity.promises.iter().filter(|p| p.promise == promise) {
            for f in p.per_place() {
                match f {
                    PlaceFinding::Write {
                        at, transitions, ..
                    } => {
                        out.entry(format!("{}:{}", at.file, at.line))
                            .or_default()
                            .extend(
                                transitions
                                    .iter()
                                    .map(|t| format!("{} -> {}", t.from, t.to)),
                            );
                    }
                    PlaceFinding::Unguarded { at, .. } => {
                        out.entry(format!("{}:{}", at.file, at.line)).or_default();
                    }
                    PlaceFinding::State { state, .. } => {
                        out.entry(state.to_owned()).or_default();
                    }
                }
            }
        }
    }
    out
}

fn summary(report: &Report) -> Vec<String> {
    let mut out = Vec::new();
    for e in &report.entities {
        out.push(format!("{} states={}", e.entity, e.states));
        for promise in Promise::ALL {
            out.push(format!(
                "{} {promise} {} {:?}",
                e.entity,
                report.verdict(promise),
                reported(report, promise)
            ));
        }
    }
    out
}

fn check_with_tlc_parity(ir: &Ir) -> Report {
    let es = check_with(ir, Checker::everystate());
    match Checker::tlc() {
        Ok(tlc) => {
            let tlc_report = check_with(ir, tlc);
            assert_eq!(
                summary(&es),
                summary(&tlc_report),
                "everystate (left) and TLC (right) must agree exactly"
            );
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    es
}

fn has_havoc(ops: &[Op]) -> bool {
    ops.iter().any(|op| match op {
        Op::Havoc { .. } => true,
        Op::If {
            then, otherwise, ..
        } => has_havoc(then) || has_havoc(otherwise),
        Op::ForEach { body, .. } | Op::Transaction { body, .. } | Op::Block { body, .. } => {
            has_havoc(body)
        }
        _ => false,
    })
}

fn process_body<'a>(ir: &'a Ir, id: &str) -> &'a [Op] {
    &ir.processes
        .iter()
        .find(|p| p.id == id)
        .unwrap_or_else(|| panic!("missing process {id}"))
        .body
}

fn base_lifecycle_methods() -> &'static str {
    r#"
  @Post()
  create(@Body() body: { customerId: string }) {
    return this.prisma.order.create({ data: { customerId: body.customerId } });
  }

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { status: OrderStatus.PAID },
    });
  }

  @Post(':id/ship')
  ship(@Param('id') id: string) {
    return this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  @Post(':id/deliver')
  deliver(@Param('id') id: string) {
    return this.prisma.order.updateMany({
      where: { id, status: OrderStatus.SHIPPED },
      data: { status: OrderStatus.DELIVERED },
    });
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.prisma.order.updateMany({
      where: { id, status: { in: [OrderStatus.PENDING, OrderStatus.PAID] } },
      data: { status: OrderStatus.CANCELLED },
    });
  }
"#
}

#[test]
fn readonly_batch_promise_all_all_settled_and_try_finally_emit_no_havoc() {
    let dir = common::TempDir::new("readonly-precision");
    let controller = format!(
        r#"
import {{ Body, Controller, Get, Param, Post, Query }} from '@nestjs/common';
import {{ Prisma }} from './generated/prisma/client';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
  @Get('batch')
  async listBatch(@Query('customerId') customerId: string) {{
    const [items, total, grouped] = await this.prisma.$transaction(
      [
        this.prisma.order.findMany({{ where: {{ customerId }}, take: 20, skip: 0 }}),
        this.prisma.order.count({{ where: {{ customerId }} }}),
        this.prisma.order.groupBy({{ by: ['status'] }}),
      ],
      {{ isolationLevel: Prisma.TransactionIsolationLevel.ReadCommitted }},
    );
    return {{ items, total, grouped }};
  }}

  @Get('concurrent')
  async listConcurrent(@Query('customerId') customerId: string) {{
    const [items, total, paidCount] = await Promise.all([
      this.loadOrders(customerId),
      this.prisma.order.count(),
      this.countPaid(),
    ]);
    return {{ items, total, paidCount }};
  }}

  @Get('settled')
  async listSettled(@Query('customerId') customerId: string) {{
    const [items, total] = await Promise.allSettled([
      this.prisma.order.findMany({{ where: {{ customerId }} }}),
      this.prisma.order.count(),
    ]);
    return {{ items, total }};
  }}

  @Get(':id/try-readonly')
  async getSafe(@Param('id') id: string) {{
    try {{
      const [order, total] = await this.prisma.$transaction([
        this.prisma.order.findUnique({{ where: {{ id }} }}),
        this.prisma.order.count(),
      ]);
      return {{ order, total }};
    }} catch {{
      return null;
    }} finally {{
      await this.prisma.order.count();
    }}
  }}

  @Get(':id/try-finally-only')
  async getTryFinally(@Param('id') id: string) {{
    try {{
      return await this.prisma.order.findUnique({{ where: {{ id }} }});
    }} finally {{
      await this.prisma.order.count();
    }}
  }}

  private loadOrders(customerId: string) {{
    return this.prisma.order.findMany({{ where: {{ customerId }} }});
  }}

  private countPaid() {{
    return this.prisma.order.count({{ where: {{ status: OrderStatus.PAID }} }});
  }}
}}
"#,
        base = base_lifecycle_methods()
    );
    write_project(&dir, &controller);

    let ir = anabasis::extract(&dir.0).expect("extract succeeds");
    assert!(
        ir.uncovered.is_empty(),
        "read-only constructs must produce zero uncovered entries: {:#?}",
        ir.uncovered
    );
    for proc in [
        "OrdersController.listBatch",
        "OrdersController.listConcurrent",
        "OrdersController.listSettled",
        "OrdersController.getSafe",
        "OrdersController.getTryFinally",
    ] {
        assert!(
            process_body(&ir, proc).is_empty(),
            "unused read-only endpoint {proc} should prune to empty IR, got: {:#?}",
            process_body(&ir, proc)
        );
    }

    let report = check_with_tlc_parity(&ir);
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Holds);
    assert_eq!(report.verdict(Promise::TransitionIsGuarded), Verdict::Holds);
    assert_eq!(report.verdict(Promise::NoStaleTransition), Verdict::Holds);
    assert_eq!(report.verdict(Promise::NoDeadState), Verdict::Holds);
}

#[test]
fn batch_and_promise_all_preserve_return_tuples_for_cas_and_detect_buggy_guards() {
    // Fixed: destructured `order` from `$transaction([...])` and `Promise.all([...])`
    // keeps its `Row` binding so compare-and-set `status: order.status` holds.
    let fixed_dir = common::TempDir::new("readonly-tuple-fixed");
    let fixed_ctrl = format!(
        r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
  @Post(':id/ship-batch')
  async shipBatch(@Param('id') id: string) {{
    const [order, total] = await this.prisma.$transaction([
      this.prisma.order.findUniqueOrThrow({{ where: {{ id }} }}),
      this.prisma.order.count(),
    ]);
    if (order.status !== OrderStatus.PAID) throw new Error('not paid');
    await this.prisma.order.updateMany({{
      where: {{ id, status: order.status }},
      data: {{ status: OrderStatus.SHIPPED }},
    }});
    return total;
  }}

  @Post(':id/ship-concurrent')
  async shipConcurrent(@Param('id') id: string, @Body() body: {{ customerId: string }}) {{
    const [order, customer] = await Promise.all([
      this.prisma.order.findUniqueOrThrow({{ where: {{ id }} }}),
      this.prisma.customer.findUnique({{ where: {{ id: body.customerId }} }}),
    ]);
    if (order.status !== OrderStatus.PAID) throw new Error('not paid');
    await this.prisma.order.updateMany({{
      where: {{ id, status: order.status }},
      data: {{ status: OrderStatus.SHIPPED }},
    }});
    return customer;
  }}
}}
"#,
        base = base_lifecycle_methods()
    );
    write_project(&fixed_dir, &fixed_ctrl);
    let fixed_ir = anabasis::extract(&fixed_dir.0).expect("extract fixed");
    assert!(
        fixed_ir.uncovered.is_empty(),
        "unexpected uncovered: {:#?}",
        fixed_ir.uncovered
    );
    let fixed_report = check_with_tlc_parity(&fixed_ir);
    assert_eq!(
        fixed_report.verdict(Promise::TerminalIsFinal),
        Verdict::Holds
    );
    assert_eq!(
        fixed_report.verdict(Promise::TransitionIsGuarded),
        Verdict::Holds
    );
    assert_eq!(
        fixed_report.verdict(Promise::NoStaleTransition),
        Verdict::Holds
    );

    // Buggy: drops the `status` filter in `where` after `Promise.all` read -> must violate
    // terminal-is-final, transition-is-guarded, and no-stale-transition (not havoc).
    let buggy_dir = common::TempDir::new("readonly-tuple-buggy");
    let buggy_ctrl = format!(
        r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
  @Post(':id/ship-concurrent')
  async shipConcurrent(@Param('id') id: string, @Body() body: {{ customerId: string }}) {{
    const [order, customer] = await Promise.all([
      this.prisma.order.findUniqueOrThrow({{ where: {{ id }} }}),
      this.prisma.customer.findUnique({{ where: {{ id: body.customerId }} }}),
    ]);
    if (order.status !== OrderStatus.PAID) throw new Error('not paid');
    await this.prisma.order.update({{
      where: {{ id }},
      data: {{ status: OrderStatus.SHIPPED }},
    }});
    return customer;
  }}
}}
"#,
        base = base_lifecycle_methods()
    );
    write_project(&buggy_dir, &buggy_ctrl);
    let buggy_ir = anabasis::extract(&buggy_dir.0).expect("extract buggy");
    assert!(buggy_ir.uncovered.is_empty());
    let buggy_report = check_with_tlc_parity(&buggy_ir);
    assert_eq!(
        buggy_report.verdict(Promise::TerminalIsFinal),
        Verdict::Violated
    );
    assert_eq!(
        buggy_report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
    assert_eq!(
        buggy_report.verdict(Promise::NoStaleTransition),
        Verdict::Violated
    );
}

/// Soundness: two concurrent reads of the same tracked entity inside
/// `Promise.all([r1, r2])` can complete in reverse order (`r2` before `r1`)
/// with an external `cancel` committing between them. A guard that only fires
/// when `r1` sees CANCELLED and `r2` sees PAID MUST be reachable and violate
/// `terminal-is-final` on both everystate and TLC.
#[test]
fn promise_all_concurrent_reads_explore_reverse_order_stale_interleaving() {
    let dir = common::TempDir::new("readonly-reverse-order");
    let controller = format!(
        r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
  @Post(':id/stale-order')
  async staleOrder(@Param('id') id: string) {{
    const [first, second] = await Promise.all([
      this.prisma.order.findUniqueOrThrow({{ where: {{ id }} }}),
      this.prisma.order.findUniqueOrThrow({{ where: {{ id }} }}),
    ]);
    if (first.status === OrderStatus.CANCELLED && second.status === OrderStatus.PAID) {{
      await this.prisma.order.update({{
        where: {{ id }},
        data: {{ status: OrderStatus.SHIPPED }},
      }});
    }}
  }}
}}
"#,
        base = base_lifecycle_methods()
    );
    write_project(&dir, &controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(ir.uncovered.is_empty());
    let report = check_with_tlc_parity(&ir);
    assert_eq!(
        report.verdict(Promise::TerminalIsFinal),
        Verdict::Violated,
        "reverse-order interleaving (`second` reads PAID, `cancel` commits CANCELLED, `first` reads CANCELLED) must violate terminal-is-final"
    );
}

/// Soundness: `Promise.allSettled([asyncGuardPaid, count])` swallows
/// rejections from `asyncGuardPaid`. Even inside a row-locked transaction,
/// execution continues to the following write when `order` is CANCELLED, so
/// `terminal-is-final` MUST be violated (mutating `allSettled` to propagate
/// throws would cause a false pass).
#[test]
fn promise_all_settled_does_not_assume_fulfillment_or_abort_on_throw() {
    let dir = common::TempDir::new("readonly-all-settled-sound");
    let controller = format!(
        r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
  private async asyncGuardPaid(tx: PrismaService, id: string) {{
    const order = await tx.order.findUniqueOrThrow({{ where: {{ id }} }});
    if (order.status !== OrderStatus.PAID) throw new Error('not paid');
    return order;
  }}

  @Post(':id/settled-bypass')
  async settledBypass(@Param('id') id: string) {{
    await this.prisma.$transaction(async (tx) => {{
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${{id}} FOR UPDATE`;
      await Promise.allSettled([
        this.asyncGuardPaid(tx as unknown as PrismaService, id),
        tx.order.count(),
      ]);
      await tx.order.update({{
        where: {{ id }},
        data: {{ status: OrderStatus.SHIPPED }},
      }});
    }});
  }}
}}
"#,
        base = base_lifecycle_methods()
    );
    write_project(&dir, &controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(ir.uncovered.is_empty());
    let report = check_with_tlc_parity(&ir);
    assert_eq!(
        report.verdict(Promise::TerminalIsFinal),
        Verdict::Violated,
        "Promise.allSettled swallows asyncGuardPaid's throw, so tx.order.update still runs on CANCELLED"
    );
}

/// Soundness: `catch` writing after a read-only `try` (with or without a
/// read-only `finally`) must keep the write in the model and violate promises.
#[test]
fn readonly_try_with_writing_catch_preserves_catch_write() {
    let dir = common::TempDir::new("readonly-try-writing-catch");
    let controller = format!(
        r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
  @Post(':id/catch-write')
  async catchWrite(@Param('id') id: string) {{
    try {{
      const order = await this.prisma.order.findUniqueOrThrow({{ where: {{ id }} }});
      if (order.status !== OrderStatus.PAID) throw new Error('not paid');
      return order;
    }} catch {{
      await this.prisma.order.update({{
        where: {{ id }},
        data: {{ status: OrderStatus.SHIPPED }},
      }});
    }} finally {{
      await this.prisma.order.count();
    }}
  }}
}}
"#,
        base = base_lifecycle_methods()
    );
    write_project(&dir, &controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(ir.uncovered.is_empty());
    let report = check_with_tlc_parity(&ir);
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Violated);
    assert_eq!(
        report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
}

/// Adversarial fail-closed matrix: every non-read-only, dynamic, spread, lock,
/// claim, nested-tx, unknown-DB, over-budget, or unsupported `try`/`finally`
/// shape MUST emit `Havoc` + `uncovered` (never drop silently).
#[test]
fn adversarial_cases_fail_closed_with_havoc_and_uncovered() {
    let cases: &[(&str, &str)] = &[
        (
            "promise-all-write",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } }),
    ]);
  }"#,
        ),
        (
            "promise-all-create",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.order.create({ data: { customerId: id } }),
    ]);
  }"#,
        ),
        (
            "promise-all-delete",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.order.delete({ where: { id } }),
    ]);
  }"#,
        ),
        (
            "promise-all-row-lock-update",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.order.update({ where: { id }, data: { note: 'locked' } }),
    ]);
  }"#,
        ),
        (
            "promise-all-for-update-in-tx",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction(async (tx) => {
      await Promise.all([
        tx.order.findUnique({ where: { id } }),
        tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`,
      ]);
    });
  }"#,
        ),
        (
            "promise-all-claim",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.processedEvent.createMany({ data: [{ key: id }], skipDuplicates: true }),
    ]);
  }"#,
        ),
        (
            "promise-all-nested-tx",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.$transaction(async (tx) => tx.order.findUnique({ where: { id } })),
    ]);
  }"#,
        ),
        (
            "promise-all-spread-after-read",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string, @Body() body: { extra: Promise<unknown>[] }) {
    await Promise.all([
      this.prisma.order.findMany({ where: { id } }),
      ...body.extra,
    ]);
  }"#,
        ),
        (
            "promise-all-spread-before-read",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string, @Body() body: { extra: Promise<unknown>[] }) {
    await Promise.all([
      ...body.extra,
      this.prisma.order.findUnique({ where: { id } }),
    ]);
  }"#,
        ),
        (
            "promise-all-unknown-db-helper",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.inspector.inspect(id),
    ]);
  }"#,
        ),
        (
            "promise-all-four-tracked-reads",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.order.findFirst({ where: { id } }),
      this.prisma.order.findMany({ where: { id } }),
      this.prisma.order.count(),
    ]);
  }"#,
        ),
        (
            "promise-all-multi-read-helper-concurrent",
            r#"
  private async loadPair(id: string) {
    const a = await this.prisma.order.findUnique({ where: { id } });
    const b = await this.prisma.order.findFirst({ where: { id } });
    return [a, b];
  }

  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.loadPair(id),
      this.prisma.order.count(),
    ]);
  }"#,
        ),
        (
            "promise-all-settled-with-write",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.allSettled([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } }),
    ]);
  }"#,
        ),
        (
            "promise-race-readonly",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.race([
      this.prisma.order.findUnique({ where: { id } }),
      Promise.resolve(null),
    ]);
  }"#,
        ),
        (
            "promise-any-readonly",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.any([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.order.findFirst({ where: { id } }),
    ]);
  }"#,
        ),
        (
            "batch-tx-write",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } }),
    ]);
  }"#,
        ),
        (
            "batch-tx-create",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      this.prisma.order.create({ data: { customerId: id } }),
    ]);
  }"#,
        ),
        (
            "batch-tx-delete",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      this.prisma.order.delete({ where: { id } }),
    ]);
  }"#,
        ),
        (
            "batch-tx-untracked-model-write",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      this.prisma.auditLog.create({ data: { orderId: id, detail: 'listed' } }),
    ]);
  }"#,
        ),
        (
            "batch-tx-claim",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      this.prisma.processedEvent.createMany({ data: [{ key: id }], skipDuplicates: true }),
    ]);
  }"#,
        ),
        (
            "batch-tx-raw-lock",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`,
      this.prisma.order.findUnique({ where: { id } }),
    ]);
  }"#,
        ),
        (
            "batch-tx-raw-write",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.$executeRaw`UPDATE "Order" SET status = 'PAID' WHERE id = ${id}`,
      this.prisma.order.count(),
    ]);
  }"#,
        ),
        (
            "batch-tx-spread",
            r#"
  @Post(':id/test')
  async run(@Body() body: { extra: never[] }) {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      ...body.extra,
    ]);
  }"#,
        ),
        (
            "batch-tx-elision",
            r#"
  @Post(':id/test')
  async run() {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      ,
      this.prisma.order.count(),
    ] as never);
  }"#,
        ),
        (
            "batch-tx-nested-in-tx",
            r#"
  @Post(':id/test')
  async run() {
    await this.prisma.$transaction(async () => {
      await this.prisma.$transaction([
        this.prisma.order.findMany(),
        this.prisma.order.count(),
      ]);
    });
  }"#,
        ),
        (
            "batch-tx-on-tx-client",
            r#"
  @Post(':id/test')
  async run() {
    await this.prisma.$transaction(async (tx) => {
      await (tx as unknown as PrismaService).$transaction([
        tx.order.findMany(),
        tx.order.count(),
      ]);
    });
  }"#,
        ),
        (
            "batch-tx-unknown-db-helper",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      this.inspector.inspect(id) as never,
    ]);
  }"#,
        ),
        (
            "batch-tx-dynamic-array-var",
            r#"
  @Post(':id/test')
  async run(@Body() body: { queries: never[] }) {
    await this.prisma.$transaction(body.queries);
  }"#,
        ),
        (
            "try-finally-writes-db",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    try {
      return await this.prisma.order.findUnique({ where: { id } });
    } finally {
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    }
  }"#,
        ),
        (
            "try-catch-finally-writes-db",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    try {
      return await this.prisma.order.findUnique({ where: { id } });
    } catch {
      return null;
    } finally {
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    }
  }"#,
        ),
        (
            "try-finally-early-return-with-db",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string, @Body() body: { force: boolean }) {
    try {
      return await this.prisma.order.findUnique({ where: { id } });
    } finally {
      if (body.force) return null;
    }
  }"#,
        ),
        (
            "try-var-in-try-with-db",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    try {
      var order = await this.prisma.order.findUnique({ where: { id } });
    } catch {
      return null;
    }
    return order;
  }"#,
        ),
        (
            "try-finally-throws-in-finally",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    try {
      return await this.prisma.order.findUnique({ where: { id } });
    } finally {
      await this.prisma.order.findUniqueOrThrow({ where: { id } });
    }
  }"#,
        ),
        (
            "try-finally-nested-in-try",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string, @Body() body: { early: boolean }) {
    try {
      try {
        if (body.early) return null;
      } finally {
        await this.prisma.order.findUnique({ where: { id } });
      }
    } catch {
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    }
  }"#,
        ),
        (
            "promise-all-settled-single-write-in-tx",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      await Promise.allSettled([
        tx.order.update({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.PAID } }),
        Promise.resolve(null),
      ]);
      await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }"#,
        ),
        (
            "promise-all-settled-guard-plus-untracked-audit",
            r#"
  private async asyncGuardAndAudit(tx: PrismaService, id: string) {
    const order = await tx.order.findUniqueOrThrow({ where: { id } });
    await tx.auditLog.create({ data: { orderId: id, detail: 'checked' } });
    if (order.status !== OrderStatus.PAID) throw new Error('not paid');
    return order;
  }

  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      await Promise.allSettled([
        this.asyncGuardAndAudit(tx as unknown as PrismaService, id),
        Promise.resolve(null),
      ]);
      await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }"#,
        ),
        (
            "promise-all-settled-non-literal-single-write",
            r#"
  private wrap<T>(p: T) {
    return [p];
  }

  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.allSettled(
      this.wrap(this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } })),
    );
  }"#,
        ),
        (
            "batch-tx-raw-sql-select-fn",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.$queryRaw`SELECT cancel_order(${id})`,
    ]);
  }"#,
        ),
        (
            "promise-all-raw-sql-select-fn",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.$queryRaw`SELECT cancel_order(${id})`,
    ]);
  }"#,
        ),
        (
            "batch-tx-raw-unsafe-select-fn",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findUnique({ where: { id } }),
      this.prisma.$queryRawUnsafe('SELECT cancel_order($1)', id),
    ]);
  }"#,
        ),
        (
            "try-finally-raw-sql-select-fn",
            r#"
  @Post(':id/test')
  async run(@Param('id') id: string) {
    try {
      return await this.prisma.order.findUnique({ where: { id } });
    } finally {
      await this.prisma.$queryRaw`SELECT cancel_order(${id})`;
    }
  }"#,
        ),
        (
            "batch-tx-rekey-after-prior-moved-key",
            r#"
  @Post(':id/first')
  async first(@Param('id') id: string, @Body() body: { customerId: string }) {
    await this.prisma.order.updateMany({ where: { id }, data: { customerId: body.customerId } });
  }

  @Post(':id/test')
  async run(@Param('id') id: string, @Body() body: { customerId: string }) {
    await this.prisma.$transaction([
      this.prisma.order.findMany(),
      this.prisma.order.updateMany({ where: { id }, data: { customerId: body.customerId } }),
    ]);
  }"#,
        ),
        (
            "r2-cached-void-raw-sql-try-finally",
            r#"
  private async fireRawSql(id: string) {
    await this.prisma.$queryRaw`SELECT ship_order(${id})`;
  }

  @Post(':id/prime')
  prime(@Param('id') id: string) {
    void this.fireRawSql(id);
  }

  @Post(':id/test')
  async run(@Param('id') id: string) {
    try {
      return await this.prisma.order.findUnique({ where: { id } });
    } finally {
      void this.fireRawSql(id);
    }
  }"#,
        ),
        (
            "r2-cached-void-raw-sql-batch-tx",
            r#"
  private async fireRawSql(id: string) {
    await this.prisma.$queryRaw`SELECT ship_order(${id})`;
  }

  @Post(':id/prime')
  prime(@Param('id') id: string) {
    void this.fireRawSql(id);
  }

  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findUnique({ where: { id } }),
      (void this.fireRawSql(id), this.prisma.order.count()),
    ]);
  }"#,
        ),
        (
            "r2-cached-void-raw-sql-promise-all",
            r#"
  private async fireRawSql(id: string) {
    await this.prisma.$queryRaw`SELECT ship_order(${id})`;
  }

  @Post(':id/prime')
  prime(@Param('id') id: string) {
    void this.fireRawSql(id);
  }

  @Post(':id/test')
  async run(@Param('id') id: string) {
    await Promise.all([
      this.prisma.order.findUnique({ where: { id } }),
      (void this.fireRawSql(id), this.prisma.order.count()),
    ]);
  }"#,
        ),
        (
            "r2-cached-void-untracked-write-batch-tx",
            r#"
  private async fireAudit(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'audited' } });
  }

  @Post(':id/prime')
  prime(@Param('id') id: string) {
    void this.fireAudit(id);
  }

  @Post(':id/test')
  async run(@Param('id') id: string) {
    await this.prisma.$transaction([
      this.prisma.order.findUnique({ where: { id } }),
      (void this.fireAudit(id), this.prisma.order.count()),
    ]);
  }"#,
        ),
    ];

    for (name, method) in cases {
        let dir = common::TempDir::new(&format!("readonly-failclosed-{name}"));
        let controller = format!(
            r#"
import {{ Body, Controller, Inject, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';
import type {{ OrderInspector }} from './inspector.repo';

@Controller('orders')
export class OrdersController {{
  constructor(
    private readonly prisma: PrismaService,
    @Inject('INSPECTOR') private readonly inspector: OrderInspector,
  ) {{}}
{method}
}}
"#
        );
        write_project(&dir, &controller);
        let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert!(
            !ir.uncovered.is_empty(),
            "{name}: must emit at least one uncovered entry, got none"
        );
        let body = process_body(&ir, "OrdersController.run");
        assert!(
            has_havoc(body),
            "{name}: must emit havoc op in OrdersController.run, got: {body:#?}"
        );
    }
}

/// Soundness: a `Date.now()` evaluated inside `Promise.all([...])` or batch
/// `$transaction([...])` arguments runs before the read completes and must NOT
/// be trusted as a post-read clock for a lease expiry check.
#[test]
fn lease_clock_inside_promise_all_and_batch_tx_stays_opaque() {
    let dir = common::TempDir::new("readonly-lease-clock");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.0.join("src")).expect("src dir");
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
        dir.0.join("anabasis.toml"),
        "[entities.Job]\nterminal = [\"DONE\"]\n",
    )
    .expect("config");
    fs::write(
        dir.0.join("anabasis.promises.ts"),
        r#"
import type { Job } from './src/generated/prisma/client.js';
import { lease } from './anabasis.js';

lease<Job>('job-lease', (j) => j.leasedAt, 30_000);
"#,
    )
    .expect("promises");
    fs::write(dir.0.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    fs::write(
        dir.0.join("src/jobs.controller.ts"),
        r#"
import { Controller, Param, Post } from '@nestjs/common';
import { JobStatus } from './generated/prisma/enums';
import { PrismaService } from './prisma.service';

@Controller('jobs')
export class JobsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create() {
    return this.prisma.job.create({ data: {} });
  }

  @Post(':id/take-promise-all')
  async takePromiseAll(@Param('id') id: string) {
    const [job, now] = await Promise.all([
      this.prisma.job.findUniqueOrThrow({ where: { id } }),
      Date.now(),
    ]);
    if (job.leasedAt && now < job.leasedAt.getTime() + 30_000) return;
    await this.prisma.job.update({
      where: { id },
      data: { status: JobStatus.RUNNING, leasedAt: new Date() },
    });
  }

  @Post(':id/take-batch')
  async takeBatch(@Param('id') id: string) {
    const [job, now] = await this.prisma.$transaction([
      this.prisma.job.findUniqueOrThrow({ where: { id } }),
      Date.now() as never,
    ]);
    if (job.leasedAt && (now as unknown as number) < job.leasedAt.getTime() + 30_000) return;
    await this.prisma.job.update({
      where: { id },
      data: { status: JobStatus.RUNNING, leasedAt: new Date() },
    });
  }
}
"#,
    )
    .expect("controller");

    let ir = anabasis::extract(&dir.0).expect("extract lease project");
    let json = serde_json::to_value(&ir).expect("json");
    for proc in ["JobsController.takePromiseAll", "JobsController.takeBatch"] {
        let p = json["processes"]
            .as_array()
            .expect("processes")
            .iter()
            .find(|p| p["id"] == proc)
            .expect("process");
        let text = p.to_string();
        assert!(
            !text.contains("\"elapsed\""),
            "{proc}: clock read before/inside Promise.all or batch tx must not become an elapsed condition: {text}"
        );
    }
}

/// Read-only `Promise.all` and batch `$transaction([...])` inside a `void`
/// after-commit hook must preserve field-level write summaries (no havoc).
#[test]
fn void_hook_with_readonly_batch_and_promise_all_does_not_havoc() {
    let dir = common::TempDir::new("readonly-void-hook");
    let controller = format!(
        r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
  @Post(':id/notify')
  notify(@Param('id') id: string) {{
    void this.loadForNotify(id);
  }}

  private async loadForNotify(id: string) {{
    const [order, total] = await this.prisma.$transaction([
      this.prisma.order.findUnique({{ where: {{ id }} }}),
      this.prisma.order.count(),
    ]);
    const [items, count] = await Promise.all([
      this.prisma.order.findMany({{ where: {{ id }} }}),
      this.prisma.order.count(),
    ]);
    return {{ order, total, items, count }};
  }}
}}
"#,
        base = base_lifecycle_methods()
    );
    write_project(&dir, &controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "void hook with only read-only batch/Promise.all must not uncover: {:#?}",
        ir.uncovered
    );
    assert!(
        process_body(&ir, "OrdersController.notify").is_empty(),
        "void hook with only read-only batch/Promise.all must emit no havoc: {:#?}",
        process_body(&ir, "OrdersController.notify")
    );
}

/// Soundness: a read-only `try` with an empty `catch {}` that contains a
/// guard `throw` (or `findUniqueOrThrow`) MUST still route the throw into
/// `catch` so execution continues to downstream writes — never silently
/// preserving the guard as un-swallowed.
#[test]
fn readonly_try_with_empty_catch_still_swallows_throw() {
    let dir = common::TempDir::new("readonly-try-empty-catch-swallows");
    let controller = format!(
        r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
  @Post(':id/ship-swallowed')
  async shipAfterSwallowed(@Param('id') id: string) {{
    try {{
      const order = await this.prisma.order.findUniqueOrThrow({{ where: {{ id }} }});
      if (order.status !== OrderStatus.PAID) throw new Error('not paid');
    }} catch {{
      // swallowed!
    }}
    await this.prisma.order.update({{
      where: {{ id }},
      data: {{ status: OrderStatus.SHIPPED }},
    }});
  }}
}}
"#,
        base = base_lifecycle_methods()
    );
    write_project(&dir, &controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(ir.uncovered.is_empty(), "uncovered: {:#?}", ir.uncovered);
    let report = check_with_tlc_parity(&ir);
    assert_eq!(
        report.verdict(Promise::TerminalIsFinal),
        Verdict::Violated,
        "empty catch swallowing read-only guard throw must violate terminal-is-final: {report:#?}"
    );
}

/// R1 Finding 1 regression: `Promise.allSettled` with a single DB statement
/// that is NOT provably read-only (e.g., a guarded `update` throwing P2025 or
/// a read+throw helper that also writes an untracked table) must fail closed
/// with havoc rather than emitting an unswallowed throw that falsely passes
/// `terminal-is-final`.
#[test]
fn r1_all_settled_non_readonly_single_stmt_must_not_false_pass() {
    for (name, extra_method) in [
        (
            "single-write",
            r#"
  @Post(':id/settled')
  async settled(@Param('id') id: string) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      await Promise.allSettled([
        tx.order.update({
          where: { id, status: OrderStatus.PAID },
          data: { status: OrderStatus.PAID },
        }),
        Promise.resolve(null),
      ]);
      await tx.order.update({
        where: { id },
        data: { status: OrderStatus.SHIPPED },
      });
    });
  }"#,
        ),
        (
            "guard-and-untracked-audit",
            r#"
  private async asyncGuardAndAudit(tx: PrismaService, id: string) {
    const order = await tx.order.findUniqueOrThrow({ where: { id } });
    await tx.auditLog.create({ data: { orderId: id, detail: 'checked' } });
    if (order.status !== OrderStatus.PAID) throw new Error('not paid');
    return order;
  }

  @Post(':id/settled')
  async settled(@Param('id') id: string) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      await Promise.allSettled([
        this.asyncGuardAndAudit(tx as unknown as PrismaService, id),
        Promise.resolve(null),
      ]);
      await tx.order.update({
        where: { id },
        data: { status: OrderStatus.SHIPPED },
      });
    });
  }"#,
        ),
    ] {
        let dir = common::TempDir::new(&format!("readonly-r1-allsettled-{name}"));
        let controller = format!(
            r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ OrderStatus }} from './generated/prisma/enums';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}
{base}
{extra_method}
}}
"#,
            base = base_lifecycle_methods()
        );
        write_project(&dir, &controller);

        let ir = anabasis::extract(&dir.0).expect("extract");
        assert!(
            !ir.uncovered.is_empty(),
            "{name}: non-read-only Promise.allSettled must uncover"
        );
        assert!(
            has_havoc(process_body(&ir, "OrdersController.settled")),
            "{name}: non-read-only Promise.allSettled must emit havoc"
        );
        let report = check_with_tlc_parity(&ir);
        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "{name}: non-read-only Promise.allSettled must never falsely pass terminal-is-final: {report:#?}"
        );
    }
}
