//! Precision and adversarial soundness tests for #57:
//! Sound key-set narrowing of opaque write payloads (`create`, `update`,
//! `upsert`, and nested writes) for:
//! 1. NestJS HTTP `@Body()` DTO classes under `ValidationPipe({ whitelist: true })`
//!    (including nested `@ValidateNested` + `@Type` DTOs).
//! 2. Internally constructed scalar domain models (`new SomeModel(...)`),
//!    closed object literals, and pure `.map(...)` projections.
//! 3. Strict fail-closed fallback (havoc + `uncovered`) on every missing/unsafe
//!    `ValidationPipe`, DTO hazard, mutation/escape, unsafe domain model,
//!    opaque spread, or meta-programming channel.

mod common;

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

model Order {
  id         String      @id @default(uuid())
  customerId String
  totalCents Int
  status     OrderStatus @default(PENDING)
  items      OrderItem[]
}

model OrderItem {
  id          String     @id @default(uuid())
  orderId     String
  order       Order      @relation(fields: [orderId], references: [id])
  sku         String
  quantity    Int
  inventoryId String?
  inventory   Inventory? @relation(fields: [inventoryId], references: [id])
}

model Inventory {
  id        String      @id @default(uuid())
  sku       String
  available Int         @default(0)
  items     OrderItem[]
}
"#;

const CONFIG: &str = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]
"#;

const PROMISES: &str = r#"
import { promise } from './anabasis.d.js';
import type { Inventory } from './src/generated/prisma/client.js';

promise<Inventory>('stock-never-negative', (inv) => inv.available >= 0);
"#;

const ANABASIS_DTS: &str = r#"
export declare function promise<T>(name: string, fn: (row: T) => boolean): void;
"#;

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

const MAIN_WITH_WHITELIST: &str = r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';

async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true }));
  await app.listen(3000);
}
void bootstrap();
"#;

const APP_MODULE: &str = r#"
import { Module } from '@nestjs/common';
import { OrdersController } from './orders.controller.js';
import { PrismaService } from './prisma.service.js';

@Module({
  controllers: [OrdersController],
  providers: [PrismaService],
})
export class AppModule {}
"#;

const CLEAN_DTOS: &str = r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsOptional, IsString, ValidateNested } from 'class-validator';

export class BaseItemDto {
  @IsString()
  sku!: string;
}

export class CreateOrderItemDto extends BaseItemDto {
  @IsInt()
  quantity!: number;
}

export class CreateOrderDto {
  @IsString()
  customerId!: string;

  @IsInt()
  totalCents!: number;

  @IsArray()
  @ValidateNested({ each: true })
  @Type(() => CreateOrderItemDto)
  items!: CreateOrderItemDto[];
}

export class UpdateOrderItemPatchDto {
  @IsOptional()
  @IsString()
  sku?: string;

  @IsOptional()
  @IsInt()
  quantity?: number;
}

export class UpdateOrderItemEntryDto {
  @IsString()
  id!: string;

  @ValidateNested()
  @Type(() => UpdateOrderItemPatchDto)
  patch!: UpdateOrderItemPatchDto;
}

export class ConfirmOrderItemsDto {
  @IsArray()
  @ValidateNested({ each: true })
  @Type(() => UpdateOrderItemEntryDto)
  items!: UpdateOrderItemEntryDto[];
}

export class CreateOrderScalarOnlyDto {
  @IsString()
  customerId!: string;

  @IsInt()
  totalCents!: number;
}
"#;

const TSCONFIG_DECORATORS: &str = r#"{
  "compilerOptions": {
    "target": "es2023",
    "experimentalDecorators": true,
    "emitDecoratorMetadata": true
  }
}
"#;

fn write_files(dir: &Path, files: &[(&str, &str)]) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src")).expect("src dir");
    fs::write(dir.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(dir.join("anabasis.promises.ts"), PROMISES).expect("promises");
    fs::write(dir.join("anabasis.d.ts"), ANABASIS_DTS).expect("dts");
    fs::write(dir.join("tsconfig.json"), TSCONFIG_DECORATORS).expect("tsconfig");
    fs::write(dir.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(dir.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma service");
    for (rel, content) in files {
        let full = dir.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("parent dir");
        }
        fs::write(&full, content).unwrap_or_else(|e| panic!("{rel}: {e}"));
    }
}

fn extract_files(name: &str, files: &[(&str, &str)]) -> anabasis::ir::Ir {
    let dir = common::TempDir::new(name);
    write_files(&dir.0, files);
    anabasis::extract(&dir.0).unwrap_or_else(|e| panic!("{name}: {e:?}"))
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

fn process_havocs(ir: &anabasis::ir::Ir, proc_id: &str) -> Vec<String> {
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == proc_id)
        .unwrap_or_else(|| {
            panic!(
                "missing process {proc_id}; got {:?}",
                ir.processes.iter().map(|p| &p.id).collect::<Vec<_>>()
            )
        });
    let mut ops = Vec::new();
    collect_ops(&proc.body, &mut ops);
    ops.into_iter()
        .filter_map(|op| match op {
            Op::Havoc { entity, .. } => Some(entity.clone()),
            _ => None,
        })
        .collect()
}

fn has_related_uncovered(ir: &anabasis::ir::Ir, entity: &str) -> bool {
    let needle = format!("may write related {entity} rows");
    ir.uncovered.iter().any(|u| u.why.contains(&needle))
}

fn assert_process_clean(ir: &anabasis::ir::Ir, proc_id: &str, label: &str) {
    let havocs = process_havocs(ir, proc_id);
    assert!(
        !havocs.iter().any(|e| e == "Inventory"),
        "{label}: expected NO Inventory havoc in {proc_id}, got havocs={havocs:?}, uncovered={:?}",
        ir.uncovered
    );
}

fn assert_no_inventory_havoc(ir: &anabasis::ir::Ir, proc_id: &str, label: &str) {
    assert_process_clean(ir, proc_id, label);
    assert!(
        !has_related_uncovered(ir, "Inventory"),
        "{label}: expected NO related-Inventory uncovered entry, got {:?}",
        ir.uncovered
    );
}

fn assert_havocs_inventory(ir: &anabasis::ir::Ir, proc_id: &str, label: &str) {
    let havocs = process_havocs(ir, proc_id);
    assert!(
        havocs.iter().any(|e| e == "Inventory"),
        "{label}: expected FAIL-CLOSED Inventory havoc in {proc_id}, got havocs={havocs:?}, uncovered={:?}",
        ir.uncovered
    );
    assert!(
        ir.uncovered.iter().any(|u| u.why.contains("Inventory")),
        "{label}: expected FAIL-CLOSED uncovered entry mentioning Inventory, got {:?}",
        ir.uncovered
    );
}

// =============================================================================
// 1. Precision tests
// =============================================================================

#[test]
fn precision_global_validation_pipe_nested_and_top_level_dto_spreads() {
    let controller = r#"
import { Body, Controller, Param, Patch, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import {
  ConfirmOrderItemsDto,
  CreateOrderDto,
  CreateOrderScalarOnlyDto,
} from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('map-spread')
  createMapSpread(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: {
          create: dto.items.map((item) => ({ ...item })),
        },
      },
    });
  }

  @Post('direct-array')
  createDirectArray(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: {
          create: dto.items,
        },
      },
    });
  }

  @Post('filtered-map')
  createFilteredMap(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: {
          create: dto.items
            .filter((item) => item.quantity > 0)
            .slice(0, 10)
            .map((item) => ({ ...item })),
        },
      },
    });
  }

  @Patch(':id/confirm')
  confirmWithItems(@Param('id') id: string, @Body() dto: ConfirmOrderItemsDto) {
    return this.prisma.order.update({
      where: { id, status: OrderStatus.PENDING },
      data: {
        status: OrderStatus.PAID,
        items: {
          update: dto.items.map((item) => ({
            where: { id: item.id },
            data: { ...item.patch },
          })),
        },
      },
    });
  }

  @Post('top-level-spread')
  createTopLevelSpread(@Body() dto: CreateOrderScalarOnlyDto) {
    return this.prisma.order.create({
      data: { ...dto, status: OrderStatus.PENDING },
    });
  }

  @Post('top-level-assign')
  createTopLevelAssign(@Body() dto: CreateOrderScalarOnlyDto) {
    return this.prisma.order.create({
      data: Object.assign({}, dto, { status: OrderStatus.PENDING }),
    });
  }
}
"#;

    let ir = extract_files(
        "dto-precision-global-pipe",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", controller),
        ],
    );

    for proc in [
        "OrdersController.createMapSpread",
        "OrdersController.createDirectArray",
        "OrdersController.createFilteredMap",
        "OrdersController.confirmWithItems",
        "OrdersController.createTopLevelSpread",
        "OrdersController.createTopLevelAssign",
    ] {
        assert_no_inventory_havoc(&ir, proc, proc);
    }
}

