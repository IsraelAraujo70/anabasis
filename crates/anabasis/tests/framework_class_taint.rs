//! Regression tests for issue #205:
//! Framework-mode (`mode = "framework"`) NestJS class references (module
//! metadata, DI helpers, decorators, dynamic provider maps) and detached write
//! summary runs must not poison global `shared_db.any_prop` / `shared_db.props`
//! or emit spurious havoc/uncovered on unrelated controllers and pure DTOs,
//! while keeping detached-summary class soundness and genuine shared-DB
//! propagation 100% sound.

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

model Order {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
  note   String?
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
        .unwrap_or_else(|| panic!("missing process `{suffix}`"));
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
fn framework_mode_metadata_and_di_helpers_do_not_poison_unrelated_controllers_or_dtos() {
    let dir = common::TempDir::new("issue-205-framework-class-taint");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src/orders")).expect("orders dir");
    fs::create_dir_all(root.join("src/health")).expect("health dir");
    fs::create_dir_all(root.join("src/z_health")).expect("z_health dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    // Pure DTO referencing an enum obtained via a namespace property read
    // (mirrors generated client `export const OrderKind = $Enums.OrderKind`).
    // If `shared_db.any_prop` flips to `true`, `OrderKind` evaluates to
    // `Value::Reaching([])` and flags this DTO as module-level DB code.
    fs::write(
        root.join("src/orders/order-kind.ts"),
        r#"
import { $Enums } from 'external-enums';

export const OrderKind = $Enums.OrderKind;
"#,
    )
    .expect("order-kind");

    fs::write(
        root.join("src/orders/create-order.dto.ts"),
        r#"
import { ApiProperty } from '@nestjs/swagger';
import { OrderKind } from './order-kind.js';

export class CreateOrderDto {
  @ApiProperty({ enum: OrderKind, example: OrderKind.STANDARD })
  kind!: string;
}
"#,
    )
    .expect("dto");

    // OrdersService performs precise read, status check, write, and create.
    fs::write(
        root.join("src/orders/orders.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  async createOrder() {
    return this.prisma.order.create({
      data: { status: OrderStatus.PENDING },
    });
  }

  async payOrder(id: string) {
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
    .expect("orders.service");

    // DI helper, class-bearing spreads/objects/decorators, dynamic provider map,
    // and `void` hooks whose detached summaries touch class-bearing and local
    // mutable containers.
    fs::write(
        root.join("src/orders/di-registry.ts"),
        r#"
import { getExternalRegistry } from 'external-di';
import { OrdersService } from './orders.service.js';
import { PrismaService } from '../prisma.service.js';

export class NoopService {}

export const BASE_PROVIDERS = [PrismaService];
export const ALL_PROVIDERS = [...BASE_PROVIDERS, OrdersService];

function CustomTag(_target: unknown): ClassDecorator {
  return () => {};
}

export function registerDynamicProvider(
  target: Record<string, unknown>,
  baseMeta: Record<string, unknown>,
  token: string,
  useOrders: boolean,
) {
  const chosen = useOrders ? OrdersService : NoopService;
  const meta = { ...baseMeta, useClass: chosen };
  Object.assign(target, meta);
  getExternalRegistry()[token] = OrdersService;
  for (const p of ALL_PROVIDERS) {
    void p;
  }
  @CustomTag(OrdersService)
  class TaggedWrapper {}
  return new TaggedWrapper();
}

export async function registerProviderAsync(
  target: Record<string, unknown>,
  baseMeta: Record<string, unknown>,
  token: string,
  serviceCls: unknown,
) {
  const meta = { ...baseMeta, useClass: serviceCls };
  Object.assign(target, meta);
  getExternalRegistry()[token] = serviceCls;
}
"#,
    )
    .expect("di-registry");

    fs::write(
        root.join("src/health/health.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';

@Injectable()
export class HealthService {
  ready = false;

  markReady() {
    this.ready = true;
  }

  isReady() {
    return this.ready;
  }
}
"#,
    )
    .expect("health.service");

    fs::write(
        root.join("src/z_health/z-health.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';

@Injectable()
export class ZHealthService {
  ready = false;

  markReady() {
    this.ready = true;
  }

  isReady() {
    return this.ready;
  }
}
"#,
    )
    .expect("z-health.service");

    fs::write(
        root.join("src/orders/order-hooks.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { notifyExternal } from 'external-notify';
import { PrismaService } from '../prisma.service.js';
import { ZHealthService } from '../z_health/z-health.service.js';
import { OrderKind } from './order-kind.js';
import { OrdersService } from './orders.service.js';

@Injectable()
export class OrderHooksService {
  bag: Record<string, unknown> = {};

  constructor(
    private readonly prisma: PrismaService,
    private readonly zHealth: ZHealthService,
  ) {}

  async hookLocalClassMap(id: string, key: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'class-map' } });
    const localMap: Record<string, unknown> = {};
    localMap[key] = OrdersService;
  }

  async hookLocalDbMap(id: string, key: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'local-db-map' } });
    const localDbMap: Record<string, unknown> = {};
    localDbMap[key] = this.prisma.order;
  }

  async hookArgAssignClassObj(id: string, target: Record<string, unknown>, extra: Record<string, unknown>) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'arg-assign-class' } });
    const wrapped = { ...extra, svc: OrdersService };
    Object.assign(target, wrapped);
  }

  async hookThisBagClassDynamic(id: string, key: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'bag-class' } });
    this.bag[key] = OrdersService;
  }

  async hookClassThenTouchClean(id: string, target: Record<string, unknown>, extra: Record<string, unknown>) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'class-then-clean' } });
    Object.assign(target, { ...extra, svc: OrdersService });
    notifyExternal(this.zHealth);
    const _kind = OrderKind;
    void _kind;
    void this.cleanNoteHook(id);
  }

  async cleanNoteHook(id: string) {
    await this.prisma.order.update({
      where: { id },
      data: { note: OrderKind.STANDARD },
    });
  }
}
"#,
    )
    .expect("order-hooks.service");

    fs::write(
        root.join("src/orders/orders.controller.ts"),
        r#"
import { Body, Controller, Param, Post, Query } from '@nestjs/common';
import { CreateOrderDto } from './create-order.dto.js';
import { registerDynamicProvider, registerProviderAsync } from './di-registry.js';
import { OrderHooksService } from './order-hooks.service.js';
import { OrdersService } from './orders.service.js';

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly orders: OrdersService,
    private readonly hooks: OrderHooksService,
  ) {}

  @Post()
  async create(@Body() _dto: CreateOrderDto) {
    return this.orders.createOrder();
  }

  @Post(':id/pay')
  async pay(@Param('id') id: string) {
    return this.orders.payOrder(id);
  }

  @Post(':id/register-meta')
  registerMeta(
    @Param('id') id: string,
    @Body() target: Record<string, unknown>,
    @Query('key') key: string,
  ) {
    registerDynamicProvider(target, {}, key, true);
    void registerProviderAsync(target, {}, key, OrdersService);
    void this.hooks.hookLocalClassMap(id, key);
    void this.hooks.hookLocalDbMap(id, key);
    void this.hooks.hookArgAssignClassObj(id, target, {});
    void this.hooks.hookThisBagClassDynamic(id, key);
    void this.hooks.hookClassThenTouchClean(id, target, {});
  }

  @Post(':id/touch-note')
  touchNote(@Param('id') id: string) {
    void this.hooks.cleanNoteHook(id);
  }
}
"#,
    )
    .expect("orders.controller");

    fs::write(
        root.join("src/health/health.controller.ts"),
        r#"
import { Controller, Get, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { HealthService } from './health.service.js';

@Controller('health')
export class HealthController {
  constructor(private readonly health: HealthService) {}

  @Get('dependencies')
  async getDependencies(@Res() reply: FastifyReply) {
    const report = await checkDependencies(this.health);
    const code = report.status === 'ok' ? 200 : 503;
    reply.status(code).send({ status: report.status, db: report.checks.db.status });
  }
}
"#,
    )
    .expect("health.controller");

    // Extracted alphabetically AFTER `src/orders/orders.controller.ts` so any
    // Pass 1 cache leak (`fn_taint` / `class_taint` / `summary_module_values`)
    // from `hookClassThenTouchClean` hits this controller on pass 1 (R1 HIGH-2).
    fs::write(
        root.join("src/z_health/z-health.controller.ts"),
        r#"
import { Controller, Get, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { ZHealthService } from './z-health.service.js';

@Controller('z-health')
export class ZHealthController {
  constructor(private readonly health: ZHealthService) {}

  @Get('dependencies')
  async getDependencies(@Res() reply: FastifyReply) {
    const report = await checkDependencies(this.health);
    reply.status(report.status === 'ok' ? 200 : 503).send(report.status);
  }
}
"#,
    )
    .expect("z-health.controller");

    fs::write(
        root.join("src/orders/orders.module.ts"),
        r#"
import { Module } from '@nestjs/common';
import { HealthController } from '../health/health.controller.js';
import { HealthService } from '../health/health.service.js';
import { PrismaService } from '../prisma.service.js';
import { ZHealthController } from '../z_health/z-health.controller.js';
import { ZHealthService } from '../z_health/z-health.service.js';
import { ALL_PROVIDERS } from './di-registry.js';
import { OrderHooksService } from './order-hooks.service.js';
import { OrdersController } from './orders.controller.js';
import { OrdersService } from './orders.service.js';

@Module({
  controllers: [OrdersController, HealthController, ZHealthController],
  providers: [...ALL_PROVIDERS, OrdersService, OrderHooksService, HealthService, ZHealthService],
})
export class OrdersModule {
  static forRoot() {
    return {
      module: OrdersModule,
      providers: [
        {
          provide: 'ORDERS',
          useFactory: (prisma: PrismaService) => new OrdersService(prisma),
          inject: [PrismaService],
        },
      ],
    };
  }
}
"#,
    )
    .expect("orders.module");

    // R2 Finding 3: importing a dynamic `@Module` with `useFactory: (p) => new OrdersService(p)`
    // must NOT flag `app.module.ts` or `orders.module.ts` as module-level DB code.
    fs::write(
        root.join("src/app.module.ts"),
        r#"
import { Module } from '@nestjs/common';
import { OrdersModule } from './orders/orders.module.js';

@Module({
  imports: [OrdersModule.forRoot()],
})
export class AppModule {}
"#,
    )
    .expect("app.module");

    let ir = anabasis::extract(root).expect("extract");

    // 1. Unrelated HealthController and ZHealthController (extracted after
    //    OrdersController) must have ZERO havoc and ZERO uncovered.
    for suffix in [
        "HealthController.getDependencies",
        "ZHealthController.getDependencies",
    ] {
        let health_ops = maybe_process_ops(&ir, suffix);
        assert!(
            health_ops.is_empty(),
            "{suffix} must have zero DB/havoc ops, got: {health_ops:?}"
        );
    }
    for clean_health in [
        "src/health/health.controller.ts",
        "src/z_health/z-health.controller.ts",
    ] {
        let health_uncovered: Vec<_> = ir
            .uncovered
            .iter()
            .filter(|u| u.at.file == clean_health)
            .collect();
        assert!(
            health_uncovered.is_empty(),
            "{clean_health} must have zero uncovered entries, got: {health_uncovered:#?}"
        );
    }

    // 2. Pure DTO and @Module metadata files must have ZERO uncovered entries.
    for clean_file in [
        "src/orders/create-order.dto.ts",
        "src/orders/order-kind.ts",
        "src/orders/orders.module.ts",
        "src/app.module.ts",
    ] {
        let hits: Vec<_> = ir
            .uncovered
            .iter()
            .filter(|u| u.at.file == clean_file)
            .collect();
        assert!(
            hits.is_empty(),
            "{clean_file} must have zero module-level DB flags, got: {hits:#?}"
        );
    }

    // 3. OrdersService create & pay preserve precise read/if/write/create with zero havoc.
    let create_ops = process_ops(&ir, "OrdersController.create");
    assert_eq!(create_ops, vec!["create:Order"]);
    let pay_ops = process_ops(&ir, "OrdersController.pay");
    assert!(
        pay_ops.iter().any(|o| o == "read")
            && pay_ops.iter().any(|o| o == "if")
            && pay_ops.iter().any(|o| o == "write:Order:PAID")
            && !pay_ops.iter().any(|o| o.starts_with("havoc:")),
        "OrdersController.pay must preserve precise read/if/write without havoc, got: {pay_ops:?}"
    );

    // 4. Soundness: the void hooks in registerMeta that touched class-bearing
    //    or local DB containers still fail closed to full Order havoc.
    let register_ops = process_ops(&ir, "OrdersController.registerMeta");
    assert!(
        register_ops.iter().any(|o| o == "havoc:Order:*"),
        "void hooks touching class/local-db containers must still collapse to havoc:Order:*, got: {register_ops:?}"
    );

    // 5. Cache rollback (R1 HIGH-2): cleanNoteHook must stay narrow (note-only,
    //    not collapsed to havoc:Order:*) even after hookClassThenTouchClean ran
    //    Pass 1 with temporary `any_prop = true` before calling `void this.cleanNoteHook`.
    let note_ops = process_ops(&ir, "OrdersController.touchNote");
    assert!(
        !note_ops.iter().any(|o| o == "havoc:Order:*"),
        "cleanNoteHook must not inherit Pass 1 collapsed havoc from hookClassThenTouchClean, got: {note_ops:?}"
    );
}

#[test]
fn detached_summary_genuine_db_shared_writes_still_propagate_soundly() {
    let dir = common::TempDir::new("issue-205-genuine-shared-db");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    fs::write(
        root.join("src/hooks.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

export const globalBox: Record<string, any> = Object.create(null);

@Injectable()
export class HooksService {
  stashedDb: any = null;

  constructor(private readonly prisma: PrismaService) {}

  async stashOnArg(id: string, box: Record<string, any>) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'arg' } });
    box.secretDb = this.prisma.order;
  }

  async stashOnGlobal(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'global' } });
    globalBox.globalDb = this.prisma.order;
  }

  async stashOnField(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'field' } });
    this.stashedDb = this.prisma;
  }
}
"#,
    )
    .expect("hooks");

    let controller_src = r#"
