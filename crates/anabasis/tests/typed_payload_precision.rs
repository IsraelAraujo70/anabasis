//! Precision and soundness tests for #228:
//! Closed TypeScript-type key-set narrowing of opaque internal Prisma write
//! payloads (`create`, `update`, `upsert`, rest destructuring, conditional
//! spreads, and conditional nested relation inputs).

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
  status   OrderStatus @default(PENDING)
  audits   AuditLog[]
  notes    OrderNote[]
}

model AuditLog {
  id      String  @id @default(uuid())
  orderId String
  order   Order   @relation(fields: [orderId], references: [id])
  reason  String
  tag     String?
}

model OrderNote {
  id      String @id @default(uuid())
  orderId String
  order   Order  @relation(fields: [orderId], references: [id])
  body    String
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
fn precision_closed_ts_types_and_rest_destructuring_omit_related_havoc() {
    let models = r#"
export interface OrderSnapshot {
  id: string;
}

export class AuditLogModel {
  id: string;
  orderId: string;
  reason: string;
  tag: string | null;
  order?: OrderSnapshot;

  constructor(data: Partial<AuditLogModel>) {
    this.id = data.id ?? 'id';
    this.orderId = data.orderId ?? '';
    this.reason = data.reason ?? '';
    this.tag = data.tag ?? null;
    if (data.order) {
      this.order = data.order;
    }
  }
}

export interface NotePatch {
  body?: string;
}

export type PartialAuditPatch = Partial<Omit<AuditLogModel, 'order'>>;
"#;

    let repo = r#"
import { Injectable } from '@nestjs/common';
import { AuditLogModel, NotePatch, PartialAuditPatch } from './models.js';
import { PrismaService } from './prisma.service.js';

const CLEARED_TAG = { tag: null };

@Injectable()
export class AuditRepository {
  constructor(private readonly prisma: PrismaService) {}

  async saveRestDestructured(model: AuditLogModel) {
    const { order, ...data } = model;
    return this.prisma.auditLog.create({ data });
  }

  async updatePartialOmit(id: string, patch: PartialAuditPatch) {
    return this.prisma.auditLog.update({
      where: { id },
      data: patch,
    });
  }

  async updateInterfaceSpread(id: string, patch: NotePatch) {
    return this.prisma.orderNote.update({
      where: { id },
      data: { ...patch },
    });
  }

  async updateConditionalSpread(id: string, clearReason: boolean) {
    return this.prisma.auditLog.update({
      where: { id },
      data: {
        ...CLEARED_TAG,
        ...(clearReason && { reason: 'cleared' }),
      },
    });
  }

  async createWithConditionalNested(id: string, noteBody?: string) {
    return this.prisma.order.create({
      data: {
        id,
        notes: noteBody
          ? { create: { id: 'n1', body: noteBody } }
          : undefined,
      },
    });
  }
}
"#;

    let controller = r#"
import { Body, Controller, Param, Patch, Post } from '@nestjs/common';
import { AuditLogModel } from './models.js';
import { AuditRepository } from './audit.repository.js';

@Controller('audits')
export class AuditsController {
  constructor(private readonly repo: AuditRepository) {}

  @Post('rest')
  createRest(@Body() req: { orderId: string; reason: string }) {
    const model = new AuditLogModel({ orderId: req.orderId, reason: req.reason });
    return this.repo.saveRestDestructured(model);
  }

  @Patch(':id/partial')
  updatePartial(@Param('id') id: string, @Body() req: { reason?: string }) {
    return this.repo.updatePartialOmit(id, { reason: req.reason });
  }

  @Patch(':id/note')
  updateNote(@Param('id') id: string, @Body() req: { body?: string }) {
    return this.repo.updateInterfaceSpread(id, { body: req.body });
  }

  @Patch(':id/cond')
  updateCond(@Param('id') id: string, @Body() req: { clear: boolean }) {
    return this.repo.updateConditionalSpread(id, req.clear);
  }

  @Post('nested-cond')
  createNestedCond(@Body() req: { id: string; noteBody?: string }) {
    return this.repo.createWithConditionalNested(req.id, req.noteBody);
  }
}
"#;

    let app_module = r#"
import { Module } from '@nestjs/common';
import { AuditsController } from './audits.controller.js';
import { AuditRepository } from './audit.repository.js';
import { PrismaService } from './prisma.service.js';

@Module({
  controllers: [AuditsController],
  providers: [AuditRepository, PrismaService],
})
export class AppModule {}
"#;

    let ir = extract_project(
        "typed-payload-precision",
        &[
            ("src/app.module.ts", app_module),
            ("src/models.ts", models),
            ("src/audit.repository.ts", repo),
            ("src/audits.controller.ts", controller),
        ],
    );

    assert!(
        ir.uncovered.is_empty(),
        "expected zero uncovered entries, got {:?}",
        ir.uncovered
    );
    for proc in [
        "AuditsController.createRest",
        "AuditsController.updatePartial",
        "AuditsController.updateNote",
        "AuditsController.updateCond",
        "AuditsController.createNestedCond",
    ] {
        assert!(
            process_havocs(&ir, proc).is_empty(),
            "expected zero Order havocs in {proc}, got {:?}",
            process_havocs(&ir, proc)
        );
    }
}

#[test]
fn soundness_relation_field_any_unknown_and_prisma_input_keep_havoc() {
    let models = r#"
export class ModelWithUnstrippedRelation {
  id!: string;
  orderId!: string;
  reason!: string;
  order?: unknown;
}

export interface InterfaceWithIndexSig {
  reason: string;
  [key: string]: unknown;
}
"#;

    let repo = r#"
import { Injectable } from '@nestjs/common';
import type { Prisma } from './generated/prisma/client.js';
import { InterfaceWithIndexSig, ModelWithUnstrippedRelation } from './models.js';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class UnsafeAuditRepository {
  constructor(private readonly prisma: PrismaService) {}

  saveWithRelation(model: ModelWithUnstrippedRelation) {
    // Does NOT strip `order`: must keep Order havoc!
    return this.prisma.auditLog.create({ data: model as never });
  }

  saveWithRelationDirect(model: ModelWithUnstrippedRelation) {
    const { tag, ...rest } = model as ModelWithUnstrippedRelation & { tag?: string };
    return this.prisma.auditLog.create({ data: rest as never });
  }

  saveWithRelationSpread(model: ModelWithUnstrippedRelation) {
    return this.prisma.auditLog.create({
      data: { ...model, reason: 'x' },
    });
  }

  savePrismaInput(data: Prisma.AuditLogCreateInput) {
    return this.prisma.auditLog.create({ data });
  }

  saveAny(data: any) {
    return this.prisma.auditLog.create({ data });
  }

  saveUnknown(data: unknown) {
    return this.prisma.auditLog.create({ data: data as Prisma.AuditLogCreateInput });
  }

  saveIndexSig(data: InterfaceWithIndexSig) {
    return this.prisma.auditLog.create({
      data: { ...data, id: '1' } as any,
    });
  }
}
"#;

    let controller = r#"
import { Body, Controller, Post } from '@nestjs/common';
import type { Prisma } from './generated/prisma/client.js';
import { InterfaceWithIndexSig, ModelWithUnstrippedRelation } from './models.js';
import { UnsafeAuditRepository } from './unsafe.repository.js';

declare function makeIndexSig(): InterfaceWithIndexSig;

@Controller('unsafe')
export class UnsafeController {
  constructor(private readonly repo: UnsafeAuditRepository) {}

  @Post('rel-spread')
  relSpread(@Body() body: ModelWithUnstrippedRelation) {
    const m = new ModelWithUnstrippedRelation();
    m.order = body.order;
    return this.repo.saveWithRelationSpread(m);
  }

  @Post('prisma-input')
  prismaInput(@Body() body: Prisma.AuditLogCreateInput) {
    return this.repo.savePrismaInput(body);
  }

  @Post('any')
  fromAny(@Body() body: any) {
    return this.repo.saveAny(body);
  }

  @Post('unknown')
  fromUnknown(@Body() body: unknown) {
    return this.repo.saveUnknown(body);
  }

  @Post('index-sig')
  indexSig() {
    const patch = makeIndexSig();
    return this.repo.saveIndexSig(patch);
  }
}
"#;

    let app_module = r#"
import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { UnsafeController } from './unsafe.controller.js';
import { UnsafeAuditRepository } from './unsafe.repository.js';

@Module({
  controllers: [UnsafeController],
  providers: [UnsafeAuditRepository, PrismaService],
})
export class AppModule {}
"#;

    let ir = extract_project(
        "typed-payload-soundness",
        &[
            ("src/app.module.ts", app_module),
            ("src/models.ts", models),
            ("src/unsafe.repository.ts", repo),
            ("src/unsafe.controller.ts", controller),
        ],
    );

    for proc in [
        "UnsafeController.relSpread",
        "UnsafeController.prismaInput",
        "UnsafeController.fromAny",
        "UnsafeController.fromUnknown",
        "UnsafeController.indexSig",
    ] {
        let havocs = process_havocs(&ir, proc);
        assert!(
            havocs.iter().any(|e| e == "Order"),
            "expected FAIL-CLOSED Order havoc in {proc}, got havocs={havocs:?}, uncovered={:?}",
            ir.uncovered
        );
    }
}