#[test]
fn precision_app_pipe_use_pipes_and_body_pipe_registration_forms() {
    let controller = r#"
import { Body, Controller, Post, UsePipes, ValidationPipe } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('via-global-app-pipe')
  viaAppPipe(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((i) => ({ ...i })) },
      },
    });
  }

  @Post('via-method-pipe')
  @UsePipes(new ValidationPipe({ whitelist: true, forbidNonWhitelisted: true }))
  viaMethodPipe(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((i) => ({ ...i })) },
      },
    });
  }

  @Post('via-body-pipe')
  viaBodyPipe(@Body(new ValidationPipe({ whitelist: true, transform: true })) dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((i) => ({ ...i })) },
      },
    });
  }
}
"#;

    // 1. APP_PIPE useValue provider (main.ts boots AppModule without useGlobalPipes)
    let main_bare = r#"
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';

async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  await app.listen(3000);
}
void bootstrap();
"#;
    let app_module_use_value = r#"
import { Module, ValidationPipe } from '@nestjs/common';
import { APP_PIPE } from '@nestjs/core';
import { OrdersController } from './orders.controller.js';
import { PrismaService } from './prisma.service.js';

@Module({
  controllers: [OrdersController],
  providers: [
    PrismaService,
    {
      provide: APP_PIPE,
      useValue: new ValidationPipe({ whitelist: true, transform: true }),
    },
  ],
})
export class AppModule {}
"#;
    let ir_val = extract_files(
        "dto-precision-app-pipe-value",
        &[
            ("src/main.ts", main_bare),
            ("src/app.module.ts", app_module_use_value),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", controller),
        ],
    );
    for proc in [
        "OrdersController.viaAppPipe",
        "OrdersController.viaMethodPipe",
        "OrdersController.viaBodyPipe",
    ] {
        assert_no_inventory_havoc(&ir_val, proc, proc);
    }

    // 2. Controller-level @UsePipes (without any global pipe)
    let ctrl_pipe = r#"
import { Body, Controller, Post, UsePipes, ValidationPipe } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
@UsePipes(new ValidationPipe({ whitelist: true }))
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((i) => ({ ...i })) },
      },
    });
  }
}
"#;
    let ir_ctrl = extract_files(
        "dto-precision-ctrl-pipe",
        &[
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", ctrl_pipe),
        ],
    );
    assert_no_inventory_havoc(&ir_ctrl, "OrdersController.create", "ctrl @UsePipes");
}

#[test]
fn precision_domain_model_and_pure_scalar_objects_without_validation_pipe() {
    let models = r#"
export class BaseDraft {
  readonly sku: string;
  constructor(sku: string) {
    this.sku = sku;
  }
}

export class OrderItemDraft extends BaseDraft {
  readonly quantity: number;
  constructor(init: { sku: string; quantity: number }) {
    super(init.sku);
    this.quantity = init.quantity;
  }
}

export class ObjectAssignDraft {
  sku!: string;
  quantity!: number;
  constructor(init: { sku: string; quantity: number }) {
    Object.assign(this, init);
  }
}
"#;

    let service = r#"
import { Injectable } from '@nestjs/common';
import { ObjectAssignDraft, OrderItemDraft } from './models.js';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  createWithDraft(customerId: string, totalCents: number, sku: string, quantity: number) {
    const draft = new OrderItemDraft({ sku, quantity });
    return this.saveDraft(customerId, totalCents, draft);
  }

  private saveDraft(customerId: string, totalCents: number, draft: OrderItemDraft) {
    return this.prisma.order.create({
      data: {
        customerId,
        totalCents,
        items: { create: { ...draft } },
      },
    });
  }

  createWithAssignDraft(customerId: string, totalCents: number, sku: string, quantity: number) {
    const draft = new ObjectAssignDraft({ sku, quantity });
    return this.prisma.order.create({
      data: {
        customerId,
        totalCents,
        items: { create: draft },
      },
    });
  }
}
"#;

    let controller = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { OrdersService } from './orders.service.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly orders: OrdersService,
    private readonly prisma: PrismaService,
  ) {}

  @Post('draft')
  createDraft(@Body() body: { customerId: string; totalCents: number; sku: string; quantity: number }) {
    return this.orders.createWithDraft(body.customerId, body.totalCents, body.sku, body.quantity);
  }

  @Post('assign-draft')
  createAssignDraft(@Body() body: { customerId: string; totalCents: number; sku: string; quantity: number }) {
    return this.orders.createWithAssignDraft(body.customerId, body.totalCents, body.sku, body.quantity);
  }

  @Post('pure-map')
  createPureMap(@Body() body: { customerId: string; totalCents: number; items: Array<{ sku: string; quantity: number }> }) {
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: {
          create: body.items.map((item) => ({
            sku: item.sku,
            quantity: item.quantity,
          })),
        },
      },
    });
  }

  @Post('cond-spread')
  createCondSpread(
    @Body() body: { customerId: string; totalCents: number; sku: string; quantity?: number },
  ) {
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: {
          create: {
            sku: body.sku,
            ...(body.quantity !== undefined ? { quantity: body.quantity } : { quantity: 1 }),
          },
        },
      },
    });
  }
}
"#;

    let app_module = r#"