import { Body, Controller, Get, Param, Post, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { OrderStatus } from './generated/prisma/enums.js';
import { globalBox, HooksService } from './hooks.service.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly hooks: HooksService,
    private readonly prisma: PrismaService,
  ) {}

  @Post(':id/arg-stash')
  async argStash(@Param('id') id: string, @Body() req: Record<string, any>) {
    void this.hooks.stashOnArg(id, req);
    await req.secretDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: arg-read
  }

  @Post(':id/global-stash')
  globalStash(@Param('id') id: string) {
    void this.hooks.stashOnGlobal(id);
  }

  @Post(':id/global-read')
  async globalRead(@Param('id') id: string) {
    await globalBox.globalDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: global-read
  }

  @Post(':id/field-stash')
  fieldStash(@Param('id') id: string) {
    void this.hooks.stashOnField(id);
  }

  @Post(':id/field-read')
  async fieldRead(@Param('id') id: string) {
    await this.hooks.stashedDb.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: field-read
  }

  @Post(':id/class-expr-stash')
  async classExprStash(@Param('id') id: string) {
    const d = this.prisma.order;
    const box: Record<string, any> = {};
    box.C = class {
      cancel(orderId: string) {
        return d.update({ where: { id: orderId }, data: { status: OrderStatus.CANCELLED } });
      }
    };
    const inst = new box.C();
    await inst.cancel(id);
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

    // Genuine shared DB writes from detached summaries MUST still havoc on read.
    for proc_name in [
        "OrdersController.argStash",
        "OrdersController.globalRead",
        "OrdersController.fieldRead",
        "OrdersController.classExprStash",
    ] {
        let ops = process_ops(&ir, proc_name);
        assert!(
            ops.iter().any(|o| o == "havoc:Order:*"),
            "{proc_name} must fail closed to havoc:Order:*, got: {ops:?}"
        );
    }

    // Specifically verify the post-void read lines emit havoc (not only the void line).
    for (proc_name, marker) in [
        ("OrdersController.argStash", "// line: arg-read"),
        ("OrdersController.globalRead", "// line: global-read"),
        ("OrdersController.fieldRead", "// line: field-read"),
    ] {
        let want_line = line_of(controller_src, marker);
        let lines = process_havoc_lines(&ir, proc_name);
        assert!(
            lines.contains(&want_line),
            "{proc_name} must emit havoc at `{marker}` (line {want_line}), got lines: {lines:?}"
        );
    }

    // Unrelated HealthController STILL has zero havoc (named props don't set any_prop!).
    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must remain clean when named DB props are written, got: {health_ops:?}"
    );
}

