//! Precision and soundness tests for PR #6 extractor improvements:
//! - single-use linear parameter forwarding (`update(id, data)` -> `repo.update(id, data)`)
//! - plain data-class construction (`new RecordModel({ ... })`) passed to ORM `create`
//! - local empty array builder (`const entries = []; entries.push(...)`) across `switch`/`if`,
//!   forwarded to read-only helpers (`createMany`, `[...entries].sort`, `.filter`, `for..of`)
//! - non-mutating `.map` arrow on an empty array inside a nested create payload
//! - Prisma unchecked input scalar-FK exclusion of the owning relation field
//! - C-style `for (init; test; update)` loops (including fail-closed DB-reaching `update`)
//! - `Decimal.toFixed(2..=20)` numeric precision preservation

mod common;

use std::fs;
use std::path::Path;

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
        r#"{ "name": "extractor-precision-test", "type": "module", "dependencies": { "@nestjs/common": "^10.0.0", "@prisma/client": "^6.0.0", "uuid": "^11.0.0" } }"#,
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
  CONFIRMED
  FAILED
  CANCELLED
}

enum EntryKind {
  DEBIT
  FEE
  REVERSAL
  HOLD
}

model Account {
  id      String        @id @default(uuid())
  balance Decimal       @default(0) @db.Decimal(18, 4)
  orders  Order[]
  entries LedgerLine[]
}

model Order {
  id        String        @id @default(uuid())
  accountId String
  status    OrderStatus   @default(PENDING)
  amount    Decimal       @db.Decimal(18, 4)
  account   Account       @relation(fields: [accountId], references: [id])
  items     OrderItem[]
  parties   OrderParty[]
  lines     LedgerLine[]
}

model OrderItem {
  id       String @id @default(uuid())
  orderId  String
  quantity Int
  order    Order  @relation(fields: [orderId], references: [id])
}

model OrderParty {
  id      String  @id @default(uuid())
  orderId String
  name    String?
  order   Order   @relation(fields: [orderId], references: [id])
}

model LedgerLine {
  id        String    @id @default(uuid())
  accountId String
  orderId   String
  kind      EntryKind
  direction String
  amount    Decimal   @db.Decimal(18, 4)
  sequence  Int
  account   Account   @relation(fields: [accountId], references: [id])
  order     Order     @relation(fields: [orderId], references: [id])
}
"#,
    );
    write(
        root,
        "anabasis.toml",
        r#"
[entities.Order]
terminal = ["CONFIRMED", "FAILED", "CANCELLED"]
"#,
    );
    write(
        root,
        "anabasis.promises.ts",
        r#"
import { promise, rows } from 'anabasis';
import type { Account, LedgerLine, Order } from '@prisma/client';

promise<Account>('balance-non-negative', (a) => a.balance.gte(0));
promise<Order>('debit-at-most-once', (o) => rows<LedgerLine>((e) => e.orderId === o.id && e.kind === 'DEBIT').count() <= 1);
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

fn process_body<'v>(ir: &'v Value, id: &str) -> &'v [Value] {
    ir["processes"]
        .as_array()
        .expect("processes")
        .iter()
        .find(|p| p["id"] == id)
        .unwrap_or_else(|| panic!("missing process {id}"))["body"]
        .as_array()
        .expect("body")
}

fn count_ops(v: &Value, op: &str) -> usize {
    match v {
        Value::Object(o) => {
            let here = usize::from(o.get("op").and_then(Value::as_str) == Some(op));
            here + o.values().map(|c| count_ops(c, op)).sum::<usize>()
        }
        Value::Array(xs) => xs.iter().map(|c| count_ops(c, op)).sum(),
        _ => 0,
    }
}

