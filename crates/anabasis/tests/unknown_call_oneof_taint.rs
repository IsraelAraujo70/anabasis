//! Regression tests for issue #209:
//! Passing a `Value::OneOf` containing `Unknown | SummaryArg | Name | Row` to
//! an arbitrary unknown call alongside a DB-reaching receiver or argument must
//! not flip global `shared_db.any_prop = true` or emit spurious defined-getter
//! havoc on unrelated controllers and pure mappers, while preserving 100%
//! soundness for `Instance`, `Class`, `Mutable`, conditional/logical/aliased
//! globals and `this.<field>` targets, bare `this`, escaped closures,
//! destructuring/parameter defaults, spreads, inlined helpers, detached
//! summaries, and explicit property-mutating built-ins (`Object.assign`,
//! `Object.defineProperty`, `Reflect.set`).

mod common;

use std::collections::BTreeSet;
use std::fs;

use anabasis::ir::{Ir, Op, To};

const SCHEMA: &str = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  CANCELLED
}

enum PaymentStatus {
  OPEN
  SETTLED
}

model Order {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
  note   String?
}

model Payment {
  id     String        @id @default(uuid())
  status PaymentStatus @default(OPEN)
}

model AuditLog {
  id      String @id @default(uuid())
  orderId String
  detail  String
}
"#;

const CONFIG: &str = r#"
[entry_points]
mode = "framework"

[entities.Order]
terminal = ["CANCELLED"]

[entities.Payment]
terminal = ["SETTLED"]
"#;

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