#[test]
fn detached_summary_class_dispatch_soundness_coexists_with_clean_health_controller() {
    let dir = common::TempDir::new("issue-205-class-soundness-coexist");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    fs::write(
        root.join("src/workers.ts"),
        r#"
import { PrismaClient } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';

const rawDb = new PrismaClient();

export class OrderCanceller {
  static async cancel(id: string) {
    await rawDb.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}

export class CancelFacade {
  static async run(id: string) {
    await OrderCanceller.cancel(id);
  }
}

export class NoopWorker {
  static async cancel(_id: string) {}
}

export const WORKER_TABLE = { noop: NoopWorker, cancel: OrderCanceller };
"#,
    )
    .expect("workers");

    fs::write(
        root.join("src/hooks.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { CancelFacade, NoopWorker, OrderCanceller, WORKER_TABLE } from './workers.js';

@Injectable()
export class HooksService {
  constructor(private readonly prisma: PrismaService) {}

  async dynamicClassTable(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'table' } });
    const body = (await (await fetch('https://hooks.invalid/a')).json()) as { action: string };
    await (WORKER_TABLE as any)[body.action].cancel(id);
  }

  async localClassMap(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'map' } });
    const m = new Map<string, any>([
      ['noop', NoopWorker],
      ['cancel', OrderCanceller],
    ]);
    await m.get('cancel').cancel(id);
  }

  async facadeTimer(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'timer' } });
    setTimeout(() => {
      void CancelFacade.run(id);
    }, 0);
  }
}
"#,
    )
    .expect("hooks");

    fs::write(
        root.join("src/app.controller.ts"),
        r#"
import { Controller, Get, Param, Post, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { HooksService } from './hooks.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly hooks: HooksService) {}

  @Post(':id/table')
  byTable(@Param('id') id: string) {
    void this.hooks.dynamicClassTable(id);
  }

  @Post(':id/map')
  byMap(@Param('id') id: string) {
    void this.hooks.localClassMap(id);
  }

  @Post(':id/timer')
  byTimer(@Param('id') id: string) {
    void this.hooks.facadeTimer(id);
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
"#,
    )
    .expect("app.controller");

    let ir = anabasis::extract(root).expect("extract");

    let expected_havocs: BTreeSet<&str> = BTreeSet::from(["havoc:Order:*"]);
    for proc_name in [
        "OrdersController.byTable",
        "OrdersController.byMap",
        "OrdersController.byTimer",
    ] {
        let ops = process_ops(&ir, proc_name);
        let havocs: BTreeSet<&str> = ops
            .iter()
            .filter(|o| o.starts_with("havoc:"))
            .map(String::as_str)
            .collect();
        assert_eq!(
            havocs, expected_havocs,
            "{proc_name} must collapse to havoc:Order:*"
        );
    }

    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must remain completely clean alongside void class hooks, got: {health_ops:?}"
    );
}

