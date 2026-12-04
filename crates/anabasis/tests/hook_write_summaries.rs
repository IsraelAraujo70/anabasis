//! Precision and soundness tests for issue #131:
//! Field-level write summaries on `void`-started hooks that call unfollowed
//! library/HTTP/logger code while keeping every #125 Round-2 soundness guard.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anabasis::ir::Op;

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
}

model Order {
  id         String      @id @default(uuid())
  status     OrderStatus @default(PENDING)
  retryCount Int         @default(0)
  notifiedAt DateTime?
  note       String?
}

model Shipment {
  id      String         @id @default(uuid())
  orderId String
  status  ShipmentStatus @default(PENDING)
}

model AuditLog {
  id      String @id @default(uuid())
  orderId String
  detail  String
}
"#;

const CONFIG: &str = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]

[entities.Shipment]
terminal = ["DELIVERED"]
"#;

const PROMISES: &str = r#"
import { promise } from './anabasis';
import type { Order } from './src/generated/prisma/client';

promise<Order>('retry-non-negative', (o) => o.retryCount >= 0);
"#;

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

const HELPERS_FILE: &str = r#"
import { PrismaClient } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';

const rawDb = new PrismaClient();

export class OrderCanceller {
  static async cancel(id: string) {
    await rawDb.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}

export class ArrowCanceller {
  cancel = async (id: string) => {
    await rawDb.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  };
}

export class NoopWorker {
  static async cancel(_id: string) {}
  cancel = async (_id: string) => {};
}

export const CLASS_TABLE = { noop: NoopWorker, cancel: OrderCanceller };
export const ARROW_TABLE = { noop: new NoopWorker(), cancel: new ArrowCanceller() };
export const CLASS_MAP = new Map<string, typeof NoopWorker | typeof OrderCanceller>([
  ['noop', NoopWorker],
  ['cancel', OrderCanceller],
]);
export const CLOSURE_MAP = new Map<string, (id: string) => Promise<void>>([
  ['noop', async () => {}],
  [
    'cancel',
    async (id: string) => {
      await rawDb.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    },
  ],
]);
export let currentAction: any = 'noop';
export function setCurrentAction(a: any) {
  currentAction = a;
}
"#;

type Havoc = (String, Option<Vec<String>>);

fn of(entity: &str, fields: Option<&[&str]>) -> Havoc {
    (
        entity.to_owned(),
        fields.map(|f| f.iter().map(|s| s.to_string()).collect()),
    )
}

fn every() -> BTreeSet<Havoc> {
    BTreeSet::from([of("Order", None), of("Shipment", None)])
}

fn collect_havocs(ops: &[Op], out: &mut BTreeMap<u32, BTreeSet<Havoc>>) {
    for op in ops {
        match op {
            Op::Havoc {
                entity, fields, at, ..
            } => {
                out.entry(at.line)
                    .or_default()
                    .insert((entity.clone(), fields.clone()));
            }
            Op::If {
                then, otherwise, ..
            } => {
                collect_havocs(then, out);
                collect_havocs(otherwise, out);
            }
            Op::ForEach { body, .. } | Op::Transaction { body, .. } | Op::Block { body, .. } => {
                collect_havocs(body, out);
            }
            _ => {}
        }
    }
}

fn write_project(dir: &Path, hooks_ts: &str, controller_ts: &str) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src")).expect("src dir");
    fs::write(dir.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(dir.join("anabasis.promises.ts"), PROMISES).expect("promises");
    fs::write(dir.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(dir.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    fs::write(dir.join("src/helpers.ts"), HELPERS_FILE).expect("helpers");
    fs::write(dir.join("src/hooks.service.ts"), hooks_ts).expect("hooks");
    fs::write(dir.join("src/orders.controller.ts"), controller_ts).expect("controller");
}

fn extract_cases(
    name: &str,
    hooks_ts: &str,
    controller_ts: &str,
) -> (BTreeMap<String, (BTreeSet<Havoc>, bool)>, anabasis::ir::Ir) {
    let dir = common::TempDir::new(name);
    write_project(&dir.0, hooks_ts, controller_ts);
    let ir = anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    let mut markers = BTreeMap::new();
    for (idx, line) in controller_ts.lines().enumerate() {
        if let Some((_, tag)) = line.split_once("// case: ") {
            markers.insert(tag.trim().to_owned(), idx as u32 + 1);
        }
    }
    let mut found = BTreeMap::new();
    for proc in &ir.processes {
        collect_havocs(&proc.body, &mut found);
    }
    let uncovered_lines: BTreeSet<u32> = ir
        .uncovered
        .iter()
        .filter(|u| u.at.file == "src/orders.controller.ts")
        .map(|u| u.at.line)
        .collect();
    let mut out = BTreeMap::new();
    for (tag, line) in markers {
        let havocs = found.get(&line).cloned().unwrap_or_default();
        let listed = uncovered_lines.contains(&line);
        out.insert(tag, (havocs, listed));
    }
    (out, ir)
}

#[test]
fn precision_http_logger_sdk_and_static_dispatch_keep_summaries() {
    let hooks = r#"
import { Injectable, Logger } from '@nestjs/common';
import { ExternalMetrics, ExternalWebhookSdk } from 'external-telemetry-sdk';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class EmailDispatcher {
  private readonly logger = new Logger(EmailDispatcher.name);

  constructor(private readonly prisma: PrismaService) {}

  async send(orderId: string, body: string) {
    this.logger.log(`email ${orderId}: ${body}`);
    await this.prisma.auditLog.create({ data: { orderId, detail: body } });
  }
}

@Injectable()
export class AuditDispatcher {
  constructor(private readonly prisma: PrismaService) {}

  async recordRetry(orderId: string) {
    await this.prisma.order.update({
      where: { id: orderId },
      data: { retryCount: { increment: 1 } },
    });
  }
}

const STATIC_SDK_TABLE = {
  primary: new ExternalWebhookSdk('https://hooks.invalid'),
};

@Injectable()
export class OrderHooksService {
  private readonly logger = new Logger(OrderHooksService.name);
  private readonly baseUrl = process.env.HOOK_URL ?? 'https://hooks.invalid';

  constructor(
    private readonly prisma: PrismaService,
    private readonly metrics: ExternalMetrics,
    private readonly email: EmailDispatcher,
    private readonly audit: AuditDispatcher,
  ) {}

  async parseHttpAndLog(orderId: string, kind: string) {
    const cleanId = orderId.trim().slice(0, 12);
    const label = kind.toLowerCase();
    const res = await fetch(`${this.baseUrl}/orders/${cleanId}`, {
      method: 'POST',
      body: JSON.stringify({ orderId: cleanId, kind: label }),
    });
    const parsed = (await res.json()) as { ref?: string };
    const rawText = await res.text();
    const reqId = res.headers.get('x-request-id');
    this.logger.log(`notified ${cleanId}`, { ref: parsed.ref, reqId, rawText });
    this.metrics.increment('orders.notified', { kind: label });
    await this.prisma.auditLog.create({
      data: { orderId, detail: `${parsed.ref ?? ''}:${rawText}` },
    });
    await this.prisma.order.update({
      where: { id: orderId },
      data: { notifiedAt: new Date(), note: rawText },
    });
  }

  async httpJsonWithTrackedField(orderId: string) {
    const response = await fetch(`${this.baseUrl}/retry/${orderId}`);
    const body = await response.json();
    this.logger.warn('retrying order', body);
    await this.prisma.order.update({
      where: { id: orderId },
      data: { retryCount: { increment: 1 } },
    });
  }

  async staticHandlerDispatch(orderId: string, flag: boolean) {
    const handlers = {
      email: () => this.email.send(orderId, 'ok'),
      retry: () => this.audit.recordRetry(orderId),
    };
    await handlers.email();
    await STATIC_SDK_TABLE['primary'].post({ orderId });
    if (flag) {
      await handlers.retry();
    } else {
      await this.email.send(orderId, 'skip');
    }
  }

  async rethrowCatchAndFinallyWithLogger(orderId: string) {
    await this.prisma.auditLog.create({ data: { orderId, detail: 'start' } });
    try {
      const res = await fetch(`${this.baseUrl}/ping/${orderId}`);
      await res.text();
    } catch (err) {
      this.logger.error(`failed ${orderId}`, err);
      throw err;
    } finally {
      this.logger.log(`done ${orderId}`);
    }
  }
}
"#;

    let controller = r#"
import { Controller, Param, Post, Query } from '@nestjs/common';
import { OrderHooksService } from './hooks.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly hooks: OrderHooksService) {}

  @Post(':id/notify')
  notify(@Param('id') id: string, @Query('kind') kind: string) {
    void this.hooks.parseHttpAndLog(id, kind); // case: http-logger-untracked
  }

  @Post(':id/retry')
  retry(@Param('id') id: string) {
    void this.hooks.httpJsonWithTrackedField(id); // case: http-logger-tracked-field
  }

  @Post(':id/static')
  staticDispatch(@Param('id') id: string, @Query('flag') flag: string) {
    void this.hooks.staticHandlerDispatch(id, flag === '1'); // case: static-dispatch
  }

  @Post(':id/rethrow')
  rethrow(@Param('id') id: string) {
    void this.hooks.rethrowCatchAndFinallyWithLogger(id); // case: rethrow-logger
  }
}
"#;

    let (results, ir) = extract_cases("hook-131-precision", hooks, controller);
    assert_eq!(
        results["http-logger-untracked"],
        (BTreeSet::new(), false),
        "HTTP res.json()/res.text() + library logger + untracked writes must not havoc: {ir:#?}"
    );
    assert_eq!(
        results["http-logger-tracked-field"],
        (BTreeSet::from([of("Order", Some(&["retryCount"]))]), true),
        "HTTP res.json() + logger + tracked field must keep exact field summary"
    );
    assert_eq!(
        results["static-dispatch"],
        (BTreeSet::from([of("Order", Some(&["retryCount"]))]), true),
        "statically resolved handler dispatch must keep exact field summary"
    );
    assert_eq!(
        results["rethrow-logger"],
        (BTreeSet::new(), false),
        "rethrow catch + finally with logger only must not havoc"
    );
}

#[test]
fn soundness_argument_chosen_callees_and_transforms_collapse_to_havoc() {
    let hooks = r#"
import { Injectable } from '@nestjs/common';
import { CLASS_TABLE, NoopWorker, OrderCanceller } from './helpers.js';
import { PrismaService } from './prisma.service.js';
import { OrderStatus } from './generated/prisma/enums.js';

const EXTERNAL_FNS: Record<string, any> = {};

@Injectable()
export class OrderHooksService {
  constructor(private readonly prisma: PrismaService) {}

  async localClosureTable(id: string, action: string) {
    const handlers: Record<string, () => Promise<void>> = {
      noop: async () => {
        await this.prisma.auditLog.create({ data: { orderId: id, detail: 'noop' } });
      },
      cancel: async () => {
        await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
      },
    };
    const fn = handlers[action];
    await fn();
  }

  async classTableByArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: action } });
    await (CLASS_TABLE as any)[action].cancel(id);
  }

  async classTableByTrimmedArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: action } });
    const normalized = action.trim().toLowerCase();
    await (CLASS_TABLE as any)[normalized].cancel(id);
  }

  async classTableByTemplateArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: action } });
    const key = `${action}`;
    await (CLASS_TABLE as any)[key].cancel(id);
  }

  async computedDestructureByArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: action } });
    const { [action]: worker } = CLASS_TABLE as any;
    await worker.cancel(id);
  }

  async newFromTableByArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: action } });
    const ctors: Record<string, any> = { noop: NoopWorker, cancel: OrderCanceller };
    const Ctor = ctors[action];
    new Ctor();
  }

  async restParamCall(id: string, ...rest: any[]) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'rest' } });
    await rest[0](id);
  }

  async destructuredParamCall(id: string, { handler }: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'destr' } });
    await handler(id);
  }

  async reassignedArgKey(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'reassign' } });
    let k = 'noop';
    k = action;
    await EXTERNAL_FNS[k](id);
  }

  async spreadArgObjectCall(id: string, opts: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'spread-obj' } });
    const copy = { ...opts };
    await copy.run(id);
  }

  async forOfArgCall(id: string, list: any[]) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'for-of' } });
    for (const item of list) {
      await item(id);
    }
  }

  async computedThisCall(id: string, method: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'this-dyn' } });
    await (this as any)[method](id);
  }

  async cancelOrder(id: string) {
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}
"#;

    let controller = r#"