fn collect_ops(ops: &[Op], out: &mut Vec<String>) {
    for op in ops {
        match op {
            Op::Read { .. } => out.push("read".to_owned()),
            Op::ReadMany { .. } => out.push("read_many".to_owned()),
            Op::Write { entity, to, .. } => {
                let state = match to {
                    Some(To::State(s)) => s.as_str(),
                    Some(To::Unknown) => "unknown",
                    None => "",
                };
                out.push(format!("write:{entity}:{state}"));
            }
            Op::Create { entity, .. } => out.push(format!("create:{entity}")),
            Op::Havoc { entity, fields, .. } => {
                let f = match fields {
                    None => "*".to_owned(),
                    Some(fs) => fs.join(","),
                };
                out.push(format!("havoc:{entity}:{f}"));
            }
            Op::If {
                then, otherwise, ..
            } => {
                out.push("if".to_owned());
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

fn process_ops(ir: &Ir, suffix: &str) -> Vec<String> {
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id.ends_with(suffix))
        .unwrap_or_else(|| {
            let names: Vec<&str> = ir.processes.iter().map(|p| p.id.as_str()).collect();
            panic!("missing process `{suffix}`; found: {names:?}")
        });
    let mut out = Vec::new();
    collect_ops(&proc.body, &mut out);
    out
}

fn maybe_process_ops(ir: &Ir, suffix: &str) -> Vec<String> {
    match ir.processes.iter().find(|p| p.id.ends_with(suffix)) {
        Some(proc) => {
            let mut out = Vec::new();
            collect_ops(&proc.body, &mut out);
            out
        }
        None => Vec::new(),
    }
}

fn process_havoc_lines(ir: &Ir, suffix: &str) -> BTreeSet<u32> {
    fn walk(ops: &[Op], out: &mut BTreeSet<u32>) {
        for op in ops {
            match op {
                Op::Havoc { at, .. } => {
                    out.insert(at.line);
                }
                Op::If {
                    then, otherwise, ..
                } => {
                    walk(then, out);
                    walk(otherwise, out);
                }
                Op::ForEach { body, .. }
                | Op::Transaction { body, .. }
                | Op::Block { body, .. } => {
                    walk(body, out);
                }
                _ => {}
            }
        }
    }
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id.ends_with(suffix))
        .unwrap_or_else(|| {
            let names: Vec<&str> = ir.processes.iter().map(|p| p.id.as_str()).collect();
            panic!("missing process `{suffix}`; found: {names:?}")
        });
    let mut out = BTreeSet::new();
    walk(&proc.body, &mut out);
    out
}

fn line_of(source: &str, marker: &str) -> u32 {
    source
        .lines()
        .enumerate()
        .find_map(|(i, l)| l.contains(marker).then_some(i as u32 + 1))
        .unwrap_or_else(|| panic!("missing marker `{marker}`"))
}

#[test]
fn oneof_name_row_unknown_in_unknown_call_does_not_poison_any_prop() {
    let dir = common::TempDir::new("issue-209-no-any-prop-poison");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src/orders")).expect("orders dir");
    fs::create_dir_all(root.join("src/payments")).expect("payments dir");
    fs::create_dir_all(root.join("src/health")).expect("health dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    // Cache subclass with an external base `.delete()` method and a DB-tainted
    // field `loader`, so `this.cache.delete(order.id)` reaches
    // `taint_unknown_call_targets` with `order.id` being `OneOf([Name, Name])`.
    fs::write(
        root.join("src/orders/order-cache.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { ExternalCache } from 'external-cache';

@Injectable()
export class OrderCacheService extends ExternalCache {
  loader: unknown = null;
}
"#,
    )
    .expect("order-cache.service");

    // Pure entity mapper + benign DTO getter. Because real TS/NestJS projects
    // have getters (so `writes.accessor(...)` is true), flipping
    // `shared_db.any_prop = true` turns every property read on `Row` /
    // `Unknown` into `Value::Reaching` and floods unrelated controllers and
    // pure mappers with spurious "reads a property that may invoke a defined
    // getter reaching the database" havoc.
    fs::write(
        root.join("src/orders/order.mapper.ts"),
        r#"
export interface OrderDto {
  id: string;
  status: string;
  note: string | null;
}

export class OrderPresenter {
  constructor(private readonly raw: OrderDto) {}

  get id(): string {
    return this.raw.id;
  }

  get status(): string {
    return this.raw.status;
  }

  get note(): string | null {
    return this.raw.note;
  }
}

export function toOrderDto(order: { id: string; status: string; note: string | null }): OrderDto {
  return {
    id: order.id,
    status: order.status,
    note: order.note,
  };
}
"#,
    )
    .expect("order.mapper");

    fs::write(
        root.join("src/orders/orders.controller.ts"),
        r#"
import { Controller, Get, Param, Post, Query } from '@nestjs/common';
import { externalQueue } from 'external-queue';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';
import { OrderCacheService } from './order-cache.service.js';
import { toOrderDto } from './order.mapper.js';

export const globalCleanList = ['a', 'b'];

@Controller('orders')
export class OrdersController {
  private readonly localMap = new Map<string, unknown>();

  constructor(
    private readonly prisma: PrismaService,
    private readonly cache: OrderCacheService,
  ) {}

  @Post(':id/warm-cache')
  async warmCache(@Param('id') id: string, @Query('useFirst') useFirst: boolean) {
    // Taints `OrderCacheService.loader` so `this.cache` reaches DB while
    // `this.cache.delete` remains an unknown inherited method.
    this.cache.loader = this.prisma.order;

    const order = useFirst
      ? await this.prisma.order.findFirst({ where: { id } })
      : await this.prisma.order.findUnique({ where: { id } });
    if (!order) return null;

    // `order` is `OneOf([Row, Row])`; `order.id` is `OneOf([Name, Name])`.
    this.cache.delete(order.id);
    this.localMap.set(order.id, () => this.prisma.order.findUnique({ where: { id } }));
    externalQueue.enqueue(order, this.prisma.order);

    const optionalNote = useFirst ? order.note : 'fallback';
    externalQueue.enqueue(optionalNote, this.prisma.order);

    // R1 Finding 7: `count++` inside a `for..of` loop must NOT falsely taint
    // `globalCleanList` in `shared_db.globals`.
    let count = 0;
    for (const _item of globalCleanList) {
      count++;
      this.cache.delete(count);
    }

    // Detached void hook exercising OneOf([Name, Name]), receiver-only
    // SummaryArg, receiver-only local object literal, and Reaching([Func, Null]).
    void this.invalidateDetached(id, useFirst);
  }

  private async invalidateDetached(id: string, useFirst: boolean) {
    const order = useFirst
      ? await this.prisma.order.findFirst({ where: { id } })
      : await this.prisma.order.findUnique({ where: { id } });
    if (!order) return;
    this.cache.delete(order.id);
    this.cache.delete(id);
    const opts = { retries: 3 };
    this.cache.delete(opts);
    const loader = useFirst ? () => this.prisma.order.findUnique({ where: { id } }) : null;
    externalQueue.enqueue(loader);
  }

  @Get(':id')
  async getOrder(@Param('id') id: string) {
    const order = await this.prisma.order.findUnique({ where: { id } });
    if (!order) return null;
    return toOrderDto(order);
  }

  @Post(':id/pay')
  async payOrder(@Param('id') id: string) {
    const order = await this.prisma.order.findUnique({ where: { id } });
    if (!order || order.status !== OrderStatus.PENDING) {
      return null;
    }
    return this.prisma.order.update({
      where: { id },
      data: { status: OrderStatus.PAID },
    });
  }
}
"#,
    )
    .expect("orders.controller");

    // Unrelated controller touching Payment only and reading `globalCleanList`.
    fs::write(
        root.join("src/payments/payments.controller.ts"),
        r#"
import { Controller, Get, Param, Post } from '@nestjs/common';
import { PaymentStatus } from '../generated/prisma/enums.js';
import { globalCleanList } from '../orders/orders.controller.js';
import { PrismaService } from '../prisma.service.js';

@Controller('payments')
export class PaymentsController {
  constructor(private readonly prisma: PrismaService) {}

  @Get('clean-list')
  cleanList() {
    return globalCleanList.map((x) => x.toUpperCase());
  }

  @Post(':id/settle')
  async settle(@Param('id') id: string) {
    const payment = await this.prisma.payment.findUnique({ where: { id } });
    if (!payment || payment.status !== PaymentStatus.OPEN) {
      return null;
    }
    return this.prisma.payment.update({
      where: { id },
      data: { status: PaymentStatus.SETTLED },
    });
  }
}
"#,
    )
    .expect("payments.controller");

    // Completely unrelated non-DB controller reading properties on an unknown
    // report and calling fluent methods on a reply parameter.
    fs::write(
        root.join("src/health/health.controller.ts"),
        r#"
import { Controller, Get, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';

@Controller('health')
export class HealthController {
  @Get('dependencies')
  async getDependencies(@Res() reply: FastifyReply) {
    const report = await checkDependencies();
    const code = report.status === 'ok' ? 200 : 503;
    reply.status(code).send({
      status: report.status,
      db: report.checks.db.status,
    });
  }
}
"#,
    )
    .expect("health.controller");

    let ir = anabasis::extract(root).expect("extract");

    // 1. No spurious defined-getter havoc anywhere in the project.
    let getter_havocs: Vec<_> = ir
        .uncovered
        .iter()
        .filter(|u| u.why.contains("defined getter"))
        .collect();
    assert!(
        getter_havocs.is_empty(),
        "must not flip shared_db.any_prop or emit spurious defined-getter havoc, got: {getter_havocs:#?}"
    );

    // 2. Unrelated HealthController and cleanList have zero ops and zero uncovered entries.
    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must have zero DB/havoc ops, got: {health_ops:?}"
    );
    let clean_list_ops = maybe_process_ops(&ir, "PaymentsController.cleanList");
    assert!(
        clean_list_ops.is_empty(),
        "globalCleanList must not be falsely tainted by count++ inside for..of, got: {clean_list_ops:?}"
    );
    let health_uncovered: Vec<_> = ir
        .uncovered
        .iter()
        .filter(|u| u.at.file == "src/health/health.controller.ts")
        .collect();
    assert!(
        health_uncovered.is_empty(),
        "HealthController must have zero uncovered entries, got: {health_uncovered:#?}"
    );

    // 3. Pure entity mapper file has zero uncovered entries.
    let mapper_uncovered: Vec<_> = ir
        .uncovered
        .iter()
        .filter(|u| u.at.file == "src/orders/order.mapper.ts")
        .collect();
    assert!(
        mapper_uncovered.is_empty(),
        "pure mapper must have zero uncovered entries, got: {mapper_uncovered:#?}"
    );

    // 4. Clean OrdersController.getOrder, OrdersController.payOrder, and
    //    PaymentsController.settle remain completely havoc-free and precise.
    let get_ops = process_ops(&ir, "OrdersController.getOrder");
    assert!(
        !get_ops.iter().any(|o| o.starts_with("havoc:")),
        "OrdersController.getOrder must have zero havoc, got: {get_ops:?}"
    );
    let pay_ops = process_ops(&ir, "OrdersController.payOrder");
    assert!(
        pay_ops.iter().any(|o| o == "read")
            && pay_ops.iter().any(|o| o == "if")
            && pay_ops.iter().any(|o| o == "write:Order:PAID")
            && !pay_ops.iter().any(|o| o.starts_with("havoc:")),
        "OrdersController.payOrder must stay precise with zero havoc, got: {pay_ops:?}"
    );
    let settle_ops = process_ops(&ir, "PaymentsController.settle");
    assert!(
        settle_ops.iter().any(|o| o == "read")
            && settle_ops.iter().any(|o| o == "if")
            && settle_ops.iter().any(|o| o == "write:Payment:SETTLED")
            && !settle_ops.iter().any(|o| o.starts_with("havoc:")),
        "PaymentsController.settle must stay precise with zero havoc, got: {settle_ops:?}"
    );
}

#[test]
fn oneof_soundness_for_instance_class_mutable_compound_and_aliased_targets() {
    let dir = common::TempDir::new("issue-209-soundness-targets");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    fs::write(
        root.join("src/boxes.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { getExternalObj } from 'external-obj';
import { stash } from 'external-stash';
import { PrismaClient } from './generated/prisma/client.js';

export const modulePrisma = new PrismaClient();

@Injectable()
export class BoxA {
  secret: any = null;
}

@Injectable()
export class BoxB {
  secret: any = null;
}

@Injectable()
export class MixedBox {
  secret: any = null;
}

@Injectable()
export class SelfBox {
  secret: any = null;

  attach(flag: boolean, db: unknown) {
    stash(flag ? this : selfFallbackGlobal, db);
  }
}

@Injectable()
export class ObjBox {
  secret: any = null;
}

@Injectable()
export class ArrBox {
  secret: any = null;
}

@Injectable()
export class OptionalHolder {
  map = new Map<string, any>();
}

@Injectable()
export class NestedHolder {
  inner: Record<string, any> = getExternalObj();
}

export class StaticBoxA {
  static secret: any = null;
}

export class StaticBoxB {
  static secret: any = null;
}

export const mutGlobalA: Record<string, any> = {};
export const mutGlobalB: Record<string, any> = {};
export const mutMergedUnknownGlobal = new Map<string, any>();
export const mutSetUnknownGlobal = new Map<string, any>();

export const globalMapA = new Map<string, any>();
export const globalMapB = new Map<string, any>();

export const coalesceA = new Map<string, any>();
export const coalesceB = new Map<string, any>();
export const orA = new Map<string, any>();
export const orB = new Map<string, any>();
export const andB = new Map<string, any>();
export const seqB = new Map<string, any>();
export const castGlobal = new Map<string, any>();

export const aliasGlobalA = new Map<string, any>();
export const aliasGlobalB = new Map<string, any>();
export const reassignedGlobalA = new Map<string, any>();
export const reassignedGlobalB = new Map<string, any>();
export const reassignedReachGlobal = new Map<string, any>();
export const spreadObjGlobal: Record<string, any> = getExternalObj();
export const mixedGlobal = new Map<string, any>();
export const selfFallbackGlobal = new Map<string, any>();
export const spreadGlobalA = new Map<string, any>();
export const spreadGlobalB = new Map<string, any>();
export const spreadVarA = new Map<string, any>();
export const spreadVarB = new Map<string, any>();
export const spreadCondA = new Map<string, any>();
export const spreadCondB = new Map<string, any>();
export const forOfGlobalA = new Map<string, any>();
export const forOfGlobalB = new Map<string, any>();
export const destructDefaultGlobal = new Map<string, any>();
export const paramDefaultGlobal = new Map<string, any>();
export const nsAssignGlobalA = new Map<string, any>();
export const nsAssignGlobalB = new Map<string, any>();
export const nsCastGlobal = new Map<string, any>();
"#,
    )
    .expect("boxes");

    let controller_src = r#"
import { Body, Controller, Get, Optional, Param, Post, Query, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { stash } from 'external-stash';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';
import * as ns from './boxes.js';
import {
  aliasGlobalA,
  aliasGlobalB,
  andB,
  ArrBox,
  BoxA,
  BoxB,
  castGlobal,
  coalesceA,
  coalesceB,
  destructDefaultGlobal,
  forOfGlobalA,
  forOfGlobalB,
  globalMapA,
  globalMapB,
  MixedBox,
  mixedGlobal,
  modulePrisma,
  mutGlobalA,
  mutGlobalB,
  mutMergedUnknownGlobal,
  mutSetUnknownGlobal,
  NestedHolder,
  nsAssignGlobalA,
  nsAssignGlobalB,
  nsCastGlobal,
  ObjBox,
  OptionalHolder,
  orA,
  orB,
  paramDefaultGlobal,
  reassignedGlobalA,
  reassignedGlobalB,
  reassignedReachGlobal,
  SelfBox,
  seqB,
  spreadCondA,
  spreadCondB,
  spreadGlobalA,
  spreadGlobalB,
  spreadObjGlobal,
  spreadVarA,
  spreadVarB,
  StaticBoxA,
  StaticBoxB,
} from './boxes.js';

const assignAlias = Object.assign;

function stashWithDefault(db: unknown, m = paramDefaultGlobal) {
  stash(m, db);
}

function stashHelper(flag: boolean, target: Record<string, any>, other: Record<string, any>, db: unknown) {
  assignAlias(flag ? target : other, { hiddenDb: db });
}

function makeMutator(req: Record<string, any>) {
  return (db: unknown) => {
    stashHelper(true, req, {}, db);
    return req;
  };
}

@Controller('orders')
export class OrdersController {
  private readonly fieldMapA = new Map<string, any>();
  private readonly fieldMapB = new Map<string, any>();
  private readonly aliasFieldA = new Map<string, any>();
  private readonly aliasFieldB = new Map<string, any>();
  private readonly closureSecretMap = new Map<string, any>();

  constructor(
    private readonly prisma: PrismaService,
    private readonly boxA: BoxA,
    private readonly boxB: BoxB,
    private readonly mixedBox: MixedBox,
    private readonly selfBox: SelfBox,
    private readonly objBox: ObjBox,
    private readonly arrBox: ArrBox,
    private readonly nestedHolder: NestedHolder,
    @Optional() private readonly optHolder?: OptionalHolder,
  ) {}

  private makeStasher() {
    const alias = this.closureSecretMap;
    return () => stash(alias, this.prisma.order);
  }

  @Post('stash-all')
  stashAll(@Query('flag') flag: boolean, @Body() body: Record<string, any>) {
    // 1. OneOf of Value::Instance
    stash(flag ? this.boxA : this.boxB, this.prisma.order);
    // 2. OneOf of Value::Class
    stash(flag ? StaticBoxA : StaticBoxB, this.prisma.order);
    // 3. OneOf / merged Value::Mutable + Mutable merged with Unknown (R1 Finding 1a)
    stash(flag ? mutGlobalA : mutGlobalB, this.prisma.order);
    const localMut: Record<string, any> = {};
    stash(flag ? localMut : mutMergedUnknownGlobal, this.prisma.order);
    const localMut2: Record<string, any> = {};
    (flag ? localMut2 : mutSetUnknownGlobal).set('k', this.prisma.order);
    // 4. Direct compound expressions on globals
    stash(flag ? globalMapA : globalMapB, this.prisma.order);
    stash(coalesceA ?? coalesceB, this.prisma.order);
    stash(orA || orB, this.prisma.order);
    stash(flag && andB, this.prisma.order);
    stash((0, seqB), this.prisma.order);
    stash((castGlobal as any)!, this.prisma.order);
    // 5. Direct conditional `this.<field>`, bare `this`, `@Optional()` holder, 2-level nested holder
    stash(flag ? this.fieldMapA : this.fieldMapB, this.prisma.order);
    this.selfBox.attach(flag, this.prisma.order);
    stash(this.optHolder?.map, this.prisma.order);
    stash(this.nestedHolder.inner.map, this.prisma.order);
    // 6. Aliased local variables holding conditional globals / fields / mixed / Reaching / opaque spread
    const aliasedGlobals = flag ? aliasGlobalA : aliasGlobalB;
    stash(aliasedGlobals, this.prisma.order);
    const aliasedFields = flag ? this.aliasFieldA : this.aliasFieldB;
    stash(aliasedFields, this.prisma.order);
    let reassigned: Map<string, any>;
    if (flag) {
      reassigned = reassignedGlobalA;
    } else {
      reassigned = reassignedGlobalB;
    }
    stash(reassigned, this.prisma.order);
    let reachBox: any;
    if (flag) {
      reachBox = reassignedReachGlobal;
    } else {
      reachBox = this.prisma.order;
    }
    stash(reachBox, this.prisma.order);
    stash({ ...spreadObjGlobal }, this.prisma.order);
    const mixed = flag ? this.mixedBox : mixedGlobal;
    stash(mixed, this.prisma.order);
    // 7. Spread arguments (also verifying `this.prisma`, `modulePrisma`, and `ns.modulePrisma` stay uncorrupted!)
    stash(...[flag ? spreadGlobalA : spreadGlobalB, this.prisma.order]);
    stash(...[spreadGlobalA, modulePrisma.order]);
    stash(...[spreadGlobalB, ns.modulePrisma.order]);
    const targets = [spreadVarA, spreadVarB];
    stash(...targets, this.prisma.order);
    stash(...(flag ? [spreadCondA] : [spreadCondB]), this.prisma.order);
    // 8. Escaped closure, for..of over array literal, defaults, object/array literals, namespace
    const runClosure = this.makeStasher();
    runClosure();
    for (const m of [forOfGlobalA, forOfGlobalB]) {
      stash(m, this.prisma.order);
    }
    const { m = destructDefaultGlobal } = body;
    stash(m, this.prisma.order);
    stashWithDefault(this.prisma.order);
    stash({ target: this.objBox }, this.prisma.order);
    stash([this.arrBox], this.prisma.order);
    stash((ns.nsAssignGlobalA ??= ns.nsAssignGlobalB), this.prisma.order);
    stash(ns['nsCastGlobal' as const], this.prisma.order);
  }

  // R1 Finding 3 & R2 Finding 7: clean route using `this.prisma`, `modulePrisma`,
  // and `ns.modulePrisma` must remain completely precise with zero havoc!
  @Post(':id/clean-pay')
  async cleanPay(@Param('id') id: string) {
    const order = await this.prisma.order.findUnique({ where: { id } });
    if (!order || order.status !== OrderStatus.PENDING) {
      return null;
    }
    return modulePrisma.order.update({
      where: { id },
      data: { status: OrderStatus.PAID },
    });
  }

  // R1 Finding 5b & R2 Finding 6: inlined helper mutating parameter `req`
  // (observed via `req`, pre-read `sub = req.sub`, and closure-captured `req`).
  @Post(':id/inlined-helper')
  async viaInlinedHelper(
    @Param('id') id: string,
    @Query('flag') flag: boolean,
    @Body() req: Record<string, any>,
  ) {
    const sub = req.sub;
    stashHelper(flag, req, {}, this.prisma.order);
    const order = await this.prisma.order.findUnique({ where: { id } });
    if (!order || order.status !== OrderStatus.PENDING) return;
    await req.hiddenDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: helper-req
    await sub.hiddenDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: helper-sub
  }

  @Post(':id/inlined-closure-helper')
  async viaClosureHelper(@Param('id') id: string, @Body() req: Record<string, any>) {
    const mutate = makeMutator(req);
    const out = mutate(this.prisma.order);
    await out.hiddenDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: helper-closure
  }

  @Post(':id/read-instance-a')
  async readInstanceA(@Param('id') id: string) {
    await this.boxA.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: inst-a
  }

  @Post(':id/read-instance-b')
  async readInstanceB(@Param('id') id: string) {
    await this.boxB.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: inst-b
  }

  @Post(':id/read-class-a')
  async readClassA(@Param('id') id: string) {
    await StaticBoxA.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cls-a
  }

  @Post(':id/read-class-b')
  async readClassB(@Param('id') id: string) {
    await StaticBoxB.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cls-b
  }

  @Post(':id/read-mut')
  async readMut(@Param('id') id: string) {
    await mutGlobalA.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: mut-a
    await mutGlobalB.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: mut-b
    await mutMergedUnknownGlobal.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: mut-unk
    await mutSetUnknownGlobal.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: mut-set-unk
  }

  @Post(':id/read-global-map-a')
  async readGlobalMapA(@Param('id') id: string) {
    await globalMapA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: gmap-a
  }

  @Post(':id/read-global-map-b')
  async readGlobalMapB(@Param('id') id: string) {
    await globalMapB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: gmap-b
  }

  @Post(':id/read-logicals')
  async readLogicals(@Param('id') id: string) {
    await coalesceA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: coal-a
    await coalesceB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: coal-b
    await orA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: or-a
    await orB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: or-b
    await andB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: and-b
    await seqB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: seq-b
    await castGlobal.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cast-g
  }

  @Post(':id/read-field-a')
  async readFieldA(@Param('id') id: string) {
    await this.fieldMapA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: field-a
  }

  @Post(':id/read-field-b')
  async readFieldB(@Param('id') id: string) {
    await this.fieldMapB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: field-b
  }

  @Post(':id/read-aliased')
  async readAliased(@Param('id') id: string) {
    await aliasGlobalA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: alias-ga
    await aliasGlobalB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: alias-gb
    await this.aliasFieldA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: alias-fa
    await this.aliasFieldB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: alias-fb
    await reassignedGlobalA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: reas-a
    await reassignedGlobalB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: reas-b
    await reassignedReachGlobal.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: reas-reach
    await spreadObjGlobal.nested.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: spread-obj
    await mixedGlobal.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: mixed-g
    await spreadGlobalA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: spread-a
    await spreadGlobalB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: spread-b
    await spreadVarA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: spread-va
    await spreadVarB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: spread-vb
    await spreadCondA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: spread-ca
    await spreadCondB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: spread-cb
    await this.closureSecretMap.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: closure-map
    await forOfGlobalA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: forof-a
    await forOfGlobalB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: forof-b
    await destructDefaultGlobal.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: dest-def
    await paramDefaultGlobal.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: param-def
    // Read via NAMED imports (not `ns.*`) so R2 Finding 9.1 cannot pass vacuously via `ns` taint!
    await nsAssignGlobalA.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: ns-a
    await nsAssignGlobalB.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: ns-b
    await nsCastGlobal.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: ns-cast
  }
}

// Separate controller injecting MixedBox / SelfBox / ObjBox / ArrBox / OptionalHolder / NestedHolder
// to prove class-level field taint across controllers.
@Controller('other')
export class OtherController {
  constructor(
    private readonly mixed: MixedBox,
    private readonly selfBox: SelfBox,
    private readonly objBox: ObjBox,
    private readonly arrBox: ArrBox,
    private readonly optHolder: OptionalHolder,
    private readonly nestedHolder: NestedHolder,
  ) {}

  @Post(':id/read-cross-controller')
  async readCrossController(@Param('id') id: string) {
    await this.mixed.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cross-mixed
    await this.selfBox.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cross-self
    await this.objBox.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cross-obj
    await this.arrBox.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cross-arr
    await this.optHolder.map.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cross-opt
    await this.nestedHolder.inner.map.get('k').update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: cross-nested
  }
}

@Controller('health')
export class HealthController {
  @Get('dependencies')
  async getDependencies(@Res() reply: FastifyReply) {
    const report = await checkDependencies();
    reply.status(report.status === 'ok' ? 200 : 503).send(report.status);
  }
}
"#;
    fs::write(root.join("src/orders.controller.ts"), controller_src).expect("orders.controller");

    let ir = anabasis::extract(root).expect("extract");

    let expected_lines = [
        ("OrdersController.viaInlinedHelper", "// line: helper-req"),
        ("OrdersController.viaInlinedHelper", "// line: helper-sub"),
        (
            "OrdersController.viaClosureHelper",
            "// line: helper-closure",
        ),
        ("OrdersController.readInstanceA", "// line: inst-a"),
        ("OrdersController.readInstanceB", "// line: inst-b"),
        ("OrdersController.readClassA", "// line: cls-a"),
        ("OrdersController.readClassB", "// line: cls-b"),
        ("OrdersController.readMut", "// line: mut-a"),
        ("OrdersController.readMut", "// line: mut-b"),
        ("OrdersController.readMut", "// line: mut-unk"),
        ("OrdersController.readMut", "// line: mut-set-unk"),
        ("OrdersController.readGlobalMapA", "// line: gmap-a"),
        ("OrdersController.readGlobalMapB", "// line: gmap-b"),
        ("OrdersController.readLogicals", "// line: coal-a"),
        ("OrdersController.readLogicals", "// line: coal-b"),
        ("OrdersController.readLogicals", "// line: or-a"),
        ("OrdersController.readLogicals", "// line: or-b"),
        ("OrdersController.readLogicals", "// line: and-b"),
        ("OrdersController.readLogicals", "// line: seq-b"),
        ("OrdersController.readLogicals", "// line: cast-g"),
        ("OrdersController.readFieldA", "// line: field-a"),
        ("OrdersController.readFieldB", "// line: field-b"),
        ("OrdersController.readAliased", "// line: alias-ga"),
        ("OrdersController.readAliased", "// line: alias-gb"),
        ("OrdersController.readAliased", "// line: alias-fa"),
        ("OrdersController.readAliased", "// line: alias-fb"),
        ("OrdersController.readAliased", "// line: reas-a"),
        ("OrdersController.readAliased", "// line: reas-b"),
        ("OrdersController.readAliased", "// line: reas-reach"),
        ("OrdersController.readAliased", "// line: spread-obj"),
        ("OrdersController.readAliased", "// line: mixed-g"),
        ("OrdersController.readAliased", "// line: spread-a"),
        ("OrdersController.readAliased", "// line: spread-b"),
        ("OrdersController.readAliased", "// line: spread-va"),
        ("OrdersController.readAliased", "// line: spread-vb"),
        ("OrdersController.readAliased", "// line: spread-ca"),
        ("OrdersController.readAliased", "// line: spread-cb"),
        ("OrdersController.readAliased", "// line: closure-map"),
        ("OrdersController.readAliased", "// line: forof-a"),
        ("OrdersController.readAliased", "// line: forof-b"),
        ("OrdersController.readAliased", "// line: dest-def"),
        ("OrdersController.readAliased", "// line: param-def"),
        ("OrdersController.readAliased", "// line: ns-a"),
        ("OrdersController.readAliased", "// line: ns-b"),
        ("OrdersController.readAliased", "// line: ns-cast"),
        (
            "OtherController.readCrossController",
            "// line: cross-mixed",
        ),
        ("OtherController.readCrossController", "// line: cross-self"),
        ("OtherController.readCrossController", "// line: cross-obj"),
        ("OtherController.readCrossController", "// line: cross-arr"),
        ("OtherController.readCrossController", "// line: cross-opt"),
        (
            "OtherController.readCrossController",
            "// line: cross-nested",
        ),
    ];

    for (proc_name, marker) in expected_lines {
        let want = line_of(controller_src, marker);
        let lines = process_havoc_lines(&ir, proc_name);
        assert!(
            lines.contains(&want),
            "{proc_name} must emit havoc at `{marker}` (line {want}), got lines: {lines:?}"
        );
    }

    // R1 Finding 3 & R2 Finding 7: `this.prisma`, `modulePrisma`, and `ns.modulePrisma` stay uncorrupted!
    let clean_pay_ops = process_ops(&ir, "OrdersController.cleanPay");
    assert!(
        clean_pay_ops.iter().any(|o| o == "read")
            && clean_pay_ops.iter().any(|o| o == "if")
            && clean_pay_ops.iter().any(|o| o == "write:Order:PAID")
            && !clean_pay_ops.iter().any(|o| o.starts_with("havoc:")),
        "OrdersController.cleanPay must remain precise with zero havoc, got: {clean_pay_ops:?}"
    );

    // None of the targeted stashes above should flip `shared_db.any_prop`.
    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must remain completely clean, got: {health_ops:?}"
    );
}

#[test]
fn explicit_property_mutating_builtins_still_taint_conditional_targets_soundly() {
    let dir = common::TempDir::new("issue-209-builtins-sound");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    let controller_src = r#"
import { Body, Controller, Get, Injectable, Param, Post, Query, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { getExternalObj } from 'external-obj';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

export function helperFn() {}

@Injectable()
export class SpreadBoxA {
  secret: any = null;
}

@Injectable()
export class SpreadBoxB {
  secret: any = null;
}

const unknownA: Record<string, any> = getExternalObj();
const unknownB: Record<string, any> = getExternalObj();
const mutAssignB: Record<string, any> = getExternalObj();
const spreadAssignA: Record<string, any> = getExternalObj();
const defA: Record<string, any> = getExternalObj();
const defB: Record<string, any> = getExternalObj();
const refTarget: Record<string, any> = getExternalObj();
const refRecvA: Record<string, any> = getExternalObj();
const refRecvB: Record<string, any> = getExternalObj();

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('assign')
  assignCond(@Query('flag') flag: boolean) {
    Object.assign(flag ? unknownA : unknownB, { d: this.prisma.order });
    // R1 Finding 1b: Value::Mutable merged with Value::Unknown in Object.assign
    const localMut: Record<string, any> = {};
    Object.assign(flag ? localMut : mutAssignB, { mutKey: this.prisma.order });
    // R1 Finding 6e: spread target in Object.assign + 4th receiver arg in Reflect.set
    Object.assign(...[spreadAssignA], { spreadKey: this.prisma.order });
    // R2 Finding 4: Value::Func target in Object.assign
    Object.assign(helperFn, { fnKey: this.prisma.order });
    Object.defineProperty(flag ? defA : defB, 'defKey', { value: this.prisma.order });
    Reflect.set(...[refTarget, 'refKey'], this.prisma.order, flag ? refRecvA : refRecvB);
  }

  @Post(':id/read-assign')
  async readAssign(@Param('id') id: string, @Body() ext: Record<string, any>) {
    await unknownA.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: assign-a
    await unknownB.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: assign-b
    await ext.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: assign-ext
    // Read via BOTH the global binding (any prop) and an opaque alias (`ext.mutKey`).
    await mutAssignB.anyProp.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: mut-assign-b
    await ext.mutKey.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: mut-assign-ext
    await spreadAssignA.anyProp.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: spread-assign-a
    await (helperFn as any).fnKey.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: helper-fn
    await defA.defKey.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: def-a
    await defB.defKey.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: def-b
    await refRecvA.anyProp.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: ref-recv-a
    await refRecvB.anyProp.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: ref-recv-b
  }
}

@Controller('health')
export class HealthController {
  @Get('dependencies')
  async getDependencies(@Res() reply: FastifyReply) {
    const report = await checkDependencies();
    reply.status(report.status === 'ok' ? 200 : 503).send(report.status);
  }
}
"#;
    fs::write(root.join("src/orders.controller.ts"), controller_src).expect("orders.controller");

    let ir = anabasis::extract(root).expect("extract");

    for marker in [
        "// line: assign-a",
        "// line: assign-b",
        "// line: assign-ext",
        "// line: mut-assign-b",
        "// line: mut-assign-ext",
        "// line: spread-assign-a",
        "// line: helper-fn",
        "// line: def-a",
        "// line: def-b",
        "// line: ref-recv-a",
        "// line: ref-recv-b",
    ] {
        let want = line_of(controller_src, marker);
        let lines = process_havoc_lines(&ir, "OrdersController.readAssign");
        assert!(
            lines.contains(&want),
            "OrdersController.readAssign must emit havoc at `{marker}` (line {want}), got lines: {lines:?}"
        );
    }

    // Named-key built-in writes must not flip `any_prop`.
    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must remain clean for named-key Object.assign/defineProperty/Reflect.set, got: {health_ops:?}"
    );
}

#[test]
fn builtin_conditional_spread_tuple_taints_both_globals_and_instances_soundly() {
    // R2 Finding 5: `Object.assign(...(flag ? [a, { d }] : [b, { d }]))` must
    // descend into conditional tuple ArrayExpressions for both globals and
    // class instances.
    let dir = common::TempDir::new("issue-209-r2-builtin-cond-spread");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    let controller_src = r#"
import { Controller, Injectable, Param, Post, Query } from '@nestjs/common';
import { getExternalObj } from 'external-obj';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class TupleBoxA {
  secret: any = null;
}

@Injectable()
export class TupleBoxB {
  secret: any = null;
}

const tupleGlobalA: Record<string, any> = getExternalObj();
const tupleGlobalB: Record<string, any> = getExternalObj();

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly boxA: TupleBoxA,
    private readonly boxB: TupleBoxB,
  ) {}

  @Post('assign-tuples')
  assignTuples(@Query('flag') flag: boolean) {
    Object.assign(
      ...(flag
        ? ([tupleGlobalA, { d: this.prisma.order }] as const)
        : ([tupleGlobalB, { d: this.prisma.order }] as const)),
    );
    Object.assign(
      ...(flag
        ? ([this.boxA, { secret: this.prisma.order }] as const)
        : ([this.boxB, { secret: this.prisma.order }] as const)),
    );
  }

  @Post(':id/read')
  async read(@Param('id') id: string) {
    await tupleGlobalA.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: tg-a
    await tupleGlobalB.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: tg-b
    await this.boxA.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: tb-a
    await this.boxB.secret.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: tb-b
  }
}
"#;
    fs::write(root.join("src/orders.controller.ts"), controller_src).expect("orders.controller");

    let ir = anabasis::extract(root).expect("extract");
    for marker in [
        "// line: tg-a",
        "// line: tg-b",
        "// line: tb-a",
        "// line: tb-b",
    ] {
        let want = line_of(controller_src, marker);
        let lines = process_havoc_lines(&ir, "OrdersController.read");
        assert!(
            lines.contains(&want),
            "OrdersController.read must emit havoc at `{marker}` (line {want}), got lines: {lines:?}"
        );
    }
}

/// Helper running a single isolated detached-summary soundness scenario in its
/// own `TempDir` / `anabasis::extract` call so global `shared_db.any_prop`
/// from one route can NEVER mask a failure in another (R2 Finding 9.2).
fn assert_isolated_detached_soundness(
    label: &str,
    hook_body: &str,
    route_body: &str,
    read_marker: &str,
) {
    let dir = common::TempDir::new(&format!("issue-209-detached-{label}"));
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    let hooks_src = format!(
        r#"
import {{ Injectable }} from '@nestjs/common';
import {{ lodash }} from 'external-lodash';
import {{ externalRegistry }} from 'external-registry';
import {{ PrismaService }} from './prisma.service.js';

const assignAlias = Object.assign;

@Injectable()
export class HooksService {{
  constructor(private readonly prisma: PrismaService) {{}}

  async runHook(id: string, box: Record<string, any>, flag: boolean) {{
    await this.prisma.auditLog.create({{ data: {{ orderId: id, detail: '{label}' }} }});
    void flag;
    void assignAlias;
    void lodash;
    void externalRegistry;
{hook_body}
  }}
}}
"#
    );
    fs::write(root.join("src/hooks.service.ts"), hooks_src).expect("hooks.service");

    let controller_src = format!(
        r#"
import {{ Body, Controller, Param, Post, Query }} from '@nestjs/common';
import {{ externalRegistry }} from 'external-registry';
import {{ OrderStatus }} from './generated/prisma/enums.js';
import {{ HooksService }} from './hooks.service.js';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly hooks: HooksService) {{}}

  @Post(':id/run')
  async run(
    @Param('id') id: string,
    @Body() req: Record<string, any>,
    @Query('flag') flag: boolean,
  ) {{
    void externalRegistry;
{route_body}
  }}
}}
"#
    );
    fs::write(root.join("src/orders.controller.ts"), &controller_src).expect("orders.controller");

    let ir = anabasis::extract(root).expect("extract");
    let want = line_of(&controller_src, read_marker);
    let lines = process_havoc_lines(&ir, "OrdersController.run");
    assert!(
        lines.contains(&want),
        "[{label}] OrdersController.run must emit havoc at `{read_marker}` (line {want}), got lines: {lines:?}"
    );
}