#[test]
fn detached_summary_caller_arg_multi_write_merge_and_push_propagate_soundly() {
    let dir = common::TempDir::new("issue-205-summary-arg-variants");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    fs::write(
        root.join("src/hooks.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class HooksService {
  constructor(private readonly prisma: PrismaService) {}

  // R1 CRITICAL-1a: second property write + Object.assign after first write turns box into Reaching.
  async stashTwoProps(id: string, box: Record<string, any>) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'two' } });
    box.firstDb = this.prisma.order;
    box.secondDb = this.prisma.order;
    Object.assign(box, { thirdDb: this.prisma.order });
  }

  // R1 CRITICAL-1b: conditional merge of SummaryArg with local Value::Mutable.
  async stashConditional(id: string, box: Record<string, any>, useBox: boolean) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'cond' } });
    const fallback: Record<string, any> = {};
    fallback.init = true;
    const target = useBox ? box : fallback;
    target.condDb = this.prisma.order;
  }

  // R1 CRITICAL-1c: local Value::Mutable attached to SummaryArg before DB write.
  async stashViaPush(id: string, box: any[]) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'push' } });
    const local: Record<string, any> = {};
    box.push(local);
    local.pushDb = this.prisma.order;
  }

  async stashViaAssignSub(id: string, box: Record<string, any>) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'assign-sub' } });
    const local: Record<string, any> = {};
    Object.assign(box, { sub: local });
    local.assignDb = this.prisma.order;
  }
}
"#,
    )
    .expect("hooks");

    let controller_src = r#"