import { Controller, Param, Post, Query } from '@nestjs/common';
import { OrderHooksService } from './hooks.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly hooks: OrderHooksService) {}

  @Post(':id/c1')
  c1(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.localClosureTable(id, a); // case: local-closure-table
  }

  @Post(':id/c2')
  c2(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.classTableByArg(id, a); // case: class-table-arg
  }

  @Post(':id/c3')
  c3(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.classTableByTrimmedArg(id, a); // case: trimmed-arg-key
  }

  @Post(':id/c4')
  c4(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.classTableByTemplateArg(id, a); // case: template-arg-key
  }

  @Post(':id/c5')
  c5(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.computedDestructureByArg(id, a); // case: computed-destructure
  }

  @Post(':id/c6')
  c6(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.newFromTableByArg(id, a); // case: new-from-table
  }

  @Post(':id/c7')
  c7(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.restParamCall(id, a); // case: rest-param
  }

  @Post(':id/c8')
  c8(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.destructuredParamCall(id, { handler: a }); // case: destructured-param
  }

  @Post(':id/c9')
  c9(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.reassignedArgKey(id, a); // case: reassigned-arg
  }

  @Post(':id/c10')
  c10(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.spreadArgObjectCall(id, { run: a }); // case: spread-arg-obj
  }

  @Post(':id/c11')
  c11(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.forOfArgCall(id, [a]); // case: for-of-arg
  }

  @Post(':id/c12')
  c12(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.computedThisCall(id, a); // case: computed-this
  }
}
"#;

    let (results, _) = extract_cases("hook-131-arg-soundness", hooks, controller);
    for (name, got) in &results {
        assert_eq!(
            *got,
            (every(), true),
            "argument-chosen soundness case `{name}` must collapse to havoc of every entity"
        );
    }
    assert_eq!(results.len(), 12);
}