#[test]
fn local_array_push_create_many_sort_and_filter_extract_without_havoc() {
    let dir = base_project("pr6-local-array-builder");
    let root = &dir.0;

    write(
        root,
        "src/ledger.repository.ts",
        r#"
import { Injectable } from '@nestjs/common';
import { Prisma } from '@prisma/client';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class LedgerRepository {
  constructor(private readonly prisma: PrismaService) {}

  async createMany(data: Prisma.LedgerLineCreateManyInput[], tx?: Prisma.TransactionClient) {
    const client = tx || this.prisma;
    return client.ledgerLine.createMany({ data });
  }
}
"#,
    );

    write(
        root,
        "src/posting.service.ts",
        r#"
import { Injectable } from '@nestjs/common';
import { EntryKind, OrderStatus, Prisma } from '@prisma/client';
import { v7 as uuidv7 } from 'uuid';
import { PrismaService } from './prisma.service.js';
import { LedgerRepository } from './ledger.repository.js';

@Injectable()
export class PostingService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly ledgerRepo: LedgerRepository,
  ) {}

  async postDebit(
    order: { id: string; accountId: string; status: OrderStatus; amount: string; fee: string },
    tx: Prisma.TransactionClient,
  ) {
    const entries: Prisma.LedgerLineCreateManyInput[] = [];
    let seq = 0;
    const nextSeq = () => ++seq;

    switch (order.status) {
      case OrderStatus.PROCESSING: {
        entries.push(this.makeEntry(order, { amount: order.amount, kind: EntryKind.DEBIT, direction: 'DEBIT', sequence: nextSeq() }));
        entries.push(this.makeEntry(order, { amount: order.fee, kind: EntryKind.FEE, direction: 'DEBIT', sequence: nextSeq() }));
        break;
      }
      case OrderStatus.FAILED: {
        entries.push(this.makeEntry(order, { amount: order.amount, kind: EntryKind.REVERSAL, direction: 'CREDIT', sequence: nextSeq() }));
        if (order.status === OrderStatus.FAILED) {
          entries.push(this.makeEntry(order, { amount: order.fee, kind: EntryKind.FEE, direction: 'CREDIT', sequence: nextSeq() }));
        }
        break;
      }
    }

    await this.saveAndProject(tx, entries);
  }

  private makeEntry(
    order: { id: string; accountId: string },
    params: { amount: string; kind: EntryKind; direction: 'CREDIT' | 'DEBIT'; sequence: number },
  ): Prisma.LedgerLineCreateManyInput {
    return {
      id: uuidv7(),
      accountId: order.accountId,
      orderId: order.id,
      kind: params.kind,
      direction: params.direction,
      amount: params.amount,
      sequence: params.sequence,
    };
  }

  private async saveAndProject(
    tx: Prisma.TransactionClient,
    entries: Prisma.LedgerLineCreateManyInput[],
  ) {
    if (entries.length === 0) return;
    await this.ledgerRepo.createMany(entries, tx);
    await this.applyProjection(tx, entries);
    const holds = entries.filter((e) => e.kind === EntryKind.HOLD);
    if (holds.length > 0) {
      await tx.account.update({ where: { id: holds[0].accountId }, data: { balance: { decrement: 1 } } });
    }
  }

  private async applyProjection(
    tx: Prisma.TransactionClient,
    entries: Prisma.LedgerLineCreateManyInput[],
  ) {
    const ordered = [...entries].sort((a, b) => a.sequence! - b.sequence!);
    for (const entry of ordered) {
      const delta = entry.direction === 'CREDIT' ? entry.amount : new Prisma.Decimal(entry.amount).negated();
      await tx.account.update({
        where: { id: entry.accountId },
        data: { balance: { increment: delta } },
      });
    }
  }
}
"#,
    );

    write(
        root,
        "src/orders.controller.ts",
        r#"
import { Body, Controller, Post } from '@nestjs/common';
import { OrderStatus } from '@prisma/client';
import { PrismaService } from './prisma.service.js';
import { PostingService } from './posting.service.js';

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly posting: PostingService,
  ) {}

  @Post('debit')
  async createDebit(@Body() body: { accountId: string; amount: number; fee: number }) {
    return this.prisma.$transaction(async (tx) => {
      const order = await tx.order.create({
        data: {
          accountId: body.accountId,
          status: OrderStatus.PROCESSING,
          amount: body.amount.toFixed(4),
        },
      });
      await this.posting.postDebit(
        {
          id: order.id,
          accountId: body.accountId,
          status: order.status,
          amount: body.amount.toFixed(4),
          fee: body.fee.toFixed(4),
        },
        tx,
      );
      return order;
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
import { LedgerRepository } from './ledger.repository.js';
import { PostingService } from './posting.service.js';
import { OrdersController } from './orders.controller.js';

@Module({
  controllers: [OrdersController],
  providers: [PrismaService, LedgerRepository, PostingService],
})
export class AppModule {}
"#,
    );

    let ir = anabasis::extract(root).expect("extract");
    let v = serde_json::to_value(&ir).expect("json");
    let body = Value::Array(process_body(&v, "OrdersController.createDebit").to_vec());
    assert_eq!(
        count_ops(&body, "havoc"),
        0,
        "local array builder + createMany + sort + filter should extract with 0 havocs; uncovered={:#?}",
        ir.uncovered
    );
    assert!(
        count_ops(&body, "create") >= 2,
        "expected Order create + LedgerLine createMany creates; body={body:#}"
    );
    assert_eq!(
        count_ops(&body, "for_each"),
        0,
        "bounded sorted entries should unroll without opaque for_each; body={body:#}"
    );
}

#[test]
fn linear_forward_plain_data_class_scalar_fk_and_for_loop() {
    let dir = base_project("pr6-linear-dataclass-fk-for");
    let root = &dir.0;

    write(
        root,
        "src/party.model.ts",
        r#"
export class PartyModel {
  orderId!: string;
  name?: string | null;

  constructor(props: { orderId: string; name?: string | null }) {
    this.orderId = props.orderId;
    this.name = props.name ?? null;
  }
}
"#,
    );

    write(
        root,
        "src/orders.repository.ts",
        r#"
import { Injectable } from '@nestjs/common';
import { OrderStatus, Prisma } from '@prisma/client';
import { v7 as uuidv7 } from 'uuid';
import { PrismaService } from './prisma.service.js';
import { PartyModel } from './party.model.js';

@Injectable()
export class OrdersRepository {
  constructor(private readonly prisma: PrismaService) {}

  async createWithItems(input: {
    accountId: string;
    status: OrderStatus;
    amount: string;
    items: { quantity: number }[];
  }) {
    return this.prisma.order.create({
      data: {
        id: uuidv7(),
        accountId: input.accountId,
        status: input.status,
        amount: input.amount,
        items: {
          create: input.items.map((item) => ({
            id: uuidv7(),
            quantity: item.quantity,
          })),
        },
      },
    });
  }

  async updateFields(id: string, data: Prisma.OrderUpdateInput) {
    return this.prisma.order.update({ where: { id }, data });
  }

  async createPartyModel(model: PartyModel) {
    return this.prisma.orderParty.create({ data: model });
  }

  async createPartyOpaqueWithFk(model: { orderId: string; name?: string | null }) {
    return this.prisma.orderParty.create({
      data: {
        ...model,
        id: uuidv7(),
      },
    });
  }
}
"#,
    );

    write(
        root,
        "src/orders.controller.ts",
        r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from '@prisma/client';
import { PrismaService } from './prisma.service.js';
import { OrdersRepository } from './orders.repository.js';
import { PartyModel } from './party.model.js';

declare function fetchExternalParty(): Promise<{ name?: string }>;

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly repo: OrdersRepository,
  ) {}

  @Post('create-empty-items')
  async createEmptyItems(@Body() body: { accountId: string; amount: number }) {
    return this.repo.createWithItems({
      accountId: body.accountId,
      status: OrderStatus.PENDING,
      amount: body.amount.toFixed(4),
      items: [],
    });
  }

  @Post(':id/confirm')
  async confirm(@Param('id') id: string) {
    return this.forwardUpdate(id, { status: OrderStatus.CONFIRMED });
  }

  private forwardUpdate(id: string, data: { status: OrderStatus }) {
    return this.repo.updateFields(id, data);
  }

  @Post(':id/party-model')
  async attachPartyModel(@Param('id') id: string, @Body() body: { name: string }) {
    const model = new PartyModel({ orderId: id, name: body.name });
    return this.repo.createPartyModel(model);
  }

  @Post('party-opaque-fk')
  async attachOpaqueParty(@Body() body: { accountId: string; amount: number }) {
    const order = await this.prisma.order.create({
      data: {
        accountId: body.accountId,
        status: OrderStatus.PENDING,
        amount: body.amount.toFixed(4),
      },
    });
    const ext = await fetchExternalParty();
    return this.repo.createPartyOpaqueWithFk({
      ...ext,
      orderId: order.id,
    });
  }

  @Post('batch-for-loop')
  async batchForLoop(@Body() body: { accountId: string; count: number }) {
    for (let i = 0; i < body.count; i++) {
      await this.prisma.order.create({
        data: {
          accountId: body.accountId,
          status: OrderStatus.PENDING,
          amount: '10.0000',
        },
      });
    }
  }

  @Post('bad-for-update')
  async badForUpdate(@Body() body: { id: string; count: number }) {
    for (
      let i = 0;
      i < body.count;
      await this.prisma.order.update({ where: { id: body.id }, data: { status: OrderStatus.CANCELLED } }), i++
    ) {
      if (i === 0) continue;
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
import { OrdersRepository } from './orders.repository.js';
import { OrdersController } from './orders.controller.js';

@Module({
  controllers: [OrdersController],
  providers: [PrismaService, OrdersRepository],
})
export class AppModule {}
"#,
    );

    let ir = anabasis::extract(root).expect("extract");
    let v = serde_json::to_value(&ir).expect("json");

    for proc in [
        "OrdersController.createEmptyItems",
        "OrdersController.confirm",
        "OrdersController.attachPartyModel",
        "OrdersController.attachOpaqueParty",
        "OrdersController.batchForLoop",
    ] {
        let body = Value::Array(process_body(&v, proc).to_vec());
        assert_eq!(
            count_ops(&body, "havoc"),
            0,
            "{proc} should extract with 0 havocs; uncovered={:#?}",
            ir.uncovered
        );
    }

    let for_body = Value::Array(process_body(&v, "OrdersController.batchForLoop").to_vec());
    assert_eq!(
        count_ops(&for_body, "for_each"),
        1,
        "C-style for loop should emit for_each"
    );

    let bad_body = Value::Array(process_body(&v, "OrdersController.badForUpdate").to_vec());
    assert!(
        count_ops(&bad_body, "havoc") > 0,
        "DB-reaching for-loop update expression must fail closed to havoc"
    );
}

#[test]
fn typed_unchecked_spread_update_status_readonly_and_return_taint() {
    let dir = base_project("pr6-typed-spread-update-readonly-taint");
    let root = &dir.0;

    write(
        root,
        "src/party-record.model.ts",
        r#"
export class FlatPartyRecord {
  id!: string;
  orderId!: string;
  name!: string | null;
}

export class PartyWithRelation {
  id!: string;
  orderId!: string;
  order?: unknown;
}

export interface PartyWithIndex {
  id: string;
  orderId: string;
  [k: string]: unknown;
}
"#,
    );

    write(
        root,
        "src/base-worker.ts",
        r#"
import { PrismaService } from './prisma.service.js';

export abstract class BaseWorker {
  protected readonly atomic: boolean = false;

  constructor(protected readonly prisma: PrismaService) {}

  protected async runMode(id: string) {
    if (this.atomic) {
      await this.prisma.order.update({ where: { id }, data: { status: 'CONFIRMED' } });
    } else {
      await this.prisma.order.update({ where: { id }, data: { status: 'CANCELLED' } });
    }
  }
}
"#,
    );

    write(
        root,
        "src/orders.controller.ts",
        r#"
import { Body, Controller, Post } from '@nestjs/common';
import { OrderStatus, Prisma } from '@prisma/client';
import { v7 as uuidv7 } from 'uuid';
import { PrismaService } from './prisma.service.js';
import { BaseWorker } from './base-worker.js';
import { FlatPartyRecord, PartyWithIndex, PartyWithRelation } from './party-record.model.js';

function unrelatedDynamicWrite(map: Record<string, unknown>, k: string, v: unknown) {
  map[k] = v;
}

@Controller('orders')
export class OrdersController extends BaseWorker {
  protected readonly atomic = true;

  constructor(protected readonly prisma: PrismaService) {
    super(prisma);
  }

  private async insertFlatParty(record: FlatPartyRecord) {
    return this.prisma.orderParty.create({
      data: { ...record, id: uuidv7() },
    });
  }

  private async insertUnsafeRelationParty(record: PartyWithRelation) {
    return this.prisma.orderParty.create({
      data: { ...record, id: uuidv7() },
    });
  }

  private async insertUnsafeIndexParty(record: PartyWithIndex) {
    return this.prisma.orderParty.create({
      data: { ...record, id: uuidv7() },
    });
  }

  private async updateOrderInTx(
    row: { id: string; accountId: string },
    tx: Prisma.TransactionClient,
  ) {
    await tx.order.update({ where: { id: row.id }, data: { status: OrderStatus.CONFIRMED } });
    return row;
  }

  private async leakTx(
    row: { id: string },
    tx: Prisma.TransactionClient,
  ): Promise<unknown> {
    return tx;
  }

  @Post('flat-party')
  async createFlatParty(@Body() body: FlatPartyRecord) {
    unrelatedDynamicWrite({}, 'k', 1);
    await this.insertFlatParty(body);
  }

  @Post('unsafe-relation-party')
  async createUnsafeRelationParty(@Body() body: PartyWithRelation) {
    await this.insertUnsafeRelationParty(body);
  }

  @Post('unsafe-index-party')
  async createUnsafeIndexParty(@Body() body: PartyWithIndex) {
    await this.insertUnsafeIndexParty(body);
  }

  @Post('atomic-only')
  async runAtomic(@Body() body: { id: string }) {
    await this.runMode(body.id);
  }

  @Post('reassigned-non-db')
  async reassignedNonDb(@Body() body: { id: string; accountId: string; flag: boolean }) {
    let current = { id: body.id, accountId: body.accountId };
    await this.prisma.$transaction(async (tx) => {
      if (body.flag) {
        current = await this.updateOrderInTx(current, tx);
      }
    });
    JSON.stringify(current);
  }

  @Post('reassigned-leaks-tx')
  async reassignedLeaksTx(@Body() body: { id: string; flag: boolean }) {
    let current: any = { id: body.id };
    await this.prisma.$transaction(async (tx) => {
      if (body.flag) {
        current = await this.leakTx(current, tx);
      }
    });
    JSON.stringify(current);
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

    // Typed flat model spread omits owning relation under H3 -> 0 havocs.
    let flat_body = Value::Array(process_body(&v, "OrdersController.createFlatParty").to_vec());
    assert_eq!(
        count_ops(&flat_body, "havoc"),
        0,
        "typed flat model spread should not havoc owning relation; uncovered={:#?}",
        ir.uncovered
    );

    // Models declaring the relation or an index signature must fail closed to havoc.
    for unsafe_proc in [
        "OrdersController.createUnsafeRelationParty",
        "OrdersController.createUnsafeIndexParty",
    ] {
        let body = Value::Array(process_body(&v, unsafe_proc).to_vec());
        assert!(
            count_ops(&body, "havoc") > 0,
            "{unsafe_proc} must fail closed to havoc"
        );
    }

    // `protected readonly atomic = true` keeps concrete boolean even with unrelated dynamic writes.
    let atomic_body = Value::Array(process_body(&v, "OrdersController.runAtomic").to_vec());
    assert_eq!(count_ops(&atomic_body, "havoc"), 0);
    let atomic_json = serde_json::to_string(&atomic_body).unwrap();
    assert!(
        atomic_json.contains("CONFIRMED"),
        "expected CONFIRMED write"
    );
    assert!(
        !atomic_json.contains("CANCELLED"),
        "dead non-atomic else branch should be pruned; body={atomic_body:#}"
    );

    // Reassigned local receiving return of DB-writing helper returning non-DB param stays non-DB.
    let ok_reassigned = Value::Array(process_body(&v, "OrdersController.reassignedNonDb").to_vec());
    assert_eq!(
        count_ops(&ok_reassigned, "havoc"),
        0,
        "reassigned non-DB helper result should not havoc; uncovered={:#?}",
        ir.uncovered
    );

    // Reassigned local receiving a helper that actually returns `tx` must still fail closed.
    let bad_reassigned =
        Value::Array(process_body(&v, "OrdersController.reassignedLeaksTx").to_vec());
    assert!(
        count_ops(&bad_reassigned, "havoc") > 0,
        "reassigned local receiving returned tx must fail closed to havoc"
    );
}

#[test]
fn abstract_and_di_overridden_callees_do_not_hide_array_mutations() {
    let dir = base_project("pr6-abstract-and-di-override-array");
    let root = &dir.0;

    write(
        root,
        "anabasis.promises.ts",
        r#"
import { promise } from 'anabasis';
import type { LedgerLine } from '@prisma/client';

promise<LedgerLine>('lines-are-fees', (l) => l.kind === 'FEE');
"#,
    );

    write(
        root,
        "src/enricher.ts",
        r#"
import { Injectable } from '@nestjs/common';
import { EntryKind, Prisma } from '@prisma/client';

export abstract class EntryEnricher {
  abstract enrich(entries: Prisma.LedgerLineCreateManyInput[], orderId: string): void;
}

@Injectable()
export class DefaultEntryEnricher extends EntryEnricher {
  enrich(entries: Prisma.LedgerLineCreateManyInput[], orderId: string) {
    entries.push({
      accountId: 'acc',
      orderId,
      kind: EntryKind.DEBIT,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 2,
    });
  }
}

@Injectable()
export class ConcreteEnricher {
  inspect(entries: Prisma.LedgerLineCreateManyInput[], _orderId: string) {
    return entries.length;
  }
}

@Injectable()
export class MutatingEnricher {
  inspect(entries: Prisma.LedgerLineCreateManyInput[], orderId: string) {
    entries.push({
      accountId: 'acc',
      orderId,
      kind: EntryKind.DEBIT,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 2,
    });
    return entries.length;
  }
}
"#,
    );

    write(
        root,
        "src/orders.controller.ts",
        r#"
import { Controller, Param, Post } from '@nestjs/common';
import { EntryKind, Prisma } from '@prisma/client';
import { PrismaService } from './prisma.service.js';
import { ConcreteEnricher, EntryEnricher } from './enricher.js';

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly enricher: EntryEnricher,
    private readonly concrete: ConcreteEnricher,
  ) {}

  @Post(':id/fee-abstract')
  async feeAbstract(@Param('id') id: string) {
    const entries: Prisma.LedgerLineCreateManyInput[] = [];
    entries.push({
      accountId: 'acc',
      orderId: id,
      kind: EntryKind.FEE,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 1,
    });
    this.enricher.enrich(entries, id);
    await this.prisma.ledgerLine.createMany({ data: entries });
  }

  @Post(':id/fee-override')
  async feeOverride(@Param('id') id: string) {
    const entries: Prisma.LedgerLineCreateManyInput[] = [];
    entries.push({
      accountId: 'acc',
      orderId: id,
      kind: EntryKind.FEE,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 1,
    });
    this.concrete.inspect(entries, id);
    await this.prisma.ledgerLine.createMany({ data: entries });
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
import {
  ConcreteEnricher,
  DefaultEntryEnricher,
  EntryEnricher,
  MutatingEnricher,
} from './enricher.js';
import { OrdersController } from './orders.controller.js';

@Module({
  controllers: [OrdersController],
  providers: [
    PrismaService,
    { provide: EntryEnricher, useClass: DefaultEntryEnricher },
    { provide: ConcreteEnricher, useClass: MutatingEnricher },
  ],
})
export class AppModule {}
"#,
    );

    let ir = anabasis::extract(root).expect("extract");
    let v = serde_json::to_value(&ir).expect("json");

    for proc in [
        "OrdersController.feeAbstract",
        "OrdersController.feeOverride",
    ] {
        let body = Value::Array(process_body(&v, proc).to_vec());
        let saw_debit = body.to_string().contains("\"DEBIT\"");
        assert!(
            count_ops(&body, "havoc") > 0 || saw_debit,
            "{proc} must either fail closed to havoc or model the injected DEBIT entry when callee is abstract or DI-overridden; body={body:#}"
        );
    }

    let report =
        anabasis::check_project(root, anabasis::check::Checker::everystate(), None).expect("check");
    let promise = report
        .promises
        .iter()
        .find(|p| p.promise == "lines-are-fees")
        .expect("lines-are-fees verdict");
    assert_eq!(
        promise.verdict,
        anabasis::check::Verdict::Violated,
        "promise must be Violated, never Holds; got {:?}",
        promise.verdict
    );
}

#[test]
fn shadowed_ctor_param_implements_and_aliased_di_override_fail_closed() {
    let dir = base_project("pr6-r2-shadow-impl-alias-array");
    let root = &dir.0;

    write(
        root,
        "anabasis.promises.ts",
        r#"
import { promise } from 'anabasis';
import type { LedgerLine } from '@prisma/client';

promise<LedgerLine>('lines-are-fees', (l) => l.kind === 'FEE');
"#,
    );

    write(
        root,
        "src/helpers.ts",
        r#"
import { Injectable } from '@nestjs/common';
import { EntryKind, Prisma } from '@prisma/client';

export class ShadowDecl {
  inspect(entries: Prisma.LedgerLineCreateManyInput[], orderId: string) {
    entries.push({
      accountId: 'acc',
      orderId,
      kind: EntryKind.DEBIT,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 2,
    });
  }
}

@Injectable()
export class ShadowParam {
  inspect(entries: Prisma.LedgerLineCreateManyInput[], _orderId: string) {
    return entries.length;
  }
  create(): ShadowDecl {
    return new ShadowDecl();
  }
}

export class ImplTarget {
  inspect(entries: Prisma.LedgerLineCreateManyInput[], _orderId: string) {
    return entries.length;
  }
}

export class ImplMutating implements ImplTarget {
  inspect(entries: Prisma.LedgerLineCreateManyInput[], orderId: string) {
    entries.push({
      accountId: 'acc',
      orderId,
      kind: EntryKind.DEBIT,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 2,
    });
    return entries.length;
  }
}

@Injectable()
export class AliasEnricher {
  inspect(entries: Prisma.LedgerLineCreateManyInput[], _orderId: string) {
    return entries.length;
  }
}

@Injectable()
export class AliasMutating {
  inspect(entries: Prisma.LedgerLineCreateManyInput[], orderId: string) {
    entries.push({
      accountId: 'acc',
      orderId,
      kind: EntryKind.DEBIT,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 2,
    });
    return entries.length;
  }
}
"#,
    );

    write(
        root,
        "src/orders.controller.ts",
        r#"
import { Controller, Param, Post } from '@nestjs/common';
import { EntryKind, Prisma } from '@prisma/client';
import { PrismaService } from './prisma.service.js';
import {
  AliasEnricher,
  ImplMutating,
  ImplTarget,
  ShadowDecl,
  ShadowParam,
} from './helpers.js';

@Controller('orders')
export class OrdersController {
  private readonly shadow: ShadowDecl;
  private readonly impl: ImplTarget;

  constructor(
    private readonly prisma: PrismaService,
    shadow: ShadowParam,
    private readonly aliased: AliasEnricher,
  ) {
    this.shadow = shadow.create();
    this.impl = new ImplMutating();
  }

  @Post(':id/shadow')
  async feeShadow(@Param('id') id: string) {
    const entries: Prisma.LedgerLineCreateManyInput[] = [];
    entries.push({
      accountId: 'acc',
      orderId: id,
      kind: EntryKind.FEE,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 1,
    });
    this.shadow.inspect(entries, id);
    await this.prisma.ledgerLine.createMany({ data: entries });
  }

  @Post(':id/impl')
  async feeImpl(@Param('id') id: string) {
    const entries: Prisma.LedgerLineCreateManyInput[] = [];
    entries.push({
      accountId: 'acc',
      orderId: id,
      kind: EntryKind.FEE,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 1,
    });
    this.impl.inspect(entries, id);
    await this.prisma.ledgerLine.createMany({ data: entries });
  }

  @Post(':id/alias')
  async feeAlias(@Param('id') id: string) {
    const entries: Prisma.LedgerLineCreateManyInput[] = [];
    entries.push({
      accountId: 'acc',
      orderId: id,
      kind: EntryKind.FEE,
      direction: 'DEBIT',
      amount: '1.0000',
      sequence: 1,
    });
    this.aliased.inspect(entries, id);
    await this.prisma.ledgerLine.createMany({ data: entries });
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
import { AliasEnricher as AE, AliasMutating, ShadowParam } from './helpers.js';
import { OrdersController } from './orders.controller.js';

@Module({
  controllers: [OrdersController],
  providers: [
    PrismaService,
    ShadowParam,
    { provide: AE, useClass: AliasMutating },
  ],
})
export class AppModule {}
"#,
    );

    let ir = anabasis::extract(root).expect("extract");
    let v = serde_json::to_value(&ir).expect("json");

    for proc in [
        "OrdersController.feeShadow",
        "OrdersController.feeImpl",
        "OrdersController.feeAlias",
    ] {
        let body = Value::Array(process_body(&v, proc).to_vec());
        let saw_debit = body.to_string().contains("\"DEBIT\"");
        assert!(
            count_ops(&body, "havoc") > 0 || saw_debit,
            "{proc} must either fail closed to havoc or model the injected DEBIT entry; body={body:#}"
        );
    }

    let report =
        anabasis::check_project(root, anabasis::check::Checker::everystate(), None).expect("check");
    let promise = report
        .promises
        .iter()
        .find(|p| p.promise == "lines-are-fees")
        .expect("lines-are-fees verdict");
    assert_eq!(
        promise.verdict,
        anabasis::check::Verdict::Violated,
        "promise must be Violated, never Holds; got {:?}",
        promise.verdict
    );
}