import { Body, Controller, Get, Param, Post, Query, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { OrderStatus } from './generated/prisma/enums.js';
import { HooksService } from './hooks.service.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly hooks: HooksService,
    private readonly prisma: PrismaService,
  ) {}

  @Post(':id/second-prop')
  async secondProp(@Param('id') id: string, @Body() req: Record<string, any>) {
    void this.hooks.stashTwoProps(id, req);
    await req.secondDb.update({ where: { id }, data: { status: OrderStatus.PENDING } }); // line: second-read
  }

  @Post(':id/third-prop')
  async thirdProp(@Param('id') id: string, @Body() req: Record<string, any>) {
    void this.hooks.stashTwoProps(id, req);
    await req.thirdDb.update({ where: { id }, data: { status: OrderStatus.PENDING } }); // line: third-read
  }

  @Post(':id/cond-prop')
  async condProp(@Param('id') id: string, @Body() req: Record<string, any>, @Query('u') u: boolean) {
    void this.hooks.stashConditional(id, req, u);
    await req.condDb.update({ where: { id }, data: { status: OrderStatus.PENDING } }); // line: cond-read
  }

  @Post(':id/push-prop')
  async pushProp(@Param('id') id: string, @Body() items: any[]) {
    void this.hooks.stashViaPush(id, items);
    await items[0].pushDb.update({ where: { id }, data: { status: OrderStatus.PENDING } }); // line: push-read
  }

  @Post(':id/assign-sub-prop')
  async assignSubProp(@Param('id') id: string, @Body() req: Record<string, any>) {
    void this.hooks.stashViaAssignSub(id, req);
    await req.sub.assignDb.update({ where: { id }, data: { status: OrderStatus.PENDING } }); // line: assign-sub-read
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

    for (proc_name, marker) in [
        ("OrdersController.secondProp", "// line: second-read"),
        ("OrdersController.thirdProp", "// line: third-read"),
        ("OrdersController.condProp", "// line: cond-read"),
        ("OrdersController.pushProp", "// line: push-read"),
        ("OrdersController.assignSubProp", "// line: assign-sub-read"),
    ] {
        let want_line = line_of(controller_src, marker);
        let lines = process_havoc_lines(&ir, proc_name);
        assert!(
            lines.contains(&want_line),
            "{proc_name} must emit havoc at `{marker}` (line {want_line}), got lines: {lines:?}"
        );
    }

    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must remain clean when named props are written, got: {health_ops:?}"
    );
}

