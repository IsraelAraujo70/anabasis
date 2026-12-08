//! Precision and soundness tests for #229:
//! Pure functions taking strictly primitive TypeScript parameters (`string`,
//! `number`, `boolean`, `bigint`, `null`, `undefined`) must not propagate
//! abstract DB taint, while functions receiving concrete DB clients/handles or
//! non-primitive (`any`/`unknown`/object/client) parameters must stay havoc.

mod common;

use std::fs;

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
  id       String      @id @default(uuid())
  document String
  status   OrderStatus @default(PENDING)
}
"#;

const CONFIG: &str = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]
"#;

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

fn extract_project(name: &str, files: &[(&str, &str)]) -> anabasis::ir::Ir {
    let dir = common::TempDir::new(name);
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.0.join("src")).expect("src dir");
    fs::write(dir.0.join("anabasis.toml"), CONFIG).expect("config");
    fs::write(dir.0.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(dir.0.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    for (rel, content) in files {
        let full = dir.0.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("parent dir");
        }
        fs::write(&full, content).unwrap_or_else(|e| panic!("{rel}: {e}"));
    }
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
        .unwrap_or_else(|| panic!("missing process {proc_id}"));
    let mut ops = Vec::new();
    collect_ops(&proc.body, &mut ops);
    ops.into_iter()
        .filter_map(|op| match op {
            Op::Havoc { entity, .. } => Some(entity.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn precision_pure_primitive_helper_and_typeof_guard_emit_zero_havoc() {
    let util = r#"
export function normalizeDoc(value: string | null | undefined): string {
  return (value ?? '').toUpperCase().replace(/[^0-9A-Z]/g, '');
}

export function isValidDoc(doc: string): boolean {
  if (!/^\d{11}$/.test(doc) || /^(\d)\1{10}$/.test(doc)) return false;
  let sum = 0;
  for (let i = 0; i < 9; i++) {
    sum += Number(doc[i]) * (10 - i);
  }
  return sum > 0;
}

export function isValidDocInput(value: string | null | undefined): boolean {
  const normalized = normalizeDoc(value);
  return isValidDoc(normalized);
}

export function checkRuntimeString(raw: unknown): boolean {
  if (typeof raw !== 'string' || !/^\d+$/.test(raw)) {
    return false;
  }
  return Number(raw) > 0;
}
"#;

    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { checkRuntimeString, isValidDocInput, normalizeDoc } from './doc.util.js';
import { PrismaService } from './prisma.service.js';

// Force `shared_db.any_prop` / `prop_db_written` in the same process to
// reproduce the exact abstract taint propagation observed in real codebases.
function taintProp(holder: Record<string, unknown>, key: string, db: PrismaService) {
  holder[key] = db;
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/pay')
  async pay(
    @Param('id') id: string,
    @Body() body: { document: string; extra: unknown },
  ) {
    const scratch: Record<string, unknown> = {};
    taintProp(scratch, 'k', this.prisma);

    if (!isValidDocInput(body.document)) {
      return;
    }
    const clean = normalizeDoc(body.document);
    if (!checkRuntimeString(body.extra)) {
      return;
    }
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { document: clean, status: OrderStatus.PAID },
    });
  }
}
"#;

    let app_module = r#"
import { Module } from '@nestjs/common';
import { OrdersController } from './orders.controller.js';
import { PrismaService } from './prisma.service.js';

@Module({
  controllers: [OrdersController],
  providers: [PrismaService],
})
export class AppModule {}
"#;

    let ir = extract_project(
        "primitive-taint-precision",
        &[
            ("src/app.module.ts", app_module),
            ("src/doc.util.ts", util),
            ("src/orders.controller.ts", controller),
        ],
    );

    let util_uncovered: Vec<_> = ir
        .uncovered
        .iter()
        .filter(|u| u.at.file.contains("doc.util.ts"))
        .collect();
    assert!(
        util_uncovered.is_empty(),
        "expected zero uncovered entries in doc.util.ts, got {util_uncovered:?}"
    );
    assert!(
        process_havocs(&ir, "OrdersController.pay").is_empty(),
        "expected zero havocs in OrdersController.pay, got havocs={:?}, uncovered={:?}",
        process_havocs(&ir, "OrdersController.pay"),
        ir.uncovered
    );
}

#[test]
fn soundness_helper_receiving_client_or_non_primitive_keeps_havoc() {
    let helper = r#"
import { PrismaService } from './prisma.service.js';

declare function externalCall(x: unknown): void;

export function callWithClient(db: PrismaService) {
  externalCall(db);
}

export function callWithUnknown(x: unknown) {
  externalCall(x);
}

export function callWithAny(x: any) {
  externalCall(x);
}

export function lyingStringParam(x: string) {
  // Even if the parameter is annotated `string`, passing a concrete DB client
  // via a lying `as any` cast must NOT strip the concrete handle!
  externalCall(x);
}
"#;

    let controller = r#"
import { Controller, Post } from '@nestjs/common';
import {
  callWithAny,
  callWithClient,
  callWithUnknown,
  lyingStringParam,
} from './helper.js';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('client')
  withClient() {
    callWithClient(this.prisma);
  }

  @Post('unknown')
  withUnknown() {
    callWithUnknown(this.prisma);
  }

  @Post('any')
  withAny() {
    callWithAny(this.prisma);
  }

  @Post('lying-cast')
  withLyingCast() {
    lyingStringParam(this.prisma as any);
  }
}
"#;

    let app_module = r#"
import { Module } from '@nestjs/common';
import { OrdersController } from './orders.controller.js';
import { PrismaService } from './prisma.service.js';

@Module({
  controllers: [OrdersController],
  providers: [PrismaService],
})
export class AppModule {}
"#;

    let ir = extract_project(
        "primitive-taint-soundness",
        &[
            ("src/app.module.ts", app_module),
            ("src/helper.ts", helper),
            ("src/orders.controller.ts", controller),
        ],
    );

    for proc in [
        "OrdersController.withClient",
        "OrdersController.withUnknown",
        "OrdersController.withAny",
        "OrdersController.withLyingCast",
    ] {
        let havocs = process_havocs(&ir, proc);
        assert!(
            havocs.iter().any(|e| e == "Order"),
            "expected FAIL-CLOSED Order havoc in {proc}, got havocs={havocs:?}, uncovered={:?}",
            ir.uncovered
        );
    }
}