#[test]
fn detached_summary_unknown_call_and_escaped_mutable_scenarios_stay_sound_in_isolation() {
    // 1. Escaped mutable attached to caller arg (`summary_arg_containers`)
    assert_isolated_detached_soundness(
        "arg-mutable-merge",
        r#"
    const local: Record<string, any> = {};
    lodash.merge(box, { sub: local });
    lodash.merge(local, { hiddenDb: this.prisma.order });
"#,
        r#"
    void this.hooks.runHook(id, req, flag);
    await req.sub.hiddenDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read
"#,
        "// line: read",
    );

    // 2. R2 Finding 1: escaped local array registered externally (`summary_escaped_mutables`) + `.push`
    assert_isolated_detached_soundness(
        "escaped-arr-push",
        r#"
    const arr: any[] = [];
    externalRegistry.register(arr);
    arr.push(this.prisma.order);
"#,
        r#"
    void this.hooks.runHook(id, req, flag);
    const leaked = externalRegistry.get();
    await leaked[0].update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read
"#,
        "// line: read",
    );

    // 3. R2 Finding 1: escaped local object registered externally + `lodash.merge`
    assert_isolated_detached_soundness(
        "escaped-local-merge",
        r#"
    const local: Record<string, any> = {};
    externalRegistry.register(local);
    lodash.merge(local, { hiddenDb: this.prisma.order });
"#,
        r#"
    void this.hooks.runHook(id, req, flag);
    const leaked = externalRegistry.get();
    await leaked.hiddenDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read
"#,
        "// line: read",
    );

    // 4. R2 Finding 2: `Reaching` target passed via local alias `const alias = box`
    assert_isolated_detached_soundness(
        "reaching-alias",
        r#"
    box.firstDb = this.prisma.order;
    const alias = box;
    assignAlias(alias, { secondDb: this.prisma.order });
"#,
        r#"
    void this.hooks.runHook(id, req, flag);
    await req.secondDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read
"#,
        "// line: read",
    );

    // 5. R2 Finding 2: `Reaching` target with spread args (`has_spread => arg_expr is None`)
    assert_isolated_detached_soundness(
        "reaching-spread",
        r#"
    box.firstDb = this.prisma.order;
    assignAlias(box, ...[{ secondDb: this.prisma.order }]);
"#,
        r#"
    void this.hooks.runHook(id, req, flag);
    await req.secondDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read
"#,
        "// line: read",
    );

    // 6. R2 Finding 2: `Reaching` target inside conditional `flag ? box : null`
    assert_isolated_detached_soundness(
        "reaching-cond",
        r#"
    box.firstDb = this.prisma.order;
    assignAlias(flag ? box : null, { secondDb: this.prisma.order });
"#,
        r#"
    void this.hooks.runHook(id, req, flag);
    await req.secondDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read
"#,
        "// line: read",
    );

    // 7. R2 Finding 2: `Reaching` target inside array `[box]`
    assert_isolated_detached_soundness(
        "reaching-array",
        r#"
    box.firstDb = this.prisma.order;
    assignAlias([box], { secondDb: this.prisma.order });
"#,
        r#"
    void this.hooks.runHook(id, req, flag);
    await req.secondDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read
"#,
        "// line: read",
    );

    // 8. R1 Finding 5a: direct `SummaryArg` mutated by unknown call
    assert_isolated_detached_soundness(
        "direct-summary-arg",
        r#"
    lodash.merge(box, { directDb: this.prisma.order });
"#,
        r#"
    void this.hooks.runHook(id, req, flag);
    await req.directDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read
"#,
        "// line: read",
    );
}