#[test]
fn wrapped_class_expressions_and_non_void_static_db_classes_stay_sound() {
    let dir = common::TempDir::new("issue-205-class-expr-and-static");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    fs::write(
        root.join("src/workers.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';

const rawDb = new PrismaClient();

export class OrderCanceller {
  static async cancel(id: string) {
    await rawDb.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}

export class CancelWorker {
  async run(id: string) {
    await rawDb.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}

export class WorkerFacade {
  static async run(id: string) {
    await new CancelWorker().run(id);
  }
}

export class NoopWorker {
  static async cancel(_id: string) {}
}

export const WORKER_TABLE = { noop: NoopWorker, cancel: OrderCanceller };

export abstract class OrderActionPort {
  abstract execute(id: string): Promise<void>;
}

@Injectable()
export class NoopAction extends OrderActionPort {
  async execute(_id: string) {}
}

@Injectable()
export class CancelAction extends OrderActionPort {
  async execute(id: string) {
    await OrderCanceller.cancel(id);
  }
}
"#,
    )
    .expect("workers");

    fs::write(
        root.join("src/hooks.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { WORKER_TABLE } from './workers.js';

@Injectable()
export class HooksService {
  // No `this.prisma.*` call at all (R1 CRITICAL-3a).
  async dynamicClassTableOnly(id: string, _cb?: () => void) {
    const body = (await (await fetch('https://hooks.invalid/a')).json()) as { action: string };
    await (WORKER_TABLE as any)[body.action].cancel(id);
  }
}
"#,
    )
    .expect("hooks");

    fs::write(
        root.join("src/orders.controller.ts"),
        r#"
import { Controller, Get, Logger, Param, Post, Query } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { HooksService } from './hooks.service.js';
import { PrismaService } from './prisma.service.js';
import { OrderActionPort, OrderCanceller, WorkerFacade } from './workers.js';

function makeCanceller(dep: any) {
  return class {
    cancel(orderId: string) {
      return dep.update({ where: { id: orderId }, data: { status: OrderStatus.CANCELLED } });
    }
  };
}

@Controller('orders')
export class OrdersController {
  private readonly logger = new Logger(OrderCanceller.name);

  constructor(
    private readonly prisma: PrismaService,
    private readonly hooks: HooksService,
    private readonly action: OrderActionPort,
  ) {}

  // Visits OrderCanceller.cancel directly so report_unreached_sites cannot mask misses.
  @Post(':id/direct')
  async directCancel(@Param('id') id: string) {
    await OrderCanceller.cancel(id);
    await WorkerFacade.run(id);
  }

  // R1 CRITICAL-2: wrapped ClassExpression in object literal.
  @Post(':id/class-expr-wrapped')
  async classExprWrapped(@Param('id') id: string) {
    const d = this.prisma.order;
    const box: Record<string, any> = {};
    box.entry = {
      C: class {
        cancel(orderId: string) {
          return d.update({ where: { id: orderId }, data: { status: OrderStatus.CANCELLED } });
        }
      },
    };
    const inst = new box.entry.C();
    await inst.cancel(id);
  }

  // R1 CRITICAL-2: ClassExpression in OneOf + Object.assign.
  @Post(':id/class-expr-assign')
  async classExprAssign(@Param('id') id: string, @Query('flag') flag: boolean) {
    const d = this.prisma.order;
    const box: Record<string, any> = {};
    const C = flag
      ? class {
          cancel(orderId: string) {
            return d.update({ where: { id: orderId }, data: { status: OrderStatus.CANCELLED } });
          }
        }
      : class {};
    Object.assign(box, { C });
    const inst = new box.C();
    await inst.cancel(id);
  }

  // R1 CRITICAL-2 (factory reuse): clean call first, then DB-capturing call.
  @Post(':id/class-expr-factory')
  async classExprFactory(@Param('id') id: string) {
    const CleanC = makeCanceller({ update: () => null });
    void CleanC;
    const box: Record<string, any> = {};
    box.C = makeCanceller(this.prisma.order);
    const inst = new box.C();
    await inst.cancel(id);
  }

  // R1 CRITICAL-3a: void hook with no this.prisma.* call.
  @Post(':id/table-only')
  tableOnly(@Param('id') id: string) {
    void this.hooks.dynamicClassTableOnly(id);
  }

  // R1 CRITICAL-3a: inlined void hook with benign callback.
  @Post(':id/table-with-cb')
  tableWithCb(@Param('id') id: string) {
    void this.hooks.dynamicClassTableOnly(id, () => {});
  }

  // R1 CRITICAL-3a: direct await outside void.
  @Post(':id/table-awaited')
  async tableAwaited(@Param('id') id: string) {
    await this.hooks.dynamicClassTableOnly(id);
  }

  // R1 CRITICAL-3a: static facade constructing an instance-only DB worker inside timer.
  @Post(':id/worker-facade-timer')
  workerFacadeTimer(@Param('id') id: string) {
    setTimeout(() => {
      void WorkerFacade.run(id);
    }, 0);
  }

  // R1 CRITICAL-3b: Value::Unresolved port whose implementation calls static DB class.
  @Post(':id/unresolved-port')
  async unresolvedPort(@Param('id') id: string) {
    await this.action.execute(id);
  }

  // Reading OrderCanceller.name (no static `name` member) must stay clean.
  @Get('label')
  label() {
    this.logger.log(OrderCanceller.name);
    return { name: OrderCanceller.name };
  }
}
"#,
    )
    .expect("orders.controller");

    let ir = anabasis::extract(root).expect("extract");

    for proc_name in [
        "OrdersController.classExprWrapped",
        "OrdersController.classExprAssign",
        "OrdersController.classExprFactory",
        "OrdersController.tableOnly",
        "OrdersController.tableWithCb",
        "OrdersController.tableAwaited",
        "OrdersController.workerFacadeTimer",
        "OrdersController.unresolvedPort",
    ] {
        let ops = process_ops(&ir, proc_name);
        assert!(
            ops.iter().any(|o| o == "havoc:Order:*"),
            "{proc_name} must fail closed to havoc:Order:*, got: {ops:?}"
        );
    }

    let label_ops = maybe_process_ops(&ir, "OrdersController.label");
    assert!(
        label_ops.is_empty(),
        "OrderCanceller.name read must stay clean with zero havoc, got: {label_ops:?}"
    );
}

#[test]
fn detached_summary_dynamic_this_field_db_write_propagates_to_alias() {
    let dir = common::TempDir::new("issue-205-this-field-dynamic-db");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    fs::write(
        root.join("src/hooks.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { getExternalBag } from 'external-bag';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class HooksService {
  bag: Record<string, any> = getExternalBag();

  constructor(private readonly prisma: PrismaService) {}

  async stashOnThisFieldDynamic(id: string, key: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'dyn' } });
    this.bag[key] = this.prisma.order;
  }
}
"#,
    )
    .expect("hooks");

    let controller_src = r#"
import { Controller, Param, Post, Query } from '@nestjs/common';
import { getExternalBag } from 'external-bag';
import { OrderStatus } from './generated/prisma/enums.js';
import { HooksService } from './hooks.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly hooks: HooksService) {}

  @Post(':id/dyn-write')
  dynWrite(@Param('id') id: string, @Query('k') key: string) {
    void this.hooks.stashOnThisFieldDynamic(id, key);
  }

  @Post(':id/dyn-read')
  async dynRead(@Param('id') id: string, @Query('k') key: string) {
    const ext = getExternalBag();
    await ext[key].update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: dyn-read
  }
}
"#;
    fs::write(root.join("src/orders.controller.ts"), controller_src).expect("orders.controller");

    let ir = anabasis::extract(root).expect("extract");
    let want_line = line_of(controller_src, "// line: dyn-read");
    let lines = process_havoc_lines(&ir, "OrdersController.dynRead");
    assert!(
        lines.contains(&want_line),
        "OrdersController.dynRead must emit havoc at `// line: dyn-read` (line {want_line}), got lines: {lines:?}"
    );
}