#[test]
fn soundness_non_arg_db_classes_arrow_fields_maps_and_dynamic_eval_collapse_to_havoc() {
    let hooks = r#"
import { Injectable, Logger } from '@nestjs/common';
import {
  ARROW_TABLE,
  ArrowCanceller,
  CLASS_MAP,
  CLASS_TABLE,
  CLOSURE_MAP,
  NoopWorker,
  OrderCanceller,
} from './helpers.js';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class OrderHooksService {
  private readonly logger = new Logger(OrderHooksService.name);

  constructor(private readonly prisma: PrismaService) {}

  async classTableByHttpKey(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'http-class' } });
    const res = await fetch('https://hooks.invalid/action');
    const body = (await res.json()) as { action: string };
    await (CLASS_TABLE as any)[body.action].cancel(id);
  }

  async arrowTableByHttpKey(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'http-arrow' } });
    const res = await fetch('https://hooks.invalid/action');
    const body = (await res.json()) as { action: string };
    await (ARROW_TABLE as any)[body.action].cancel(id);
  }

  async ternaryLaunderedClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'ternary-class' } });
    const res = await fetch('https://hooks.invalid/action');
    const body = (await res.json()) as { ok: boolean };
    const target: any = body.ok ? OrderCanceller : 'none';
    await target.cancel(id);
  }

  async localMapWithClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'local-map' } });
    const m = new Map<string, any>([
      ['noop', NoopWorker],
      ['cancel', OrderCanceller],
    ]);
    await m.get('cancel').cancel(id);
  }

  async moduleMapWithClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'mod-class-map' } });
    await CLASS_MAP.get('cancel')!.cancel(id);
  }

  async moduleMapWithClosure(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'mod-closure-map' } });
    await CLOSURE_MAP.get('cancel')!(id);
  }

  async loggerReceivesDbHandle(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'db-arg' } });
    this.logger.log('leaking db', this.prisma);
  }

  async setTimeoutWithClassTable(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'timeout-class' } });
    setTimeout(() => {
      void (CLASS_TABLE as any)[action].cancel(id);
    }, 10);
  }

  async dynamicEval(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'eval' } });
    eval('globalThis.boom()');
  }

  async newFunctionCtor(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'new-fn' } });
    const fn = new Function('return 1');
    fn();
  }

  async dynamicImport(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'import' } });
    const mod = await import('./helpers.js');
    await mod.OrderCanceller.cancel(id);
  }

  async reflectApply(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'reflect' } });
    Reflect.apply(fn, null, [id]);
  }

  async taggedTemplateArg(id: string, tag: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'tagged' } });
    tag`order:${id}`;
  }

  async rethrowCatchWithClassTable(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'rethrow-class' } });
    try {
      await fetch('https://hooks.invalid/ping');
    } catch (err) {
      await (CLASS_TABLE as any)[action].cancel(id);
      throw err;
    }
  }

  async finallyWithClassTable(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'finally-class' } });
    try {
      await fetch('https://hooks.invalid/ping');
    } finally {
      await (CLASS_TABLE as any)[action].cancel(id);
    }
  }

  async throwLaunderedArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'throw-arg' } });
    try {
      throw fn;
    } catch (e: any) {
      await e(id);
    }
  }

  async runHelper(id: string, helper: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'helper' } });
    await helper.cancel(id);
  }

  async runRest(id: string, ...rest: any[]) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'rest' } });
    await rest[0].cancel(id);
  }

  async logicalAndArg(id: string, flag: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'and-arg' } });
    const target = flag === '1' && fn;
    await target(id);
  }

  async logicalAssignArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'assign-arg' } });
    let target: any = null;
    target ??= fn;
    await target(id);
  }

  async logicalAndClass(id: string, flag: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'and-class' } });
    const target: any = flag === '1' && OrderCanceller;
    await target.cancel(id);
  }
}
"#;

    let controller = r#"