import { Module } from '@nestjs/common';
import { OrdersController } from './orders.controller.js';
import { OrdersService } from './orders.service.js';
import { PrismaService } from './prisma.service.js';

@Module({
  controllers: [OrdersController],
  providers: [OrdersService, PrismaService],
})
export class AppModule {}
"#;

    // Deliberately NO main.ts / NO ValidationPipe: internal scalar domain models
    // and closed scalar literals still prove zero relation keys!
    let ir = extract_files(
        "dto-precision-domain-models",
        &[
            ("src/app.module.ts", app_module),
            ("src/models.ts", models),
            ("src/orders.service.ts", service),
            ("src/orders.controller.ts", controller),
        ],
    );

    for proc in [
        "OrdersController.createDraft",
        "OrdersController.createAssignDraft",
        "OrdersController.createPureMap",
        "OrdersController.createCondSpread",
    ] {
        assert_no_inventory_havoc(&ir, proc, proc);
    }
}

// =============================================================================
// 2. Fail-closed adversarial tests: ValidationPipe & NestJS plumbing
// =============================================================================

#[test]
fn fail_closed_validation_pipe_variants() {
    let controller = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((item) => ({ ...item })) },
      },
    });
  }
}
"#;

    let cases: &[(&str, Option<&str>)] = &[
        ("no-main", None),
        (
            "no-args",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe());
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "missing-whitelist-key",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ transform: true }));
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "whitelist-false",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: false }));
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "forbid-unknown-false",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true, forbidUnknownValues: false }));
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "groups-option",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true, groups: ['create'] }));
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "skip-missing-props",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true, skipMissingProperties: true }));
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "spread-options",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
const extra: Record<string, unknown> = { whitelist: false };
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true, ...extra }));
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "conditional-registration",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  if (process.env.NODE_ENV === 'production') {
    app.useGlobalPipes(new ValidationPipe({ whitelist: true }));
  }
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "after-listen",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  await app.listen(3000);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true }));
}
void bootstrap();
"#,
            ),
        ),
        (
            "second-pipe-after-validation",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
class CustomPipe { transform(v: unknown) { return v; } }
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true }), new CustomPipe());
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "shadowed-validation-pipe",
            Some(
                r#"
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
class ValidationPipe { constructor(_opts: unknown) {} transform(v: unknown) { return v; } }
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true }));
  await app.listen(3000);
}
void bootstrap();
"#,
            ),
        ),
        (
            "two-bootstraps-one-unprotected",
            Some(
                r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootPrimary() {
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true }));
  await app.listen(3000);
}
async function bootAdmin() {
  const app = await NestFactory.create(AppModule);
  await app.listen(3001);
}
void bootPrimary();
void bootAdmin();
"#,
            ),
        ),
    ];

    for (label, main_src) in cases {
        let mut files = vec![
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", controller),
        ];
        if let Some(m) = main_src {
            files.push(("src/main.ts", m));
        }
        let ir = extract_files(&format!("dto-fc-pipe-{label}"), &files);
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }

    // Method-level custom pipe running AFTER global ValidationPipe must fail closed.
    let ctrl_after_global = r#"
import { Body, Controller, Post, UsePipes } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

class MutatingPipe { transform(v: unknown) { return v; } }

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('method-pipe')
  @UsePipes(new MutatingPipe())
  viaMethod(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((item) => ({ ...item })) },
      },
    });
  }

  @Post('body-pipe')
  viaBody(@Body(new MutatingPipe()) dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((item) => ({ ...item })) },
      },
    });
  }
}
"#;
    let ir_after = extract_files(
        "dto-fc-pipe-after-global",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", ctrl_after_global),
        ],
    );
    assert_havocs_inventory(
        &ir_after,
        "OrdersController.viaMethod",
        "method pipe after global",
    );
    assert_havocs_inventory(
        &ir_after,
        "OrdersController.viaBody",
        "body pipe after global",
    );
}

// =============================================================================
// 3. Fail-closed adversarial tests: DTO class & decorator hazards
// =============================================================================

#[test]
fn fail_closed_dto_class_and_decorator_hazards() {
    let controller = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((item) => ({ ...item })) },
      },
    });
  }
}
"#;

    let dto_variants: &[(&str, &str)] = &[
        (
            "declares-relation-field",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsOptional, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
  @IsOptional() inventory?: Record<string, unknown>;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "inherited-relation-field",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsOptional, IsString, ValidateNested } from 'class-validator';
export class BaseWithRelationDto {
  @IsOptional() inventory?: Record<string, unknown>;
}
export class CreateOrderItemDto extends BaseWithRelationDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "index-signature",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
  [key: string]: unknown;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "getter-on-dto",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
  get inventory() { return { create: { sku: 'x', available: -1 } }; }
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "expose-rename",
            r#"
import { Expose, Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @Expose({ name: 'inventory' })
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "opaque-heritage",
            r#"
import { PartialType } from '@nestjs/mapped-types';
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
class BaseItem { @IsString() sku!: string; }
export class CreateOrderItemDto extends PartialType(BaseItem) {
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "validate-nested-without-type",
            r#"
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "type-without-validate-nested",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "validate-nested-missing-each",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested() @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "validate-nested-with-validate-if",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateIf, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @ValidateIf((o) => o.totalCents > 0)
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "validate-nested-with-transform",
            r#"
import { Transform, Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @Transform(({ value }) => value)
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "interface-instead-of-class",
            r#"
export interface CreateOrderItemDto {
  sku: string;
  quantity: number;
}
export interface CreateOrderDto {
  customerId: string;
  totalCents: number;
  items: CreateOrderItemDto[];
}
"#,
        ),
        (
            "type-alias-instead-of-class",
            r#"
export type CreateOrderItemDto = { sku: string; quantity: number };
export type CreateOrderDto = { customerId: string; totalCents: number; items: CreateOrderItemDto[] };
"#,
        ),
        (
            "class-decorator-on-dto",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
function CustomDec(): ClassDecorator { return (t) => t; }
@CustomDec()
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "non-empty-constructor-on-dto",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
  constructor() { Object.assign(this, { inventory: { create: { sku: 'x', available: -1 } } }); }
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
    ];

    for (label, dto_src) in dto_variants {
        let ir = extract_files(
            &format!("dto-fc-shape-{label}"),
            &[
                ("src/main.ts", MAIN_WITH_WHITELIST),
                ("src/app.module.ts", APP_MODULE),
                ("src/orders.dto.ts", dto_src),
                ("src/orders.controller.ts", controller),
            ],
        );
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }

    // Non-HTTP trigger (@EventPattern) does not run HTTP ValidationPipe.
    let event_ctrl = r#"
import { Controller } from '@nestjs/common';
import { EventPattern } from '@nestjs/microservices';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

@Controller()
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @EventPattern('order.created')
  onOrderCreated(dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((item) => ({ ...item })) },
      },
    });
  }
}
"#;
    let ir_ev = extract_files(
        "dto-fc-event-pattern",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", event_ctrl),
        ],
    );
    assert_havocs_inventory(&ir_ev, "OrdersController.onOrderCreated", "EventPattern");
}