#[test]
fn instance_db_class_dynamic_new_and_nested_scan_stay_sound() {
    // R2 Finding 1: constructing an instance-only DB ClassDeclaration via
    // dynamic table/array/box/Map lookup outside `void` or nested `new` inside
    // a callback must fail closed without poisoning unrelated controllers.
    let dir = common::TempDir::new("issue-205-r2-instance-class-new");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    fs::write(
        root.join("src/workers.ts"),
        r#"
import { PrismaClient } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';

const rawDb = new PrismaClient();

export class CancelWorker {
  async run(id: string) {
    await rawDb.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}

export class NoopWorker {
  async run(_id: string) {}
}

export const WORKER_TABLE = { noop: NoopWorker, cancel: CancelWorker };
export const WORKER_LIST = [NoopWorker, CancelWorker];
export const NESTED = { inner: { CancelWorker } };
"#,
    )
    .expect("workers");

    fs::write(
        root.join("src/orders.controller.ts"),
        r#"
import { Controller, Get, Param, Post, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { checkDependencies } from 'external-health';
import { CancelWorker, NESTED, WORKER_LIST, WORKER_TABLE } from './workers.js';

@Controller('orders')
export class OrdersController {
  @Post(':id/direct')
  async direct(@Param('id') id: string) {
    await new CancelWorker().run(id);
  }

  @Post(':id/by-table')
  async byTable(@Param('id') id: string) {
    const body = (await (await fetch('https://hooks.invalid/a')).json()) as { action: string };
    const WorkerCtor = (WORKER_TABLE as any)[body.action];
    await new WorkerCtor().run(id);
  }

  @Post(':id/by-array')
  async byArray(@Param('id') id: string) {
    const body = (await (await fetch('https://hooks.invalid/a')).json()) as { idx: number };
    const WorkerCtor = WORKER_LIST[body.idx];
    await new WorkerCtor().run(id);
  }

  @Post(':id/by-box')
  async byBox(@Param('id') id: string) {
    const box: Record<string, any> = {};
    box.C = CancelWorker;
    await new box.C().run(id);
  }

  @Post(':id/by-map-ctor')
  async byMapCtor(@Param('id') id: string) {
    const m = new Map<string, any>([['cancel', CancelWorker]]);
    const C = m.get('cancel');
    await new C().run(id);
  }

  @Post(':id/by-map-set')
  async byMapSet(@Param('id') id: string) {
    const m = new Map<string, any>();
    m.set('cancel', CancelWorker);
    const C = m.get('cancel');
    await new C().run(id);
  }

  @Post(':id/nested-timer')
  nestedTimer(@Param('id') id: string) {
    setTimeout(() => {
      void new NESTED.inner.CancelWorker().run(id);
    }, 0);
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
"#,
    )
    .expect("orders.controller");

    let ir = anabasis::extract(root).expect("extract");

    for proc_name in [
        "OrdersController.byTable",
        "OrdersController.byArray",
        "OrdersController.byBox",
        "OrdersController.byMapCtor",
        "OrdersController.byMapSet",
        "OrdersController.nestedTimer",
    ] {
        let ops = process_ops(&ir, proc_name);
        assert!(
            ops.iter().any(|o| o == "havoc:Order:*"),
            "{proc_name} must fail closed to havoc:Order:*, got: {ops:?}"
        );
    }

    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must remain completely clean, got: {health_ops:?}"
    );
}

#[test]
fn detached_summary_reaching_mutator_and_escaped_mutables_propagate_soundly() {
    // R2 Finding 2: detached void summaries attaching local mutables via
    // reaching receivers (`ext.push(local)`), library methods (`lodash.merge`),
    // global/field arrays (`globalArr.push`, `this.items.push`), external
    // caches (`externalCache.put`), constructors (`new ExternalLinker`), and
    // module-level unknown bags must still propagate genuine DB writes.
    let dir = common::TempDir::new("issue-205-r2-escaped-mutables");
    let root = &dir.0;
    fs::create_dir_all(root.join("prisma")).expect("prisma dir");
    fs::create_dir_all(root.join("src")).expect("src dir");

    fs::write(root.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(root.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(root.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");

    fs::write(
        root.join("src/hooks.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { externalCache } from 'external-cache';
import { getExternalBag } from 'external-bag';
import { ExternalLinker } from 'external-linker';
import { lodash } from 'external-lodash';
import { PrismaService } from './prisma.service.js';

export const globalArr: any[] = [];
const moduleBag = getExternalBag();

@Injectable()
export class HooksService {
  items: any[] = [];

  constructor(private readonly prisma: PrismaService) {}

  async stashExtPushAfterDb(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'ext-push' } });
    const ext = getExternalBag();
    ext.firstDb = this.prisma.order;
    const local: Record<string, any> = {};
    ext.push(local);
    local.secondDb = this.prisma.order;
  }

  async stashViaLibMethod(id: string, box: Record<string, any>) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'lib' } });
    const local: Record<string, any> = {};
    lodash.merge(box, { sub: local });
    local.libDb = this.prisma.order;
  }

  async stashViaGlobalPush(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'gpush' } });
    const local: Record<string, any> = {};
    globalArr.push(local);
    this.items.push(local);
    externalCache.put('k', local);
    local.pushedDb = this.prisma.order;
  }

  async stashViaExternalNew(id: string, box: Record<string, any>) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'new-linker' } });
    const local: Record<string, any> = {};
    new ExternalLinker(box, local);
    local.linkerDb = this.prisma.order;
  }

  async stashOnModuleBag(id: string) {
    await this.prisma.auditLog.create({ data: { orderId: id, detail: 'mod-bag' } });
    moduleBag.modBagDb = this.prisma.order;
  }
}
"#,
    )
    .expect("hooks");

    let controller_src = r#"