#[test]
fn local_new_instance_merged_with_mutable_taints_class_fields_soundly() {
    let dir = common::TempDir::new("issue-209-local-new-instance-sound");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    let controller_src = r#"
import { Controller, Get, Param, Post, Query, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { stash } from 'external-stash';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

class WrappedBox {
  hidden: unknown = null;
}

class OuterHolder {
  constructor(public readonly box: WrappedBox) {}
}

let sharedBox: EscapedBox | undefined;

class EscapedBox {
  hidden: unknown = null;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/wrapped-local-new')
  async wrappedLocalNew(@Param('id') id: string, @Query('flag') flag: boolean) {
    const b = new WrappedBox();
    const wrapper = { inner: b };
    const arr = [b];
    const readHidden = () => (b as any).hidden;
    const outer = new OuterHolder(b);
    const localObj: Record<string, unknown> = {};
    localObj.k = id;
    const merged = flag ? b : localObj;
    stash(merged, this.prisma.order);
    await (wrapper.inner as any).hidden.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: wrapped-obj
    await (arr[0] as any).hidden.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: wrapped-arr
    await readHidden().update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: wrapped-closure
    await (outer.box as any).hidden.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: wrapped-outer
  }

  @Post(':id/global-escape-write')
  async globalEscapeWrite(@Param('id') id: string, @Query('flag') flag: boolean) {
    const b = new EscapedBox();
    sharedBox = b;
    const localObj: Record<string, unknown> = {};
    localObj.k = id;
    const merged = flag ? b : localObj;
    stash(merged, this.prisma.order);
  }

  @Post(':id/global-escape-read')
  async globalEscapeRead(@Param('id') id: string) {
    await (sharedBox as any)?.hidden?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: global-escape-read
  }
}

@Controller('health')
export class HealthController {
  @Get('dependencies')
  async getDependencies(@Res() reply: FastifyReply) {
    const report = await checkDependencies();
    reply.status(report.status === 'ok' ? 200 : 503).send(report.status);
  }
}
"#;
    fs::write(root.join("src/orders.controller.ts"), controller_src).expect("orders.controller");

    let ir = anabasis::extract(root).expect("extract");

    let expected_lines = [
        ("OrdersController.wrappedLocalNew", "// line: wrapped-obj"),
        ("OrdersController.wrappedLocalNew", "// line: wrapped-arr"),
        (
            "OrdersController.wrappedLocalNew",
            "// line: wrapped-closure",
        ),
        ("OrdersController.wrappedLocalNew", "// line: wrapped-outer"),
        (
            "OrdersController.globalEscapeRead",
            "// line: global-escape-read",
        ),
    ];

    for (proc_name, marker) in expected_lines {
        let want = line_of(controller_src, marker);
        let lines = process_havoc_lines(&ir, proc_name);
        assert!(
            lines.contains(&want),
            "{proc_name} must emit havoc at `{marker}` (line {want}), got lines: {lines:?}"
        );
    }

    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must remain completely clean, got: {health_ops:?}"
    );
}