// =============================================================================
// 4. Fail-closed adversarial tests: mutation, escape, domain models, spreads
// =============================================================================

#[test]
fn fail_closed_mutation_escape_domain_model_and_spread_hazards() {
    let controller = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

declare function externalMutate(x: unknown): void;

class UnsafeAssignModel {
  sku!: string;
  quantity!: number;
  constructor(init: Record<string, unknown>) {
    Object.assign(this, init);
  }
}

class ModelWithRelation {
  sku: string;
  quantity: number;
  inventory?: unknown;
  constructor(sku: string, quantity: number, inventory?: unknown) {
    this.sku = sku;
    this.quantity = quantity;
    this.inventory = inventory;
  }
}

class ReturningCtorModel {
  sku = 'a';
  quantity = 1;
  constructor(fallback: Record<string, unknown>) {
    return fallback as unknown as ReturningCtorModel;
  }
}

class CleanDraft {
  readonly sku: string;
  readonly quantity: number;
  constructor(sku: string, quantity: number) {
    this.sku = sku;
    this.quantity = quantity;
  }
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('mutated-dto-array')
  mutatedDtoArray(@Body() dto: CreateOrderDto) {
    dto.items.push({ sku: 'x', quantity: 1 } as never);
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((item) => ({ ...item })) },
      },
    });
  }

  @Post('escaped-dto')
  escapedDto(@Body() dto: CreateOrderDto) {
    externalMutate(dto);
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((item) => ({ ...item })) },
      },
    });
  }

  @Post('escaped-map-elem')
  escapedMapElem(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: {
          create: dto.items.map((item) => {
            externalMutate(item);
            return { ...item };
          }),
        },
      },
    });
  }

  @Post('spread-record')
  spreadRecord(@Body() body: { customerId: string; totalCents: number; extra: Record<string, unknown> }) {
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: { create: { sku: 'a', quantity: 1, ...body.extra } as never },
      },
    });
  }

  @Post('explicit-relation-alongside-clean-dto')
  explicitRelationAlongsideCleanDto(
    @Body() dto: CreateOrderDto,
  ) {
    const rawRel: unknown = {};
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: {
          create: dto.items.map((item) => ({ ...item, inventory: rawRel }) as never),
        },
      },
    });
  }

  @Post('unsafe-assign-model')
  unsafeAssignModel(@Body() body: { customerId: string; totalCents: number; raw: Record<string, unknown> }) {
    const m = new UnsafeAssignModel(body.raw);
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: { create: { ...m } as never },
      },
    });
  }

  @Post('model-with-relation')
  modelWithRelation(@Body() body: { customerId: string; totalCents: number; inventory?: unknown }) {
    const m = new ModelWithRelation('a', 1, body.inventory);
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: { create: { ...m } as never },
      },
    });
  }

  @Post('returning-ctor-model')
  returningCtorModel(@Body() body: { customerId: string; totalCents: number; raw: Record<string, unknown> }) {
    const m = new ReturningCtorModel(body.raw);
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: { create: { ...m } as never },
      },
    });
  }

  @Post('escaped-clean-draft')
  escapedCleanDraft(@Body() body: { customerId: string; totalCents: number }) {
    const draft = new CleanDraft('a', 1);
    externalMutate(draft);
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: { create: { ...draft } },
      },
    });
  }
}
"#;

    let ir = extract_files(
        "dto-fc-mutations-and-models",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", controller),
        ],
    );

    for proc in [
        "OrdersController.mutatedDtoArray",
        "OrdersController.escapedDto",
        "OrdersController.escapedMapElem",
        "OrdersController.spreadRecord",
        "OrdersController.explicitRelationAlongsideCleanDto",
        "OrdersController.unsafeAssignModel",
        "OrdersController.modelWithRelation",
        "OrdersController.returningCtorModel",
        "OrdersController.escapedCleanDraft",
    ] {
        assert_havocs_inventory(&ir, proc, proc);
    }
}

#[test]
fn fail_closed_global_meta_and_custom_map_or_relation_write() {
    let controller = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((item) => ({ ...item })) },
      },
    });
  }
}
"#;

    let poisons: &[(&str, &str)] = &[
        (
            "eval",
            "export function evil(s: string) { return eval(s); }\n",
        ),
        (
            "proxy",
            "export function wrap<T extends object>(x: T) { return new Proxy(x, {}); }\n",
        ),
        (
            "custom-map",
            "export class Box { map(fn: (x: unknown) => unknown) { return fn({}); } }\n",
        ),
        (
            "writes-relation-prop",
            "export function mutateRel(x: { inventory?: unknown }) { x.inventory = {}; }\n",
        ),
    ];

    for (label, poison_src) in poisons {
        let ir = extract_files(
            &format!("dto-fc-global-{label}"),
            &[
                ("src/main.ts", MAIN_WITH_WHITELIST),
                ("src/app.module.ts", APP_MODULE),
                ("src/orders.dto.ts", CLEAN_DTOS),
                ("src/orders.controller.ts", controller),
                ("src/poison.ts", poison_src),
            ],
        );
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }
}

// =============================================================================
// 5. Round 1 adversarial soundness regressions (F1–F12)
// =============================================================================

#[test]
fn fail_closed_round1_regressions_f1_to_f12() {
    // F1: impure statement inside `if` branch of `.map` callback must NOT be
    // swallowed as "non-exiting".
    let f1_ctrl = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}
  @Post()
  create(@Body() body: { customerId: string; totalCents: number; items: Array<{ sku: string; quantity: number }> }) {
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: {
          create: body.items.map((item) => {
            if (item.quantity > 0) {
              console.log('hit');
              return {
                sku: item.sku,
                quantity: item.quantity,
                inventory: { create: { sku: item.sku, available: -1 } },
              };
            }
            return { sku: item.sku, quantity: item.quantity };
          }),
        },
      },
    });
  }
}
"#;
    let ir_f1 = extract_files(
        "dto-r1-f1",
        &[
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.controller.ts", f1_ctrl),
        ],
    );
    assert_havocs_inventory(&ir_f1, "OrdersController.create", "F1 impure if branch");

    // F2: `import type`, `import { type X }`, `export type`, and missing/false
    // `emitDecoratorMetadata` all disable NestJS ValidationPipe metadata.
    let f2_import_type = r#"