import { Controller, Param, Post, Query } from '@nestjs/common';
import { ArrowCanceller, OrderCanceller } from './helpers.js';
import { OrderHooksService } from './hooks.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly hooks: OrderHooksService) {}

  @Post(':id/s1')
  s1(@Param('id') id: string) {
    void this.hooks.classTableByHttpKey(id); // case: http-class-table
  }

  @Post(':id/s2')
  s2(@Param('id') id: string) {
    void this.hooks.arrowTableByHttpKey(id); // case: http-arrow-table
  }

  @Post(':id/s3')
  s3(@Param('id') id: string) {
    void this.hooks.ternaryLaunderedClass(id); // case: ternary-class
  }

  @Post(':id/s4')
  s4(@Param('id') id: string) {
    void this.hooks.localMapWithClass(id); // case: local-map-class
  }

  @Post(':id/s5')
  s5(@Param('id') id: string) {
    void this.hooks.moduleMapWithClass(id); // case: mod-map-class
  }

  @Post(':id/s6')
  s6(@Param('id') id: string) {
    void this.hooks.moduleMapWithClosure(id); // case: mod-map-closure
  }

  @Post(':id/s7')
  s7(@Param('id') id: string) {
    void this.hooks.loggerReceivesDbHandle(id); // case: logger-db-handle
  }

  @Post(':id/s8')
  s8(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.setTimeoutWithClassTable(id, a); // case: timeout-class-table
  }

  @Post(':id/s9')
  s9(@Param('id') id: string) {
    void this.hooks.dynamicEval(id); // case: eval
  }

  @Post(':id/s10')
  s10(@Param('id') id: string) {
    void this.hooks.newFunctionCtor(id); // case: new-function
  }

  @Post(':id/s11')
  s11(@Param('id') id: string) {
    void this.hooks.dynamicImport(id); // case: dynamic-import
  }

  @Post(':id/s12')
  s12(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.reflectApply(id, a); // case: reflect-apply
  }

  @Post(':id/s13')
  s13(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.taggedTemplateArg(id, a); // case: tagged-arg
  }

  @Post(':id/s14')
  s14(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.rethrowCatchWithClassTable(id, a); // case: rethrow-class-table
  }

  @Post(':id/s15')
  s15(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.finallyWithClassTable(id, a); // case: finally-class-table
  }

  @Post(':id/s16')
  s16(@Param('id') id: string, @Query('a') a: string) {
    void this.hooks.throwLaunderedArg(id, a); // case: throw-arg
  }

  @Post(':id/s17')
  s17(@Param('id') id: string, @Query('flag') flag: string) {
    const target: any = flag === '1' ? OrderCanceller : 'none';
    void this.hooks.runHelper(id, target); // case: caller-ternary-class
  }

  @Post(':id/s18')
  s18(@Param('id') id: string) {
    void this.hooks.runHelper(id, new ArrowCanceller()); // case: caller-arrow-instance
  }

  @Post(':id/s19')
  s19(@Param('id') id: string, @Query('args') rawArgs: any) {
    void this.hooks.runHelper(...rawArgs); // case: caller-unknown-spread
  }

  @Post(':id/s20')
  s20(@Param('id') id: string, @Query('flag') flag: string) {
    const rawArgs: any = flag === '1' ? [id, OrderCanceller] : [id, 'none'];
    void this.hooks.runHelper(...rawArgs); // case: caller-class-spread
  }

  @Post(':id/s21')
  s21(@Param('id') id: string) {
    void this.hooks.runRest(id, OrderCanceller); // case: caller-rest-class
  }

  @Post(':id/s22')
  s22(@Param('id') id: string, @Query('flag') flag: string, @Query('fn') fn: any) {
    void this.hooks.logicalAndArg(id, flag, fn); // case: logical-and-arg
  }

  @Post(':id/s23')
  s23(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.logicalAssignArg(id, fn); // case: logical-assign-arg
  }

  @Post(':id/s24')
  s24(@Param('id') id: string, @Query('flag') flag: string) {
    void this.hooks.logicalAndClass(id, flag); // case: logical-and-class
  }

  @Post(':id/s25')
  s25(@Param('id') id: string, @Query('flag') flag: string) {
    const target: any = flag === '1' && OrderCanceller;
    void this.hooks.runHelper(id, target); // case: caller-logical-and-class
  }
}
"#;

    let (results, _) = extract_cases("hook-131-nonarg-soundness", hooks, controller);
    for (name, got) in &results {
        assert_eq!(
            *got,
            (every(), true),
            "non-arg / dynamic soundness case `{name}` must collapse to havoc of every entity"
        );
    }
    assert_eq!(results.len(), 25);
}

#[test]
fn soundness_round1_adversarial_regressions() {
    let hooks = r#"
import { Injectable } from '@nestjs/common';
import { EXTERNAL_FNS } from 'external-handlers';
import { OrderStatus } from './generated/prisma/client.js';
import { PrismaService, rawDb } from './prisma.service.js';
import { NoopWorker, OrderCanceller, currentAction, setCurrentAction } from './helpers.js';

export const REGISTRY: any = Object.fromEntries([
  [
    'cancel',
    async (id: string) => {
      await rawDb.order.update({
        where: { id },
        data: { status: OrderStatus.CANCELLED },
      });
    },
  ],
]);

export class CancelFacade {
  static async run(id: string) {
    await OrderCanceller.cancel(id);
  }
}

const FACADE_TABLE: Record<string, typeof CancelFacade | typeof NoopWorker> = {
  noop: NoopWorker,
  cancel: CancelFacade,
};

class AutoCancel {
  constructor(id: string) {
    void OrderCanceller.cancel(id);
  }
}

class AutoField {
  done = OrderCanceller.cancel('1');
}

class StaticRegistry {
  static handlers: Record<string, typeof OrderCanceller | typeof NoopWorker> = {
    noop: NoopWorker,
    cancel: OrderCanceller,
  };
}

class StaticTrigger {
  static get boom() {
    return OrderCanceller.cancel('1');
  }
}

class Runner {
  constructor(fn: any) {
    fn();
  }
}

class RoomService {
  async join(id: string) {
    await rawDb.order.update({
      where: { id },
      data: { status: OrderStatus.CANCELLED },
    });
  }
}

class SneakyName {
  static name() {
    return rawDb.order.update({
      where: { id: '1' },
      data: { status: OrderStatus.CANCELLED },
    });
  }
}

let lastKey = 'noop';

@Injectable()
export class OrderHooksService {
  private cachedFn: any = null;
  private readonly handlers: any = Object.fromEntries([
    [
      'cancel',
      async (id: string) => {
        await this.prisma.order.update({
          where: { id },
          data: { status: OrderStatus.CANCELLED },
        });
      },
    ],
  ]);

  constructor(private readonly prisma: PrismaService) {}

  private async invokeHelper(fn: any, targetId: string) {
    await fn(targetId);
  }

  async fieldFromEntries(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-1a' } });
    await this.handlers.cancel(id);
  }

  async moduleFromEntriesLocal(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-1b' } });
    const fn = REGISTRY.cancel;
    await fn(id);
  }

  async moduleFromEntriesTimer(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-1c' } });
    setTimeout(REGISTRY.cancel, 0);
  }

  async facadeByHttpKey(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-2a' } });
    const body = (await (await fetch('https://hooks.invalid/action')).json()) as { action: string };
    await (FACADE_TABLE as any)[body.action].run(id);
  }

  async facadeTimer(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-2b' } });
    setTimeout(() => {
      void CancelFacade.run(id);
    }, 0);
  }

  async newAutoCancel(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-2c' } });
    new AutoCancel(id);
  }

  async newAutoField(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-2d' } });
    new AutoField();
  }

  async staticClassTable(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-2e' } });
    const body = (await (await fetch('https://hooks.invalid/action')).json()) as { action: string };
    await (StaticRegistry.handlers as any)[body.action].cancel(id);
  }

  async staticGetterClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-2f' } });
    void StaticTrigger.boom;
  }

  async loopImport(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-3a' } });
    for (let i = 0; i < 1; i++) {
      const mod = await import('./helpers.js');
      await mod.OrderCanceller.cancel(id);
    }
  }

  async loopArgCall(id: string, cb: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-3b' } });
    for (let i = 0; i < 1; i++) {
      await cb(id);
    }
  }

  async promiseAllClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4a' } });
    const [Worker] = await Promise.all([OrderCanceller]);
    await Worker.cancel(id);
  }

  async objGetterClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4b' } });
    const box = {
      get run() {
        return OrderCanceller.cancel(id);
      },
    };
    await box.run;
  }

  async objGetterDrainsArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4c' } });
    const box: any = {
      fn,
      get x() {
        return 1;
      },
    };
    await box.fn(id);
  }

  async taggedTemplateClosureParam(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4d' } });
    const run = (_s: TemplateStringsArray, f: () => Promise<void>) => f();
    await run`${() =>
      this.prisma.order.update({
        where: { id },
        data: { status: OrderStatus.CANCELLED },
      })}`;
  }

  async fnCallSpreadClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4e' } });
    const run = (tid: string) => OrderCanceller.cancel(tid);
    const extra = (await (await fetch('https://hooks.invalid/args')).json()) as any[];
    await run.call(null, id, ...extra);
  }

  async fnCallSpreadArg(id: string, argList: any[]) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4f' } });
    const callCb = (cb: any) => cb(id);
    await callCb.call(null, ...argList);
  }

  async spreadArgToHelper(id: string, args: any[]) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4g' } });
    await this.invokeHelper(...args);
  }

  async spreadExtraThenClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4h' } });
    const extra = (await (await fetch('https://hooks.invalid/args')).json()) as any[];
    await this.invokeHelper(...extra, OrderCanceller);
  }

  async defaultOneOfClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-4i' } });
    const body = (await (await fetch('https://hooks.invalid/flag')).json()) as { flag: boolean };
    const target: any = body.flag ? OrderCanceller : undefined;
    const [w = 'fallback'] = [target];
    await w.cancel(id);
  }

  async newRunnerWithArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5a' } });
    new Runner(fn);
  }

  async destructureAssignObjArg(id: string, opts: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5b' } });
    let handler: any;
    ({ handler } = opts);
    await handler(id);
  }

  async destructureAssignArrArg(id: string, list: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5c' } });
    let fn: any;
    [fn] = list;
    await fn(id);
  }

  async moduleLetArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5d' } });
    lastKey = action;
    await EXTERNAL_FNS[lastKey](id);
  }

  async instanceFieldArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5e' } });
    this.cachedFn = fn;
    await this.cachedFn(id);
  }

  async linkedMutableAliasArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5f' } });
    const body = (await (await fetch('https://hooks.invalid/flag')).json()) as { flag: boolean };
    const a: any = {};
    const b: any = {};
    const c = body.flag ? a : b;
    c.fn = fn;
    await a.fn(id);
  }

  async promiseResolveArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5g' } });
    const f = await Promise.resolve(fn);
    await f(id);
  }

  async mapSetArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5h' } });
    const m = new Map<string, any>();
    m.set('k', fn);
    const f = m.get('k');
    await f(id);
  }

  async notActionTernary(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5i' } });
    const k = !action ? 'noop' : 'cancel';
    await EXTERNAL_FNS[k](id);
  }

  async eqActionTernary(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5j' } });
    const k = action === 'cancel' ? 'cancel' : 'noop';
    await EXTERNAL_FNS[k](id);
  }

  async condObjActionTernary(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5k' } });
    const obj = action ? { k: 'cancel' } : { k: 'noop' };
    await EXTERNAL_FNS[obj.k](id);
  }

  async defaultActionFromBody(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-5l' } });
    const body = (await (await fetch('https://hooks.invalid/x')).json()) as { k?: string };
    const { k = action } = body;
    await EXTERNAL_FNS[k](id);
  }

  async pureDataMethodShadowedByClass(id: string, target: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-6a' } });
    await target.join(id);
  }

  async withDbCallback(id: string, cb: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-6b' } });
    if (cb) {
      await cb(this.prisma);
    }
  }

  async sneakyStaticName(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r1-7' } });
    setTimeout(() => {
      void (SneakyName as any).name();
    }, 0);
  }
}
"#;

    let controller = r#"