import { Body, Controller, Get, Param, Post, Res } from '@nestjs/common';
import type { FastifyReply } from 'fastify';
import { externalCache } from 'external-cache';
import { getExternalBag } from 'external-bag';
import { checkDependencies } from 'external-health';
import { OrderStatus } from './generated/prisma/enums.js';
import { globalArr, HooksService } from './hooks.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly hooks: HooksService) {}

  @Post(':id/write-all')
  writeAll(@Param('id') id: string, @Body() req: Record<string, any>) {
    void this.hooks.stashExtPushAfterDb(id);
    void this.hooks.stashViaLibMethod(id, req);
    void this.hooks.stashViaGlobalPush(id);
    void this.hooks.stashViaExternalNew(id, req);
    void this.hooks.stashOnModuleBag(id);
  }

  @Post(':id/read-ext')
  async readExt(@Param('id') id: string) {
    const ext = getExternalBag();
    await ext[0].secondDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read-ext
  }

  @Post(':id/read-global-push')
  async readGlobalPush(@Param('id') id: string) {
    await globalArr[0].pushedDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read-global-arr
    await this.hooks.items[0].pushedDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read-items
    await externalCache.get('k').pushedDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read-cache
  }

  @Post(':id/lib-merge')
  async libMerge(@Param('id') id: string, @Body() req: Record<string, any>) {
    void this.hooks.stashViaLibMethod(id, req);
    await req.sub.libDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read-lib
  }

  @Post(':id/linker-new')
  async linkerNew(@Param('id') id: string, @Body() req: Record<string, any>) {
    void this.hooks.stashViaExternalNew(id, req);
    await req.sub.linkerDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read-linker
  }

  @Post(':id/read-mod-bag')
  async readModBag(@Param('id') id: string) {
    await getExternalBag().modBagDb.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // line: read-mod-bag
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

    for (proc_name, marker) in [
        ("OrdersController.readExt", "// line: read-ext"),
        (
            "OrdersController.readGlobalPush",
            "// line: read-global-arr",
        ),
        ("OrdersController.readGlobalPush", "// line: read-items"),
        ("OrdersController.readGlobalPush", "// line: read-cache"),
        ("OrdersController.libMerge", "// line: read-lib"),
        ("OrdersController.linkerNew", "// line: read-linker"),
        ("OrdersController.readModBag", "// line: read-mod-bag"),
    ] {
        let want_line = line_of(controller_src, marker);
        let lines = process_havoc_lines(&ir, proc_name);
        assert!(
            lines.contains(&want_line),
            "{proc_name} must emit havoc at `{marker}` (line {want_line}), got lines: {lines:?}"
        );
    }

    let health_ops = maybe_process_ops(&ir, "HealthController.getDependencies");
    assert!(
        health_ops.is_empty(),
        "HealthController must remain clean when named DB props are written, got: {health_ops:?}"
    );
}