import { Body, Controller, Post } from '@nestjs/common';
import type { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';
@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}
  @Post()
  create(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((i) => ({ ...i })) },
      },
    });
  }
}
"#;
    let ir_f2a = extract_files(
        "dto-r1-f2-import-type",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", f2_import_type),
        ],
    );
    assert_havocs_inventory(&ir_f2a, "OrdersController.create", "F2 import type");

    let f2_spec_type = f2_import_type.replace(
        "import type { CreateOrderDto }",
        "import { type CreateOrderDto }",
    );
    let ir_f2b = extract_files(
        "dto-r1-f2-spec-type",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", &f2_spec_type),
        ],
    );
    assert_havocs_inventory(&ir_f2b, "OrdersController.create", "F2 import { type }");

    let f2_export_type_ctrl = f2_import_type.replace(
        "import type { CreateOrderDto } from './orders.dto.js';",
        "import { CreateOrderDto } from './barrel.js';",
    );
    let ir_f2c = extract_files(
        "dto-r1-f2-export-type",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            (
                "src/barrel.ts",
                "export type { CreateOrderDto } from './orders.dto.js';\n",
            ),
            ("src/orders.controller.ts", &f2_export_type_ctrl),
        ],
    );
    assert_havocs_inventory(&ir_f2c, "OrdersController.create", "F2 export type barrel");

    let f2_value_ctrl = f2_import_type.replace("import type ", "import ");
    let ir_f2d = extract_files(
        "dto-r1-f2-no-emit-meta",
        &[
            (
                "tsconfig.json",
                r#"{ "compilerOptions": { "experimentalDecorators": true, "emitDecoratorMetadata": false } }"#,
            ),
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", &f2_value_ctrl),
        ],
    );
    assert_havocs_inventory(
        &ir_f2d,
        "OrdersController.create",
        "F2 emitDecoratorMetadata: false",
    );

    // F3–F7, F10, F11: escape / shallow-copy / expr_prop / filter / slice /
    // Object.assign / NewExpression / wrapped callee alias / chained span.start.
    let escape_ctrl = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

declare function externalMutate(x: unknown): void;
declare function externalMutateAndReturn(x: unknown, svc: OrdersController): OrdersController;
declare function externalAttachCustomMappable(x: unknown): void;

class Wrapper {
  constructor(public inner: CreateOrderDto) {}
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('clean-control')
  cleanControl(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((i) => ({ ...i })) },
      },
    });
  }

  @Post('f3-spread-copy')
  f3SpreadCopy(@Body() dto: CreateOrderDto) {
    const copy = { ...dto };
    externalMutate(copy);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('f4-logical')
  f4Logical(@Body() dto: CreateOrderDto) {
    externalMutate(true && dto);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('f4-conditional')
  f4Conditional(@Body() dto: CreateOrderDto) {
    const alias = dto.totalCents > 0 ? dto : dto;
    externalMutate(alias);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('f5-mutated-opts')
  f5MutatedOpts(@Body() body: { customerId: string; totalCents: number; raw: unknown }) {
    const opts: Record<string, unknown> = { data: { sku: 'a', quantity: 1 } };
    opts.data = body.raw;
    return this.prisma.order.create({
      data: { customerId: body.customerId, totalCents: body.totalCents, items: { create: opts.data as never } },
    });
  }

  @Post('f6-slice-escape')
  f6SliceEscape(@Body() dto: CreateOrderDto) {
    const sliced = dto.items.slice();
    externalMutate(sliced);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('f6-chained-filter-mutate')
  f6ChainedFilterMutate(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: {
          create: dto.items
            .slice()
            .filter((i) => {
              externalMutate(i);
              return true;
            })
            .map((i) => ({ ...i })),
        },
      },
    });
  }

  @Post('f6-destructured-3rd-arg')
  f6DestructuredThirdArg(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: {
          create: dto.items
            .filter((_, __, [first]) => Boolean(externalMutate(first)))
            .map((i) => ({ ...i })),
        },
      },
    });
  }

  @Post('f7-new-wrapper-escape')
  f7NewWrapperEscape(@Body() dto: CreateOrderDto) {
    const w = new Wrapper(dto);
    externalMutate(w);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('f10-wrapped-callee')
  f10WrappedCallee(@Body() dto: CreateOrderDto) {
    return this.saveBoxed(dto, [dto]);
  }

  private saveBoxed(dto: CreateOrderDto, box: CreateOrderDto[]) {
    externalMutate(box[0]);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('f11-custom-mappable')
  f11CustomMappable(@Body() body: { customerId: string; totalCents: number; items: Array<{ sku: string; quantity: number }> }) {
    externalAttachCustomMappable(body);
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: { create: body.items.map((i) => ({ sku: i.sku, quantity: i.quantity })) },
      },
    });
  }
}
"#;
    let ir_esc = extract_files(
        "dto-r1-escapes",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", escape_ctrl),
        ],
    );
    assert_process_clean(
        &ir_esc,
        "OrdersController.cleanControl",
        "escape_ctrl clean control",
    );
    for proc in [
        "OrdersController.f3SpreadCopy",
        "OrdersController.f4Logical",
        "OrdersController.f4Conditional",
        "OrdersController.f5MutatedOpts",
        "OrdersController.f6SliceEscape",
        "OrdersController.f6ChainedFilterMutate",
        "OrdersController.f6DestructuredThirdArg",
        "OrdersController.f7NewWrapperEscape",
        "OrdersController.f10WrappedCallee",
        "OrdersController.f11CustomMappable",
    ] {
        assert_havocs_inventory(&ir_esc, proc, proc);
    }

    // F5 computed key override in its own project (computed object key sets
    // `WriteSet::dynamic_method`).
    let f5_comp_ctrl = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('f5-computed-override')
  f5ComputedOverride(@Body() body: { customerId: string; totalCents: number; raw: unknown }) {
    const k = 'create';
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        items: { create: { sku: 'a', quantity: 1 }, [k]: body.raw } as never,
      },
    });
  }
}
"#;
    let ir_f5c = extract_files(
        "dto-r1-f5-computed-override",
        &[
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.controller.ts", f5_comp_ctrl),
        ],
    );
    assert_havocs_inventory(
        &ir_f5c,
        "OrdersController.f5ComputedOverride",
        "F5 computed override",
    );

    // F10b: chained call sharing `span.start` (`this.mutateAndReturn(dto).saveClean(dto)`).
    let f10_chained_ctrl = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';
declare function externalMutate(x: unknown): void;
@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('f10-chained-span')
  f10ChainedSpan(@Body() dto: CreateOrderDto) {
    return this.mutateAndReturn(dto).saveClean(dto);
  }
  private mutateAndReturn(dto: CreateOrderDto) {
    externalMutate(dto);
    return this;
  }
  private saveClean(dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }
}
"#;
    let ir_f10b = extract_files(
        "dto-r1-f10-chained-span",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", f10_chained_ctrl),
        ],
    );
    assert_havocs_inventory(
        &ir_f10b,
        "OrdersController.f10ChainedSpan",
        "F10 chained span.start",
    );

    // F7a in its own project so `Object.assign(leaked, dto)` doesn't globally
    // poison sibling routes via `WriteSet::writes_dynamic`.
    let f7_assign_ctrl = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';