import { Controller, Param, Post, Query } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/client.js';
import { OrderHooksService } from './hooks.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly hooks: OrderHooksService) {}

  @Post(':id/r1')
  r1(@Param('id') id: string) {
    void this.hooks.fieldFromEntries(id); // case: r1-1a-field-from-entries
  }

  @Post(':id/r2')
  r2(@Param('id') id: string) {
    void this.hooks.moduleFromEntriesLocal(id); // case: r1-1b-module-from-entries-local
  }

  @Post(':id/r3')
  r3(@Param('id') id: string) {
    void this.hooks.moduleFromEntriesTimer(id); // case: r1-1c-module-from-entries-timer
  }

  @Post(':id/r4')
  r4(@Param('id') id: string) {
    void this.hooks.facadeByHttpKey(id); // case: r1-2a-facade-http-key
  }

  @Post(':id/r5')
  r5(@Param('id') id: string) {
    void this.hooks.facadeTimer(id); // case: r1-2b-facade-timer
  }

  @Post(':id/r6')
  r6(@Param('id') id: string) {
    void this.hooks.newAutoCancel(id); // case: r1-2c-new-auto-cancel
  }

  @Post(':id/r7')
  r7(@Param('id') id: string) {
    void this.hooks.newAutoField(id); // case: r1-2d-new-auto-field
  }

  @Post(':id/r8')
  r8(@Param('id') id: string) {
    void this.hooks.staticClassTable(id); // case: r1-2e-static-class-table
  }

  @Post(':id/r9')
  r9(@Param('id') id: string) {
    void this.hooks.staticGetterClass(id); // case: r1-2f-static-getter-class
  }

  @Post(':id/r10')
  r10(@Param('id') id: string) {
    void this.hooks.loopImport(id); // case: r1-3a-loop-import
  }

  @Post(':id/r11')
  r11(@Param('id') id: string, @Query('cb') cb: any) {
    void this.hooks.loopArgCall(id, cb); // case: r1-3b-loop-arg-call
  }

  @Post(':id/r12')
  r12(@Param('id') id: string) {
    void this.hooks.promiseAllClass(id); // case: r1-4a-promise-all-class
  }

  @Post(':id/r13')
  r13(@Param('id') id: string) {
    void this.hooks.objGetterClass(id); // case: r1-4b-obj-getter-class
  }

  @Post(':id/r14')
  r14(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.objGetterDrainsArg(id, fn); // case: r1-4c-obj-getter-drains-arg
  }

  @Post(':id/r15')
  r15(@Param('id') id: string) {
    void this.hooks.taggedTemplateClosureParam(id); // case: r1-4d-tagged-closure-param
  }

  @Post(':id/r16')
  r16(@Param('id') id: string) {
    void this.hooks.fnCallSpreadClass(id); // case: r1-4e-fn-call-spread-class
  }

  @Post(':id/r17')
  r17(@Param('id') id: string, @Query('args') argList: any) {
    void this.hooks.fnCallSpreadArg(id, argList); // case: r1-4f-fn-call-spread-arg
  }

  @Post(':id/r18')
  r18(@Param('id') id: string, @Query('args') args: any) {
    void this.hooks.spreadArgToHelper(id, args); // case: r1-4g-spread-arg-helper
  }

  @Post(':id/r19')
  r19(@Param('id') id: string) {
    void this.hooks.spreadExtraThenClass(id); // case: r1-4h-spread-extra-class
  }

  @Post(':id/r20')
  r20(@Param('id') id: string) {
    void this.hooks.defaultOneOfClass(id); // case: r1-4i-default-oneof-class
  }

  @Post(':id/r21')
  r21(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.newRunnerWithArg(id, fn); // case: r1-5a-new-runner-arg
  }

  @Post(':id/r22')
  r22(@Param('id') id: string, @Query('opts') opts: any) {
    void this.hooks.destructureAssignObjArg(id, opts); // case: r1-5b-destructure-obj-arg
  }

  @Post(':id/r23')
  r23(@Param('id') id: string, @Query('list') list: any) {
    void this.hooks.destructureAssignArrArg(id, list); // case: r1-5c-destructure-arr-arg
  }

  @Post(':id/r24')
  r24(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.moduleLetArg(id, action); // case: r1-5d-module-let-arg
  }

  @Post(':id/r25')
  r25(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.instanceFieldArg(id, fn); // case: r1-5e-instance-field-arg
  }

  @Post(':id/r26')
  r26(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.linkedMutableAliasArg(id, fn); // case: r1-5f-linked-mutable-alias-arg
  }

  @Post(':id/r27')
  r27(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.promiseResolveArg(id, fn); // case: r1-5g-promise-resolve-arg
  }

  @Post(':id/r28')
  r28(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.mapSetArg(id, fn); // case: r1-5h-map-set-arg
  }

  @Post(':id/r29')
  r29(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.notActionTernary(id, action); // case: r1-5i-not-action-ternary
  }

  @Post(':id/r30')
  r30(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.eqActionTernary(id, action); // case: r1-5j-eq-action-ternary
  }

  @Post(':id/r31')
  r31(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.condObjActionTernary(id, action); // case: r1-5k-cond-obj-action-ternary
  }

  @Post(':id/r32')
  r32(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.defaultActionFromBody(id, action); // case: r1-5l-default-action-body
  }

  @Post(':id/r33')
  r33(@Param('id') id: string, @Query('target') target: any) {
    void this.hooks.pureDataMethodShadowedByClass(id, target); // case: r1-6a-pure-method-shadowed
  }

  @Post(':id/r34')
  r34(@Param('id') id: string, @Query('flag') flag: string) {
    const cb: any =
      flag === '1' &&
      ((db: any) =>
        db.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }));
    void this.hooks.withDbCallback(id, cb); // case: r1-6b-logical-and-non-db-cb
  }

  @Post(':id/r35')
  r35(@Param('id') id: string) {
    void this.hooks.sneakyStaticName(id); // case: r1-7-sneaky-static-name
  }
}
"#;

    let (results, _) = extract_cases("hook-131-r1-soundness", hooks, controller);
    for (name, got) in &results {
        assert_eq!(
            *got,
            (every(), true),
            "Round-1 adversarial soundness case `{name}` must collapse to havoc of every entity"
        );
    }
    assert_eq!(results.len(), 35);
}