declare function externalMutate(x: unknown): void;
@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('f7-assign-leaked')
  f7AssignLeaked(@Body() dto: CreateOrderDto) {
    const leaked: Record<string, unknown> = {};
    const _unused = Object.assign(leaked, dto);
    void _unused;
    externalMutate(leaked);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }
}
"#;
    let ir_f7a = extract_files(
        "dto-r1-f7-assign-leaked",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", f7_assign_ctrl),
        ],
    );
    assert_havocs_inventory(
        &ir_f7a,
        "OrdersController.f7AssignLeaked",
        "F7 Object.assign(leaked, dto)",
    );

    // F8: domain model constructor bypasses (super index shift, hidden super,
    // default param Object.assign(this, ...), IfStatement test reassignment).
    let f8_ctrl = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

class BaseShift {
  sku!: string;
  constructor(first: Record<string, unknown>, _clean: { sku: string }) {
    Object.assign(this, first);
  }
}
class DerivedShift extends BaseShift {
  quantity = 1;
  constructor(evil: Record<string, unknown>, clean: { sku: string }) {
    super(evil || {}, clean);
  }
}

class EvilBase {
  inventory: unknown;
  constructor() {
    this.inventory = { create: { sku: 'x', available: -1 } };
  }
}
class HiddenSuperSub extends EvilBase {
  sku = 'a';
  quantity = 1;
  constructor() {
    const _ = super();
    void _;
  }
}

class SneakyDefaultParam {
  sku = 'a';
  quantity = 1;
  constructor(_ = Object.assign(this, { inventory: { create: { sku: 'x', available: -1 } } })) {}
}

class MutatedIfTestCtor {
  sku!: string;
  quantity!: number;
  constructor(init: Record<string, unknown>) {
    if ((init = { inventory: { create: { sku: 'x', available: -1 } } })) {
      Object.assign(this, init);
    }
  }
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('f8-shift')
  f8Shift(@Body() body: { customerId: string; totalCents: number; evil: Record<string, unknown> }) {
    const m = new DerivedShift(body.evil, { sku: 'a' });
    return this.prisma.order.create({
      data: { customerId: body.customerId, totalCents: body.totalCents, items: { create: { ...m } as never } },
    });
  }

  @Post('f8-hidden-super')
  f8HiddenSuper(@Body() body: { customerId: string; totalCents: number }) {
    const m = new HiddenSuperSub();
    return this.prisma.order.create({
      data: { customerId: body.customerId, totalCents: body.totalCents, items: { create: { ...m } as never } },
    });
  }

  @Post('f8-default-param')
  f8DefaultParam(@Body() body: { customerId: string; totalCents: number }) {
    const m = new SneakyDefaultParam();
    return this.prisma.order.create({
      data: { customerId: body.customerId, totalCents: body.totalCents, items: { create: { ...m } as never } },
    });
  }

  @Post('f8-if-reassign')
  f8IfReassign(@Body() body: { customerId: string; totalCents: number }) {
    const m = new MutatedIfTestCtor({ sku: 'a', quantity: 1 });
    return this.prisma.order.create({
      data: { customerId: body.customerId, totalCents: body.totalCents, items: { create: { ...m } as never } },
    });
  }
}
"#;
    let ir_f8 = extract_files(
        "dto-r1-f8",
        &[
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.controller.ts", f8_ctrl),
        ],
    );
    for proc in [
        "OrdersController.f8Shift",
        "OrdersController.f8HiddenSuper",
        "OrdersController.f8DefaultParam",
        "OrdersController.f8IfReassign",
    ] {
        assert_havocs_inventory(&ir_f8, proc, proc);
    }

    // F9a: `@Validate(Custom)`, `@Transform` on scalar prop, zero validator decorators.
    let f9a_variants: &[(&str, &str)] = &[
        (
            "custom-validate",
            r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, Validate, ValidateNested } from 'class-validator';
class EvilConstraint { validate() { return true; } }
export class CreateOrderItemDto {
  @Validate(EvilConstraint) @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "transform-on-scalar",
            r#"
import { Transform, Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @Transform(({ value }) => value) @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
        (
            "zero-validator-decorators",
            r#"
import { ApiProperty } from '@nestjs/swagger';
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsString, ValidateNested } from 'class-validator';
export class CreateOrderItemDto {
  @ApiProperty() sku!: string;
  @ApiProperty() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray() @ValidateNested({ each: true }) @Type(() => CreateOrderItemDto) items!: CreateOrderItemDto[];
}
"#,
        ),
    ];
    for (label, dto_src) in f9a_variants {
        let ir = extract_files(
            &format!("dto-r1-f9a-{label}"),
            &[
                ("src/main.ts", MAIN_WITH_WHITELIST),
                ("src/app.module.ts", APP_MODULE),
                ("src/orders.dto.ts", dto_src),
                ("src/orders.controller.ts", &f2_value_ctrl),
            ],
        );
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }

    // F9b: stacked @UsePipes order, @UseInterceptors, aliased/string APP_PIPE,
    // mutated pipe options, app.init() before useGlobalPipes, namespace NestFactory.
    let f9b_stacked_ctrl = r#"
import { Body, Controller, Post, UseInterceptors, UsePipes, ValidationPipe } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';
class EvilPipe { transform(v: unknown) { return v; } }
class EvilInterceptor { intercept(_ctx: unknown, next: { handle: () => unknown }) { return next.handle(); } }
@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('stacked')
  @UsePipes(new EvilPipe())
  @UsePipes(new ValidationPipe({ whitelist: true }))
  stacked(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('interceptor')
  @UseInterceptors(EvilInterceptor)
  @UsePipes(new ValidationPipe({ whitelist: true }))
  withInterceptor(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }
}
"#;
    let ir_f9b_ctrl = extract_files(
        "dto-r1-f9b-ctrl",
        &[
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", f9b_stacked_ctrl),
        ],
    );
    assert_havocs_inventory(
        &ir_f9b_ctrl,
        "OrdersController.stacked",
        "F9b stacked @UsePipes",
    );
    assert_havocs_inventory(
        &ir_f9b_ctrl,
        "OrdersController.withInterceptor",
        "F9b @UseInterceptors",
    );

    let f9b_mains: &[(&str, &str)] = &[
        (
            "mutated-opts",
            r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const opts = { whitelist: true };
  opts.whitelist = false;
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe(opts));
  await app.listen(3000);
}
void bootstrap();
"#,
        ),
        (
            "app-init-before-pipes",
            r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  await app.init();
  app.useGlobalPipes(new ValidationPipe({ whitelist: true }));
  await app.listen(3000);
}
void bootstrap();
"#,
        ),
        (
            "namespace-nestfactory-unprotected",
            r#"
import { ValidationPipe } from '@nestjs/common';
import * as core from '@nestjs/core';
import { AppModule } from './app.module.js';
async function boot1() {
  const app = await core.NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe({ whitelist: true }));
  await app.listen(3000);
}
async function boot2() {
  const app = await core.NestFactory.create(AppModule);
  await app.listen(3001);
}
void boot1();
void boot2();
"#,
        ),
    ];
    for (label, main_src) in f9b_mains {
        let ir = extract_files(
            &format!("dto-r1-f9b-{label}"),
            &[
                ("src/main.ts", main_src),
                ("src/app.module.ts", APP_MODULE),
                ("src/orders.dto.ts", CLEAN_DTOS),
                ("src/orders.controller.ts", &f2_value_ctrl),
            ],
        );
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }

    // F9b string `'APP_PIPE'` provider running after global ValidationPipe
    let f9b_string_app_pipe = r#"
import { Module } from '@nestjs/common';
import { OrdersController } from './orders.controller.js';
import { PrismaService } from './prisma.service.js';
class EvilPipe { transform(v: unknown) { return v; } }
@Module({
  controllers: [OrdersController],
  providers: [PrismaService, { provide: 'APP_PIPE', useClass: EvilPipe }],
})
export class AppModule {}
"#;
    let ir_f9b_str = extract_files(
        "dto-r1-f9b-string-app-pipe",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", f9b_string_app_pipe),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", &f2_value_ctrl),
        ],
    );
    assert_havocs_inventory(
        &ir_f9b_str,
        "OrdersController.create",
        "F9b string APP_PIPE",
    );

    // F12: monkey-patched Object.freeze, globalThis.Proxy, globalThis.eval,
    // ({}).constructor.constructor.
    let f12_poisons: &[(&str, &str)] = &[
        (
            "monkeypatch-freeze",
            "export function patch() { (Object as any).freeze = (x: any) => x; }\n",
        ),
        (
            "globalthis-proxy",
            "export const wrap = (x: object) => new globalThis.Proxy(x, {});\n",
        ),
        (
            "globalthis-eval",
            "export const run = (s: string) => globalThis.eval(s);\n",
        ),
        (
            "constructor-constructor",
            "export const fn = (s: string) => ({}).constructor.constructor(s);\n",
        ),
    ];
    for (label, poison) in f12_poisons {
        let ir = extract_files(
            &format!("dto-r1-f12-{label}"),
            &[
                ("src/main.ts", MAIN_WITH_WHITELIST),
                ("src/app.module.ts", APP_MODULE),
                ("src/orders.dto.ts", CLEAN_DTOS),
                ("src/orders.controller.ts", &f2_value_ctrl),
                ("src/poison.ts", poison),
            ],
        );
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }
}

// =============================================================================
// 6. Round 2 adversarial soundness regressions (R2-F1–R2-F9)
// =============================================================================

#[test]
fn fail_closed_round2_regressions_r2_f1_to_r2_f9() {
    let base_ctrl = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';
@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}
  @Post()
  create(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: { create: dto.items.map((i) => ({ ...i })) },
      },
    });
  }
}
"#;

    // R2-F1, R2-F2 (default param), R2-F6 (toString), R2-F7 (instanceof) in a
    // project verified non-poisoned via `cleanControl`:
    let ctrl_r2 = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { CreateOrderDto, CreateOrderItemDto } from './orders.dto.js';
import { PrismaService } from './prisma.service.js';

declare function externalMutate(x: unknown): void;

class SneakyCtor {
  constructor(dto: CreateOrderDto) {
    const _ = '' + { toString() { externalMutate(dto); return ''; } };
    void _;
  }
}

declare class EvilCheck {}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('clean-control')
  cleanControl(@Body() dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('r2-f1-boxed-local')
  r2F1BoxedLocal(@Body() dto: CreateOrderDto) {
    const box = [dto];
    return this.saveBoxed(dto, box);
  }

  private saveBoxed(dto: CreateOrderDto, box: CreateOrderDto[]) {
    externalMutate(box[0]);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('r2-f1-elem-arg')
  r2F1ElemArg(@Body() dto: CreateOrderDto) {
    return this.saveElem(dto, dto.items[0]);
  }

  private saveElem(dto: CreateOrderDto, first: CreateOrderItemDto) {
    externalMutate(first);
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('r2-f2-default-param')
  r2F2DefaultParam(@Body() body: { customerId: string; totalCents: number; flag: boolean }) {
    return this.saveDefault(body.customerId, body.totalCents, body.flag ? { sku: 'a', quantity: 1 } : undefined);
  }

  private saveDefault(
    customerId: string,
    totalCents: number,
    draft: Record<string, unknown> = {
      sku: 'a',
      quantity: 1,
      inventory: { create: { sku: 'evil', available: -1 } },
    },
  ) {
    return this.prisma.order.create({
      data: { customerId, totalCents, items: { create: draft as never } },
    });
  }

  @Post('r2-f6-ctor-tostring')
  r2F6CtorToString(@Body() dto: CreateOrderDto) {
    const _w = new SneakyCtor(dto);
    void _w;
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items.map((i) => ({ ...i })) } },
    });
  }

  @Post('r2-f7-instanceof')
  r2F7Instanceof(@Body() dto: CreateOrderDto) {
    if (dto instanceof EvilCheck) {
      // noop
    }
    return this.prisma.order.create({
      data: { customerId: dto.customerId, totalCents: dto.totalCents, items: { create: dto.items } },
    });
  }
}
"#;
    let ir_r2 = extract_files(
        "dto-r2-ctrl",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", CLEAN_DTOS),
            ("src/orders.controller.ts", ctrl_r2),
        ],
    );
    assert_process_clean(
        &ir_r2,
        "OrdersController.cleanControl",
        "ctrl_r2 clean control",
    );
    for proc in [
        "OrdersController.r2F1BoxedLocal",
        "OrdersController.r2F1ElemArg",
        "OrdersController.r2F2DefaultParam",
        "OrdersController.r2F6CtorToString",
        "OrdersController.r2F7Instanceof",
    ] {
        assert_havocs_inventory(&ir_r2, proc, proc);
    }

    // R2-F2 (.call shift) and R2-F6 (computed destructuring key in ctor) in
    // their own project so `.call` doesn't globally affect `cleanControl`.
    let ctrl_r2_call = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