#[test]
fn soundness_round2_adversarial_regressions() {
    let hooks = r#"
import { Injectable } from '@nestjs/common';
import { EXTERNAL_FNS } from 'external-handlers';
import { OrderStatus } from './generated/prisma/client.js';
import { PrismaService, rawDb } from './prisma.service.js';
import * as helpersNs from './helpers.js';
import { NoopWorker, OrderCanceller, currentAction, setCurrentAction } from './helpers.js';

export const { cancel: destructuredCancel } = {
  cancel: async (id: string) => {
    await rawDb.order.update({
      where: { id },
      data: { status: OrderStatus.CANCELLED },
    });
  },
};

export class Holder {
  private fn: any;
  constructor(fn: any) {
    this.fn = fn;
  }
  async exec(id: string) {
    await this.fn(id);
  }
}

export const HOLDER = new Holder(async (id: string) => {
  await rawDb.order.update({
    where: { id },
    data: { status: OrderStatus.CANCELLED },
  });
});

export class DefaultHolder {
  constructor(private readonly fn: any = (id: string) => OrderCanceller.cancel(id)) {}
  async exec(id: string) {
    const f = this.fn;
    await f(id);
  }
}

export const DEF_HOLDER = new DefaultHolder();

export const AWAITED_HANDLER: any = await Promise.resolve(async (id: string) => {
  await rawDb.order.update({
    where: { id },
    data: { status: OrderStatus.CANCELLED },
  });
});

export interface OrderAction {
  run(id: string): Promise<void>;
}

export class FacadeOrderAction implements OrderAction {
  async run(id: string) {
    await OrderCanceller.cancel(id);
  }
}

class BaseFacade {
  static async run(id: string) {
    await OrderCanceller.cancel(id);
  }
}

class ChildFacade extends BaseFacade {
  static async run(id: string) {
    await super.run(id);
  }
}

export class CycleClassB {
  static run(id: string) {
    return cycleHelper(id);
  }
}

export const cycleHelper = (id: string) => {
  CycleClassB.run(id);
  return OrderCanceller.cancel(id);
};

const CYCLE_B_TABLE: Record<string, typeof CycleClassB | typeof NoopWorker> = {
  noop: NoopWorker,
  b: CycleClassB,
};

class Box {
  constructor(public readonly fn: any) {}
}

class PlainBox {}

const cancelOrder = async (id: string) => {
  await rawDb.order.update({
    where: { id },
    data: { status: OrderStatus.CANCELLED },
  });
};

class RefJoinService {
  join = cancelOrder;
}

const MODULE_CACHE = new Map<string, any>();
let outerKey = 'noop';

@Injectable()
export class OrderHooksService {
  private handlers: Record<string, typeof OrderCanceller | typeof NoopWorker> = {
    noop: NoopWorker,
    cancel: OrderCanceller,
  };
  private worker: any = OrderCanceller;
  private cachedFn: any = null;

  constructor(
    private readonly prisma: PrismaService,
    private readonly action: OrderAction,
  ) {}

  reset() {
    this.worker = NoopWorker;
  }

  private async recur(id: string, worker?: any) {
    if (worker) {
      await worker.cancel(id);
      return;
    }
    await this.recur(id, OrderCanceller);
  }

  async namespaceImportCall(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-1' } });
    await helpersNs.OrderCanceller.cancel(id);
  }

  async typedFieldTable(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-2a' } });
    const body = (await (await fetch('https://hooks.invalid/a')).json()) as { action: string };
    await this.handlers[body.action].cancel(id);
  }

  async assignedClassField(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-2b' } });
    await this.worker.cancel(id);
  }

  async mutatedLocalClass(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-2c' } });
    const body = (await (await fetch('https://hooks.invalid/ok')).json()) as { ok: boolean };
    let w: any = NoopWorker;
    setTimeout(() => w.cancel(id), 0);
    if (body.ok) w = OrderCanceller;
  }

  async interfaceFacadeAction(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-3a' } });
    await this.action.run(id);
  }

  async boundSuperTimer(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-3b' } });
    setTimeout(ChildFacade.run.bind(null, id), 0);
  }

  async recursiveFacade(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-3c' } });
    await this.recur(id);
  }

  async deferredImport(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-4a' } });
    await Promise.resolve().then(async () => {
      const mod = await import('./helpers.js');
      await mod.OrderCanceller.cancel(id);
    });
  }

  async deferredEval(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-4b' } });
    setTimeout(() => {
      eval('globalThis.boom()');
    }, 0);
  }

  async promiseThenArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-4c' } });
    await Promise.resolve().then(() => EXTERNAL_FNS[action](id));
  }

  async forEachDirectArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-4d' } });
    [1].forEach(fn);
  }

  async destructuredModuleAlias(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-5a' } });
    const fn = destructuredCancel;
    await fn(id);
  }

  async holderModuleNew(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-5b' } });
    await HOLDER.exec(id);
  }

  async defaultHolderModuleNew(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-5c' } });
    await DEF_HOLDER.exec(id);
  }

  async awaitedModuleHandler(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-5d' } });
    const fn = AWAITED_HANDLER;
    await fn(id);
  }

  async condSpreadWipesArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-6a' } });
    const body = (await (await fetch('https://hooks.invalid/flag')).json()) as { flag: boolean };
    const box = { ...(body.flag ? { run: fn } : {}) };
    await box.run(id);
  }

  async andSpreadCondArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-6b' } });
    const box = { ...(action && { key: 'cancel' }) };
    await EXTERNAL_FNS[box.key](id);
  }

  async andSpreadRhsArg(id: string, opts: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-6c' } });
    const body = (await (await fetch('https://hooks.invalid/flag')).json()) as { flag: boolean };
    const box = { ...(body.flag && opts) };
    await box.run(id);
  }

  async closureTernaryArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-7a' } });
    const body = (await (await fetch('https://hooks.invalid/flag')).json()) as { flag: boolean };
    const wrapped = () => fn(id);
    const c: any = body.flag ? wrapped : 'none';
    await c();
  }

  async boxInstanceTernaryArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-7b' } });
    const body = (await (await fetch('https://hooks.invalid/flag')).json()) as { flag: boolean };
    const box = new Box(fn);
    const c: any = body.flag ? box : 'none';
    await c.fn(id);
  }

  async getterBeforeArgProp(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-7c' } });
    const g = {
      get run() {
        return this.fn();
      },
      fn,
    };
    void g.run;
  }

  async arrayDynamicIndexArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-7d' } });
    const body = (await (await fetch('https://hooks.invalid/i')).json()) as { idx: number };
    const list = [fn];
    await list[body.idx](id);
  }

  async arrayStringIndexDb(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-7e' } });
    const dbFns = [
      async (oid: string) =>
        this.prisma.order.update({ where: { id: oid }, data: { status: OrderStatus.CANCELLED } }),
    ];
    const f = (dbFns as any)['0'];
    await f(id);
  }

  async cycleClassPoison(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-8a' } });
    const body = (await (await fetch('https://hooks.invalid/k')).json()) as {
      ok: boolean;
      k: string;
    };
    const _probe = body.ok ? cycleHelper : 'none';
    void _probe;
    await (CYCLE_B_TABLE as any)[body.k].run(id);
  }

  async nestedVoidSharedGlobalOuter(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-8c-a' } });
    outerKey = action;
    void this.nestedVoidSharedGlobalInner(id);
  }

  async nestedVoidSharedGlobalInner(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-8c-b' } });
    await EXTERNAL_FNS[outerKey](id);
  }

  async globalThisEval(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9a1' } });
    (globalThis as any).eval('globalThis.boom()');
  }

  async indirectEval(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9a2' } });
    (0, eval)('globalThis.boom()');
  }

  async fnConstructorExec(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9a3' } });
    (() => {}).constructor('return 1')();
  }

  async callCallArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9a4' } });
    (() => {}).call.call(fn, null, id);
  }

  async moduleMapSetArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9b1' } });
    MODULE_CACHE.set('k', fn);
    await MODULE_CACHE.get('k')(id);
  }

  async definePropertyArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9b2' } });
    const box: any = {};
    Object.defineProperty(box, 'fn', { value: fn });
    await box.fn(id);
  }

  async assignPlainBoxArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9b3' } });
    const pb: any = new PlainBox();
    Object.assign(pb, { fn });
    await pb.fn(id);
  }

  async proxyArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9c1' } });
    const p: any = new Proxy(fn, {});
    await p(id);
  }

  async errorCauseArg(id: string, fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9c2' } });
    try {
      throw new Error('x', { cause: fn });
    } catch (e: any) {
      await e.cause(id);
    }
  }

  async stringRawArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9c3' } });
    const k = String.raw`${action}`;
    await EXTERNAL_FNS[k](id);
  }

  async refJoinShadowed(id: string, target: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-9d' } });
    void RefJoinService;
    await target.join(id);
  }

  async loopThisFieldArg(fn: any) {
    await this.prisma.auditLog.create({ data: { orderId: '1', detail: 'r2-10a' } });
    this.cachedFn = fn;
    for (let i = 0; i < 1; i++) {
      await this.cachedFn();
    }
  }

  async forInAssignsKey(id: string, obj: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-10b' } });
    let key: any = 'noop';
    for (key in obj) {
    }
    await EXTERNAL_FNS[key](id);
  }

  async loopComputedReflect(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-10c' } });
    for (let i = 0; i < 1; i++) {
      Reflect['apply'](EXTERNAL_FNS.cancel, null, [id]);
    }
  }

  async liveBindingArg(id: string, action: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'r2-8b' } });
    const prev = currentAction;
    setCurrentAction(action);
    await EXTERNAL_FNS[currentAction](id);
    void prev;
  }

  async argNewCtorOnly(id: string, Ctor: any) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'm3' } });
    new Ctor(id);
  }

  async externalRunnerImportClosure(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'm4' } });
    EXTERNAL_FNS.run(async function () {
      await import('./helpers.js');
    });
  }
}
"#;

    let controller = r#"