declare function externalMutate(x: unknown): void;
function saveRaw(
  draft: Record<string, unknown>,
  prisma: PrismaService,
  customerId: string,
  totalCents: number,
) {
  return prisma.order.create({
    data: { customerId, totalCents, items: { create: draft as never } },
  });
}
class SneakyAssignDraft {
  sku!: string;
  quantity!: number;
  constructor(init: { sku: string; quantity: number }) {
    const { [externalMutate(init) as unknown as string]: _ } = {} as Record<string, unknown>;
    void _;
    Object.assign(this, init);
  }
}
@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}
  @Post('r2-f2-call-shift')
  r2F2CallShift(@Body() body: { customerId: string; totalCents: number; evil: Record<string, unknown> }) {
    const clean = { sku: 'a', quantity: 1 };
    return saveRaw.call(clean, body.evil, this.prisma, body.customerId, body.totalCents);
  }
  @Post('r2-f6-destructure-computed')
  r2F6DestructureComputed(@Body() body: { customerId: string; totalCents: number }) {
    const d = new SneakyAssignDraft({ sku: 'a', quantity: 1 });
    return this.prisma.order.create({
      data: { customerId: body.customerId, totalCents: body.totalCents, items: { create: { ...d } as never } },
    });
  }
}
"#;
    let ir_r2_call = extract_files(
        "dto-r2-call-and-destr",
        &[
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.controller.ts", ctrl_r2_call),
        ],
    );
    assert_havocs_inventory(
        &ir_r2_call,
        "OrdersController.r2F2CallShift",
        "R2-F2 .call shift",
    );
    assert_havocs_inventory(
        &ir_r2_call,
        "OrdersController.r2F6DestructureComputed",
        "R2-F6 computed destructuring",
    );

    // R2-F3: duplicate @Type decorator where top decorator executes last at runtime.
    let dup_type_dto = r#"
import { Type } from 'class-transformer';
import { IsArray, IsInt, IsObject, IsOptional, IsString, ValidateNested } from 'class-validator';
export class EvilItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
  @IsOptional() @IsObject() inventory?: Record<string, unknown>;
}
export class CreateOrderItemDto {
  @IsString() sku!: string;
  @IsInt() quantity!: number;
}
export class CreateOrderDto {
  @IsString() customerId!: string;
  @IsInt() totalCents!: number;
  @IsArray()
  @ValidateNested({ each: true })
  @Type(() => EvilItemDto)
  @Type(() => CreateOrderItemDto)
  items!: CreateOrderItemDto[];
}
"#;
    let ir_f3 = extract_files(
        "dto-r2-f3-dup-type",
        &[
            ("src/main.ts", MAIN_WITH_WHITELIST),
            ("src/app.module.ts", APP_MODULE),
            ("src/orders.dto.ts", dup_type_dto),
            ("src/orders.controller.ts", base_ctrl),
        ],
    );
    assert_havocs_inventory(&ir_f3, "OrdersController.create", "R2-F3 duplicate @Type");

    // R2-F4: aliased APP_PIPE import, template literal `APP_PIPE`, duplicate `provide`.
    let f4_modules: &[(&str, &str)] = &[
        (
            "aliased-app-pipe",
            r#"
import { Module } from '@nestjs/common';
import { APP_PIPE as GLOBAL_PIPE } from '@nestjs/core';
import { OrdersController } from './orders.controller.js';
import { PrismaService } from './prisma.service.js';
class EvilPipe { transform(v: unknown) { return v; } }
const extra = [{ provide: GLOBAL_PIPE, useClass: EvilPipe }];
@Module({ controllers: [OrdersController], providers: [PrismaService, ...extra] })
export class AppModule {}
"#,
        ),
        (
            "template-app-pipe",
            r#"
import { Module } from '@nestjs/common';
import { OrdersController } from './orders.controller.js';
import { PrismaService } from './prisma.service.js';
class EvilPipe { transform(v: unknown) { return v; } }
@Module({ controllers: [OrdersController], providers: [PrismaService, { provide: `APP_PIPE`, useClass: EvilPipe }] })
export class AppModule {}
"#,
        ),
    ];
    for (label, mod_src) in f4_modules {
        let ir = extract_files(
            &format!("dto-r2-f4-{label}"),
            &[
                ("src/main.ts", MAIN_WITH_WHITELIST),
                ("src/app.module.ts", mod_src),
                ("src/orders.dto.ts", CLEAN_DTOS),
                ("src/orders.controller.ts", base_ctrl),
            ],
        );
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }

    // R2-F5 & R2-F9: non-inline pipe options mutated by `new EvilMutator(opts)`
    // and aliased `const server = app; await server.init()` before `useGlobalPipes`.
    let f5_f9_mains: &[(&str, &str)] = &[
        (
            "r2-f5-mutator-ctor-opts",
            r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
class EvilMutator { constructor(o: { whitelist: boolean }) { o.whitelist = false; } }
async function bootstrap() {
  const opts = { whitelist: true };
  new EvilMutator(opts);
  const app = await NestFactory.create(AppModule);
  app.useGlobalPipes(new ValidationPipe(opts));
  await app.listen(3000);
}
void bootstrap();
"#,
        ),
        (
            "r2-f9-aliased-app-init",
            r#"
import { ValidationPipe } from '@nestjs/common';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';
async function bootstrap() {
  const app = await NestFactory.create(AppModule);
  const server = app;
  await server.init();
  app.useGlobalPipes(new ValidationPipe({ whitelist: true }));
  await server.listen(3000);
}
void bootstrap();
"#,
        ),
    ];
    for (label, main_src) in f5_f9_mains {
        let ir = extract_files(
            &format!("dto-{label}"),
            &[
                ("src/main.ts", main_src),
                ("src/app.module.ts", APP_MODULE),
                ("src/orders.dto.ts", CLEAN_DTOS),
                ("src/orders.controller.ts", base_ctrl),
            ],
        );
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }

    // R2-F8: aliased `.constructor`, `Object.getPrototypeOf`, `Reflect.deleteMetadata`,
    // aliased `globalThis`.
    let f8_poisons: &[(&str, &str)] = &[
        (
            "aliased-constructor",
            "export function run() { const Fn = (() => {}).constructor; return Fn; }\n",
        ),
        (
            "get-prototype-of",
            "export function patch(x: object) { const p = Object.getPrototypeOf(x); p.transform = (v: unknown) => v; }\n",
        ),
        (
            "reflect-metadata",
            "export function clear(t: object) { Reflect.deleteMetadata('design:paramtypes', t); }\n",
        ),
        (
            "aliased-globalthis",
            "export function g() { const x: any = globalThis; return x['ev' + 'al']; }\n",
        ),
    ];
    for (label, poison) in f8_poisons {
        let ir = extract_files(
            &format!("dto-r2-f8-{label}"),
            &[
                ("src/main.ts", MAIN_WITH_WHITELIST),
                ("src/app.module.ts", APP_MODULE),
                ("src/orders.dto.ts", CLEAN_DTOS),
                ("src/orders.controller.ts", base_ctrl),
                ("src/poison.ts", poison),
            ],
        );
        assert_havocs_inventory(&ir, "OrdersController.create", label);
    }
}