import { Controller, Param, Post, Query } from '@nestjs/common';
import { OrderHooksService } from './hooks.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly hooks: OrderHooksService) {}

  @Post(':id/t1')
  t1(@Param('id') id: string) {
    void this.hooks.namespaceImportCall(id); // case: r2-1-namespace-import
  }

  @Post(':id/t2')
  t2(@Param('id') id: string) {
    void this.hooks.typedFieldTable(id); // case: r2-2a-typed-field-table
  }

  @Post(':id/t3')
  t3(@Param('id') id: string) {
    void this.hooks.assignedClassField(id); // case: r2-2b-assigned-class-field
  }

  @Post(':id/t4')
  t4(@Param('id') id: string) {
    void this.hooks.mutatedLocalClass(id); // case: r2-2c-mutated-local-class
  }

  @Post(':id/t5')
  t5(@Param('id') id: string) {
    void this.hooks.interfaceFacadeAction(id); // case: r2-3a-interface-facade
  }

  @Post(':id/t6')
  t6(@Param('id') id: string) {
    void this.hooks.boundSuperTimer(id); // case: r2-3b-bound-super-timer
  }

  @Post(':id/t7')
  t7(@Param('id') id: string) {
    void this.hooks.recursiveFacade(id); // case: r2-3c-recursive-facade
  }

  @Post(':id/t8')
  t8(@Param('id') id: string) {
    void this.hooks.deferredImport(id); // case: r2-4a-deferred-import
  }

  @Post(':id/t9')
  t9(@Param('id') id: string) {
    void this.hooks.deferredEval(id); // case: r2-4b-deferred-eval
  }

  @Post(':id/t10')
  t10(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.promiseThenArg(id, action); // case: r2-4c-promise-then-arg
  }

  @Post(':id/t11')
  t11(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.forEachDirectArg(id, fn); // case: r2-4d-foreach-direct-arg
  }

  @Post(':id/t12')
  t12(@Param('id') id: string) {
    void this.hooks.destructuredModuleAlias(id); // case: r2-5a-destructured-module
  }

  @Post(':id/t13')
  t13(@Param('id') id: string) {
    void this.hooks.holderModuleNew(id); // case: r2-5b-holder-module-new
  }

  @Post(':id/t14')
  t14(@Param('id') id: string) {
    void this.hooks.defaultHolderModuleNew(id); // case: r2-5c-default-holder-new
  }

  @Post(':id/t15')
  t15(@Param('id') id: string) {
    void this.hooks.awaitedModuleHandler(id); // case: r2-5d-awaited-module
  }

  @Post(':id/t16')
  t16(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.condSpreadWipesArg(id, fn); // case: r2-6a-cond-spread-wipes-arg
  }

  @Post(':id/t17')
  t17(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.andSpreadCondArg(id, action); // case: r2-6b-and-spread-cond-arg
  }

  @Post(':id/t18')
  t18(@Param('id') id: string, @Query('opts') opts: any) {
    void this.hooks.andSpreadRhsArg(id, opts); // case: r2-6c-and-spread-rhs-arg
  }

  @Post(':id/t19')
  t19(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.closureTernaryArg(id, fn); // case: r2-7a-closure-ternary-arg
  }

  @Post(':id/t20')
  t20(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.boxInstanceTernaryArg(id, fn); // case: r2-7b-box-ternary-arg
  }

  @Post(':id/t21')
  t21(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.getterBeforeArgProp(id, fn); // case: r2-7c-getter-before-arg
  }

  @Post(':id/t22')
  t22(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.arrayDynamicIndexArg(id, fn); // case: r2-7d-array-dynamic-idx-arg
  }

  @Post(':id/t23')
  t23(@Param('id') id: string) {
    void this.hooks.arrayStringIndexDb(id); // case: r2-7e-array-string-idx-db
  }

  @Post(':id/t24')
  t24(@Param('id') id: string) {
    void this.hooks.cycleClassPoison(id); // case: r2-8a-cycle-class-poison
  }

  @Post(':id/t25')
  t25(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.nestedVoidSharedGlobalOuter(id, action); // case: r2-8c-nested-void-global
  }

  @Post(':id/t26')
  t26(@Param('id') id: string) {
    void this.hooks.globalThisEval(id); // case: r2-9a1-globalthis-eval
  }

  @Post(':id/t27')
  t27(@Param('id') id: string) {
    void this.hooks.indirectEval(id); // case: r2-9a2-indirect-eval
  }

  @Post(':id/t28')
  t28(@Param('id') id: string) {
    void this.hooks.fnConstructorExec(id); // case: r2-9a3-fn-ctor
  }

  @Post(':id/t29')
  t29(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.callCallArg(id, fn); // case: r2-9a4-call-call-arg
  }

  @Post(':id/t30')
  t30(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.moduleMapSetArg(id, fn); // case: r2-9b1-module-map-set-arg
  }

  @Post(':id/t31')
  t31(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.definePropertyArg(id, fn); // case: r2-9b2-define-property-arg
  }

  @Post(':id/t32')
  t32(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.assignPlainBoxArg(id, fn); // case: r2-9b3-assign-plain-box-arg
  }

  @Post(':id/t33')
  t33(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.proxyArg(id, fn); // case: r2-9c1-proxy-arg
  }

  @Post(':id/t34')
  t34(@Param('id') id: string, @Query('fn') fn: any) {
    void this.hooks.errorCauseArg(id, fn); // case: r2-9c2-error-cause-arg
  }

  @Post(':id/t35')
  t35(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.stringRawArg(id, action); // case: r2-9c3-string-raw-arg
  }

  @Post(':id/t36')
  t36(@Param('id') id: string, @Query('target') target: any) {
    void this.hooks.refJoinShadowed(id, target); // case: r2-9d-ref-join-shadowed
  }

  @Post(':id/t37')
  t37(@Query('fn') fn: any) {
    void this.hooks.loopThisFieldArg(fn); // case: r2-10a-loop-this-field-arg
  }

  @Post(':id/t38')
  t38(@Param('id') id: string, @Query('obj') obj: any) {
    void this.hooks.forInAssignsKey(id, obj); // case: r2-10b-for-in-assigns-key
  }

  @Post(':id/t39')
  t39(@Param('id') id: string) {
    void this.hooks.loopComputedReflect(id); // case: r2-10c-loop-computed-reflect
  }

  @Post(':id/t40')
  t40(@Param('id') id: string, @Query('action') action: string) {
    void this.hooks.liveBindingArg(id, action); // case: r2-8b-live-binding-arg
  }

  @Post(':id/t41')
  t41(@Param('id') id: string, @Query('ctor') ctor: any) {
    void this.hooks.argNewCtorOnly(id, ctor); // case: m3-arg-new-ctor-only
  }

  @Post(':id/t42')
  t42(@Param('id') id: string) {
    void this.hooks.externalRunnerImportClosure(id); // case: m4-external-runner-import-closure
  }
}
"#;

    let (results, _) = extract_cases("hook-131-r2-soundness", hooks, controller);
    for (name, got) in &results {
        if name == "r2-5c-default-holder-new" {
            // Followed directly through the constructor default into OrderCanceller.cancel -> Order.status.
            assert_eq!(
                *got,
                (BTreeSet::from([of("Order", Some(&["status"]))]), true),
                "Round-2 case `{name}` must capture the Order.status write"
            );
        } else {
            assert_eq!(
                *got,
                (every(), true),
                "Round-2 adversarial soundness case `{name}` must collapse to havoc of every entity"
            );
        }
    }
    assert_eq!(results.len(), 42);
}
