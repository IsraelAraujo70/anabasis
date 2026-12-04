//! Precision, soundness, and table-driven tests for #127:
//! 1. Back-relation exclusion in nested write payloads (`excludes_back_relation`)
//! 2. Bulk write payloads (`nested_writes = false`, nested `createMany` / `updateMany`)
//! 3. Fail-closed guards: third tracked entity, 2-hop cycles, multiple named
//!    relations between the same pair, self-relations, `ON DELETE CASCADE` chains
//!    on non-`create_only` payloads, ambiguous `@relation` syntax, and
//!    `ON UPDATE CASCADE` (`parent_rekeyed`) via `updateMany` / nested `updateMany`.

mod common;

use std::fs;
use std::path::Path;

use anabasis::adapter::prisma::schema::{self, RelationName};
use anabasis::ir::{Key, Lock, Op};

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

fn write_project(dir: &Path, schema_src: &str, config: &str, controller: &str) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src")).expect("src dir");
    fs::write(dir.join("anabasis.toml"), config).expect("config");
    fs::write(dir.join("prisma/schema.prisma"), schema_src).expect("schema");
    fs::write(dir.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma service");
    fs::write(dir.join("src/app.controller.ts"), controller).expect("controller");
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
        .unwrap_or_else(|| panic!("missing process {proc_id} in {:?}", ir.processes));
    let mut ops = Vec::new();
    collect_ops(&proc.body, &mut ops);
    ops.into_iter()
        .filter_map(|op| match op {
            Op::Havoc { entity, .. } => Some(entity.clone()),
            _ => None,
        })
        .collect()
}

fn process_locks(ir: &anabasis::ir::Ir, proc_id: &str) -> Vec<Lock> {
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == proc_id)
        .unwrap_or_else(|| panic!("missing process {proc_id}"));
    let mut ops = Vec::new();
    collect_ops(&proc.body, &mut ops);
    ops.into_iter()
        .filter_map(|op| match op {
            Op::Lock { lock, .. } => Some(lock.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn schema_inverse_relation_handles_named_self_and_ambiguous_cases() {
    let s = schema::parse(
        r#"
datasource db {
  provider = "postgresql"
}

model Order {
  id         String        @id @default(uuid())
  lines      OrderLine[]
  billingId  String?
  billing    Address?      @relation("Billing", fields: [billingId], references: [id])
  shippingId String?
  shipping   Address?      @relation(name: "Shipping", fields: [shippingId], references: [id])
  defaultId  String?
  defaultAdr Address?      @relation(fields: [defaultId], references: [id], map: "fk_default_addr")
  profile    OrderProfile?
  tags       Tag[]
}

model OrderLine {
  id      String @id @default(uuid())
  orderId String
  order   Order  @relation(fields: [orderId], references: [id])
}

model Address {
  id             String  @id @default(uuid())
  billingOrders  Order[] @relation("Billing")
  shippingOrders Order[] @relation(name: "Shipping")
  defaultOrders  Order[]
}

model OrderProfile {
  id      String @id @default(uuid())
  orderId String @unique
  order   Order  @relation(fields: [orderId], references: [id])
}

model Tag {
  id     String  @id @default(uuid())
  orders Order[]
}

model Node {
  id       String  @id @default(uuid())
  parentId String?
  parent   Node?   @relation("Tree", fields: [parentId], references: [id])
  children Node[]  @relation("Tree")
  peersA   Node[]  @relation("Peers")
  peersB   Node[]  @relation("Peers")
}
"#,
    )
    .expect("schema parses");

    let idx = |name: &str| s.models.iter().position(|m| m.name == name).unwrap();
    let inv = |m: &str, f: &str| {
        s.inverse_relation(idx(m), f).map(|(tm, tf)| {
            (
                s.models[tm].name.as_str(),
                s.models[tm].fields[tf].name.as_str(),
            )
        })
    };

    assert_eq!(inv("Order", "lines"), Some(("OrderLine", "order")));
    assert_eq!(inv("OrderLine", "order"), Some(("Order", "lines")));
    assert_eq!(inv("Order", "billing"), Some(("Address", "billingOrders")));
    assert_eq!(inv("Address", "billingOrders"), Some(("Order", "billing")));
    assert_eq!(
        inv("Order", "shipping"),
        Some(("Address", "shippingOrders"))
    );
    assert_eq!(
        inv("Address", "shippingOrders"),
        Some(("Order", "shipping"))
    );
    assert_eq!(
        inv("Order", "defaultAdr"),
        Some(("Address", "defaultOrders"))
    );
    assert_eq!(inv("Order", "profile"), Some(("OrderProfile", "order")));
    assert_eq!(inv("OrderProfile", "order"), Some(("Order", "profile")));
    assert_eq!(inv("Order", "tags"), Some(("Tag", "orders")));
    assert_eq!(inv("Tag", "orders"), Some(("Order", "tags")));
    assert_eq!(inv("Node", "parent"), Some(("Node", "children")));
    assert_eq!(inv("Node", "children"), Some(("Node", "parent")));
    assert_eq!(inv("Node", "peersA"), Some(("Node", "peersB")));
    assert_eq!(inv("Node", "peersB"), Some(("Node", "peersA")));

    // Ambiguous / broken schemas must fail closed to None.
    let amb = schema::parse(
        r#"
datasource db {
  provider = "postgresql"
}

model BadSelf {
  id       String    @id
  parentId String?
  parent   BadSelf?  @relation(fields: [parentId], references: [id])
  children BadSelf[]
}

model Escaped {
  id   String       @id
  kids EscapedKid[] @relation(name: "a\"b")
}

model EscapedKid {
  id        String  @id
  escapedId String
  escaped   Escaped @relation(name: "a\"b", fields: [escapedId], references: [id])
}
"#,
    )
    .expect("ambiguous schema parses");
    assert_eq!(amb.inverse_relation(0, "parent"), None);
    assert_eq!(amb.inverse_relation(0, "children"), None);
    assert_eq!(
        amb.models[1].field("kids").unwrap().relation_name,
        RelationName::Unknown
    );
    assert_eq!(amb.inverse_relation(1, "kids"), None);
    assert_eq!(amb.inverse_relation(2, "escaped"), None);
}

#[test]
fn nested_create_update_upsert_connect_or_create_omit_back_relation() {
    let schema_src = r#"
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
  id         String        @id @default(uuid())
  status     OrderStatus   @default(PENDING)
  customerId String
  totalCents Int
  lines      OrderLine[]
  profile    OrderProfile?
  tags       Tag[]
}

model OrderLine {
  id        String   @id @default(uuid())
  orderId   String
  order     Order    @relation(fields: [orderId], references: [id])
  sku       String
  quantity  Int
  productId String?
  product   Product? @relation(fields: [productId], references: [id])
}

model Product {
  id    String      @id @default(uuid())
  name  String
  lines OrderLine[]
}

model OrderProfile {
  id      String @id @default(uuid())
  orderId String @unique
  order   Order  @relation(fields: [orderId], references: [id])
  note    String
}

model Tag {
  id     String  @id @default(uuid())
  label  String
  orders Order[]
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('create-lines')
  createLines(@Body() body: { customerId: string; totalCents: number; lines: any }) {
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        lines: { create: body.lines },
      },
    });
  }

  @Post('create-profile-and-tags')
  createProfileAndTags(@Body() body: { customerId: string; totalCents: number; profile: any; tags: any }) {
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        profile: { create: body.profile },
        tags: { create: body.tags },
      },
    });
  }

  @Post(':id/update-line')
  updateLine(@Param('id') id: string, @Body() body: { lineId: string; patch: any }) {
    return this.prisma.order.update({
      where: { id, status: 'PENDING' },
      data: {
        status: 'PAID',
        lines: { update: { where: { id: body.lineId }, data: body.patch } },
      },
    });
  }

  @Post(':id/upsert-line')
  upsertLine(@Param('id') id: string, @Body() body: { lineId: string; create: any; update: any }) {
    return this.prisma.order.update({
      where: { id, status: 'PENDING' },
      data: {
        status: 'PAID',
        lines: { upsert: { where: { id: body.lineId }, create: body.create, update: body.update } },
      },
    });
  }

  @Post('connect-or-create')
  connectOrCreate(@Body() body: { customerId: string; totalCents: number; lineId: string; line: any }) {
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        lines: { connectOrCreate: { where: { id: body.lineId }, create: body.line } },
      },
    });
  }

  // Opaque relation input itself (not `{ create: ... }`) must stay fail-closed.
  @Post('opaque-relation-input')
  opaqueRelationInput(@Body() body: { customerId: string; totalCents: number; linesInput: any }) {
    return this.prisma.order.create({
      data: {
        customerId: body.customerId,
        totalCents: body.totalCents,
        lines: body.linesInput,
      },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-backrel");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    for proc in [
        "AppController.createLines",
        "AppController.createProfileAndTags",
        "AppController.updateLine",
        "AppController.upsertLine",
        "AppController.connectOrCreate",
    ] {
        assert_eq!(
            process_havocs(&ir, proc),
            Vec::<String>::new(),
            "{proc} should not havoc Order"
        );
    }
    assert_eq!(
        process_havocs(&ir, "AppController.opaqueRelationInput"),
        vec!["Order"],
        "opaque relation input itself must remain havoc"
    );
}

#[test]
fn third_tracked_entity_and_two_hop_cycle_fail_closed() {
    // (a1) Order -> OrderLine -> Product (Product is tracked, no back-edge to Order):
    // Order is NOT havocked, Product IS havocked.
    let schema_third = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
  CANCELLED
}

enum ProductStatus {
  ACTIVE
  ARCHIVED
}

model Order {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
  lines  OrderLine[]
}

model OrderLine {
  id        String   @id @default(uuid())
  orderId   String
  order     Order    @relation(fields: [orderId], references: [id])
  productId String?
  product   Product? @relation(fields: [productId], references: [id])
}

model Product {
  id     String        @id @default(uuid())
  status ProductStatus @default(ACTIVE)
  lines  OrderLine[]
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]

[entities.Product]
terminal = ["ARCHIVED"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('create-lines')
  createLines(@Body() body: { lines: any }) {
    return this.prisma.order.create({
      data: { lines: { create: body.lines } },
    });
  }

  // Opaque wrapper in `or_whole` (`update: { ...rest }` where `product` was
  // destructured out of the wrapper, NOT `data`) can still hide `data: { product }`.
  @Post(':id/opaque-or-whole')
  opaqueOrWhole(@Param('id') id: string, @Body() body: Record<string, any>) {
    const { product, ...rest } = body;
    return this.prisma.order.update({
      where: { id, status: 'PENDING' },
      data: { status: 'PAID', lines: { update: { ...rest } } },
    });
  }

  // Nested createMany / updateMany accept NO relation fields at all, so
  // neither Order nor Product is havocked.
  @Post('create-many-lines')
  createManyLines(@Body() body: { lines: any }) {
    return this.prisma.order.create({
      data: { lines: { createMany: { data: body.lines } } },
    });
  }

  @Post(':id/update-many-lines')
  updateManyLines(@Param('id') id: string, @Body() body: { patch: any }) {
    return this.prisma.order.update({
      where: { id, status: 'PENDING' },
      data: { status: 'PAID', lines: { updateMany: { where: {}, data: body.patch } } },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-third-entity");
    write_project(&dir.0, schema_third, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    assert_eq!(
        process_havocs(&ir, "AppController.createLines"),
        vec!["Product"],
        "third entity reachable through a different relation must still be havocked, while Order is not"
    );
    assert_eq!(
        process_havocs(&ir, "AppController.opaqueOrWhole"),
        vec!["Product"],
        "opaque or_whole update wrapper without absent `data` must still havoc Product"
    );
    assert_eq!(
        process_havocs(&ir, "AppController.createManyLines"),
        Vec::<String>::new(),
        "nested createMany accepts no relation fields"
    );
    assert_eq!(
        process_havocs(&ir, "AppController.updateManyLines"),
        Vec::<String>::new(),
        "nested updateMany accepts no relation fields"
    );

    // (a2) 2-hop cycle back into Order: Order -> OrderLine -> Product -> featuredOrders -> Order.
    let schema_cycle = r#"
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
  id                String      @id @default(uuid())
  status            OrderStatus @default(PENDING)
  lines             OrderLine[]
  featuredProductId String?
  featuredProduct   Product?    @relation(fields: [featuredProductId], references: [id])
}

model OrderLine {
  id        String   @id @default(uuid())
  orderId   String
  order     Order    @relation(fields: [orderId], references: [id])
  productId String?
  product   Product? @relation(fields: [productId], references: [id])
}

model Product {
  id             String      @id @default(uuid())
  lines          OrderLine[]
  featuredOrders Order[]
}
"#;
    let config_order = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]
"#;
    let controller_cycle = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('create-lines')
  createLines(@Body() body: { lines: any }) {
    return this.prisma.order.create({
      data: { lines: { create: body.lines } },
    });
  }
}
"#;
    let dir_cycle = common::TempDir::new("nested-two-hop-cycle");
    write_project(&dir_cycle.0, schema_cycle, config_order, controller_cycle);
    let ir_cycle = anabasis::extract(&dir_cycle.0).expect("extract");
    assert_eq!(
        process_havocs(&ir_cycle, "AppController.createLines"),
        vec!["Order"],
        "2-hop cycle Order -> OrderLine -> Product -> Order must still havoc Order"
    );
}

#[test]
fn multiple_named_relations_between_same_models_keep_sibling_relation() {
    let schema_src = r#"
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
  status     OrderStatus @default(PENDING)
  billingId  String?
  billing    Address?    @relation("Billing", fields: [billingId], references: [id])
  shippingId String?
  shipping   Address?    @relation(name: "Shipping", fields: [shippingId], references: [id])
}

model Address {
  id             String  @id @default(uuid())
  city           String
  billingOrders  Order[] @relation("Billing")
  shippingOrders Order[] @relation(name: "Shipping")
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]
"#;
    let controller = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('billing')
  createWithBilling(@Body() body: { billing: any }) {
    return this.prisma.order.create({
      data: { billing: { create: body.billing } },
    });
  }

  @Post('shipping')
  createWithShipping(@Body() body: { shipping: any }) {
    return this.prisma.order.create({
      data: { shipping: { create: body.shipping } },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-multi-rel");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    // AddressCreateWithoutBillingOrdersInput keeps `shippingOrders`, which writes Order!
    assert_eq!(
        process_havocs(&ir, "AppController.createWithBilling"),
        vec!["Order"],
        "sibling relation shippingOrders must still havoc Order"
    );
    assert_eq!(
        process_havocs(&ir, "AppController.createWithShipping"),
        vec!["Order"],
        "sibling relation billingOrders must still havoc Order"
    );
}

#[test]
fn self_relations_fail_closed_directly_and_through_two_hop_reentry() {
    // (c1) Direct self-relation on tracked Node: Node -> children -> Node must havoc Node.
    let schema_direct = r#"
datasource db {
  provider = "postgresql"
}

enum NodeStatus {
  OPEN
  CLOSED
}

model Node {
  id       String     @id @default(uuid())
  status   NodeStatus @default(OPEN)
  parentId String?
  parent   Node?      @relation("Tree", fields: [parentId], references: [id])
  children Node[]     @relation("Tree")
}
"#;
    let config_direct = r#"
[entities.Node]
terminal = ["CLOSED"]
"#;
    let controller_direct = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('nodes')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  createWithChildren(@Body() body: { children: any }) {
    return this.prisma.node.create({
      data: { children: { create: body.children } },
    });
  }
}
"#;
    let dir_direct = common::TempDir::new("nested-self-direct");
    write_project(
        &dir_direct.0,
        schema_direct,
        config_direct,
        controller_direct,
    );
    let ir_direct = anabasis::extract(&dir_direct.0).expect("extract");
    assert_eq!(
        process_havocs(&ir_direct, "AppController.createWithChildren"),
        vec!["Node"],
        "nested create on self-relation must still havoc Node"
    );

    // (c2) Untracked self-related Node reachable from tracked Order:
    // Order.rootNode -> NodeCreateWithoutOrderInput -> children -> NodeCreateWithoutParentInput
    // REGAINS the `order` field! Must still havoc Order!
    let schema_reentry = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  SHIPPED
}

model Order {
  id       String      @id @default(uuid())
  status   OrderStatus @default(PENDING)
  rootNode Node?
}

model Node {
  id       String  @id @default(uuid())
  orderId  String? @unique
  order    Order?  @relation(fields: [orderId], references: [id])
  parentId String?
  parent   Node?   @relation("Tree", fields: [parentId], references: [id])
  children Node[]  @relation("Tree")
}
"#;
    let config_reentry = r#"
[entities.Order]
terminal = ["SHIPPED"]
"#;
    let controller_reentry = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  createWithTree(@Body() body: { rootNode: any }) {
    return this.prisma.order.create({
      data: { rootNode: { create: body.rootNode } },
    });
  }
}
"#;
    let dir_reentry = common::TempDir::new("nested-self-reentry");
    write_project(
        &dir_reentry.0,
        schema_reentry,
        config_reentry,
        controller_reentry,
    );
    let ir_reentry = anabasis::extract(&dir_reentry.0).expect("extract");
    assert_eq!(
        process_havocs(&ir_reentry, "AppController.createWithTree"),
        vec!["Order"],
        "self-relation reentry regains `Node.order` and must havoc Order"
    );
}

#[test]
fn non_create_only_fk_cascade_chain_fails_closed_while_create_only_stays_precise() {
    // Order (owns FK to Customer) -> Customer (owns FK to Tenant) -> Tenant.
    // In `order.update({ data: { customer: { update: opaque } } })`, opaque can
    // carry `{ tenant: { delete: true } }`, cascading Tenant -> Customer -> Order.
    // In `order.create({ data: { customer: { create: opaque } } })`, Prisma's
    // CreateNested* inputs have no delete/update and cannot cascade to Order.
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
}

model Tenant {
  id        String     @id @default(uuid())
  customers Customer[]
}

model Customer {
  id       String  @id @default(uuid())
  tenantId String?
  tenant   Tenant? @relation(fields: [tenantId], references: [id])
  orders   Order[]
}

model Order {
  id         String      @id @default(uuid())
  status     OrderStatus @default(PENDING)
  customerId String?
  customer   Customer?   @relation(fields: [customerId], references: [id])
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('create-with-customer')
  createWithCustomer(@Body() body: { customer: any }) {
    return this.prisma.order.create({
      data: { customer: { create: body.customer } },
    });
  }

  @Post(':id/update-customer')
  updateCustomer(@Param('id') id: string, @Body() body: { customer: any }) {
    return this.prisma.order.update({
      where: { id, status: 'PENDING' },
      data: { status: 'PAID', customer: { update: body.customer } },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-cascade-chain");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    assert_eq!(
        process_havocs(&ir, "AppController.createWithCustomer"),
        Vec::<String>::new(),
        "create_only nested customer create cannot delete Tenant or cascade back to Order"
    );
    assert_eq!(
        process_havocs(&ir, "AppController.updateCustomer"),
        vec!["Order"],
        "nested update on Customer can delete Tenant and cascade back to Order"
    );
}

#[test]
fn bulk_writes_skip_nested_relations_while_preserving_parent_rekeyed() {
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum Status {
  OPEN
  DONE
}

model Shelf {
  id    String @id @default(uuid())
  code  String @unique
  label String @default("")
  tabs  Tab[]
}

model Tab {
  id        String @id @default(uuid())
  shelfCode String
  shelf     Shelf  @relation(fields: [shelfCode], references: [code])
  status    Status @default(OPEN)
}

model Cabinet {
  id      String   @id @default(uuid())
  code    String   @unique
  binders Binder[]
}

model Binder {
  id          String  @id @default(uuid())
  cabinetCode String
  cabinet     Cabinet @relation(fields: [cabinetCode], references: [code])
  status      Status  @default(OPEN)
}

model CleanShelf {
  id    String     @id @default(uuid())
  code  String     @unique
  label String     @default("")
  tabs  CleanTab[]
}

model CleanTab {
  id        String     @id @default(uuid())
  shelfCode String
  shelf     CleanShelf @relation(fields: [shelfCode], references: [code])
  status    Status     @default(OPEN)
}

model Dresser {
  id      String   @id @default(uuid())
  drawers Drawer[]
}

model Drawer {
  id        String  @id @default(uuid())
  dresserId String
  dresser   Dresser @relation(fields: [dresserId], references: [id])
  socks     Sock[]
}

model Sock {
  id       String @id @default(uuid())
  drawerId String
  drawer   Drawer @relation(fields: [drawerId], references: [id])
  status   Status @default(OPEN)
}

model TrackedParent {
  id       String         @id @default(uuid())
  code     String         @unique
  status   Status         @default(OPEN)
  children TrackedChild[]
}

model TrackedChild {
  id         String        @id @default(uuid())
  parentCode String
  parent     TrackedParent @relation(fields: [parentCode], references: [code])
  status     Status        @default(OPEN)
}
"#;
    let config = r#"
[entities.Tab]
terminal = ["DONE"]

[entities.Binder]
terminal = ["DONE"]

[entities.CleanTab]
terminal = ["DONE"]

[entities.Sock]
terminal = ["DONE"]

[entities.TrackedParent]
terminal = ["DONE"]

[entities.TrackedChild]
terminal = ["DONE"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller()
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  // Top-level bulk writes on untracked Shelf must NOT havoc Tab,
  // while updating Shelf.code via updateMany MUST still trigger parent_rekeyed.
  @Post('shelves/bulk-create')
  bulkCreateShelves(@Body() body: { rows: any }) {
    return this.prisma.shelf.createMany({ data: body.rows });
  }

  @Post('shelves/bulk-create-return')
  bulkCreateReturnShelves(@Body() body: { rows: any }) {
    return this.prisma.shelf.createManyAndReturn({ data: body.rows });
  }

  @Post('shelves/bulk-rename')
  bulkRenameShelves(@Body() body: { code: string; next: string }) {
    return this.prisma.shelf.updateMany({
      where: { code: body.code },
      data: { code: body.next },
    });
  }

  @Post('tabs/:id/done')
  finishTab(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const tab = await tx.tab.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Shelf" WHERE code = ${tab.shelfCode} FOR UPDATE`;
      return tx.tab.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  // `updateManyAndReturn` with opaque `data` on untracked Cabinet must NOT havoc
  // Binder, while still triggering parent_rekeyed on Cabinet -> Binder.cabinetCode.
  @Post('cabinets/bulk-rename-return')
  bulkRenameReturnCabinets(@Body() body: { patch: any }) {
    return this.prisma.cabinet.updateManyAndReturn({
      where: {},
      data: body.patch,
    });
  }

  @Post('binders/:id/done')
  finishBinder(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const binder = await tx.binder.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Cabinet" WHERE code = ${binder.cabinetCode} FOR UPDATE`;
      return tx.binder.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  // Control: updating a non-referenced column via updateMany keeps the parent lock known.
  @Post('clean-shelves/relabel')
  relabelCleanShelves(@Body() body: { label: string }) {
    return this.prisma.cleanShelf.updateMany({
      where: {},
      data: { label: body.label },
    });
  }

  @Post('clean-tabs/:id/done')
  finishCleanTab(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const tab = await tx.cleanTab.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "CleanShelf" WHERE code = ${tab.shelfCode} FOR UPDATE`;
      return tx.cleanTab.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  // Nested updateMany on untracked Drawer must NOT havoc Sock,
  // while still triggering parent_rekeyed on Drawer -> Sock.drawerId.
  @Post('dressers/:id/renumber-many')
  renumberMany(@Param('id') id: string, @Body() body: { newId: string }) {
    return this.prisma.dresser.update({
      where: { id },
      data: { drawers: { updateMany: { where: {}, data: { id: body.newId } } } },
    });
  }

  @Post('socks/:id/done')
  finishSock(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const sock = await tx.sock.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Drawer" WHERE id = ${sock.drawerId} FOR UPDATE`;
      return tx.sock.update({ where: { id }, data: { status: 'DONE' } });
    });
  }

  // Tracked parent bulk writes with opaque data must NOT falsely havoc TrackedChild.
  @Post('parents/bulk-update')
  bulkUpdateParents(@Body() body: { patch: any }) {
    return this.prisma.trackedParent.updateMany({
      where: { status: 'OPEN' },
      data: { status: 'DONE', ...body.patch },
    });
  }

  @Post('parents/bulk-create')
  bulkCreateParents(@Body() body: { patch: any }) {
    return this.prisma.trackedParent.createMany({
      data: [{ ...body.patch, status: 'OPEN' }],
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-bulk-rekey");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    // None of the bulk writes should emit spurious related-entity havocs.
    for proc in [
        "AppController.bulkCreateShelves",
        "AppController.bulkCreateReturnShelves",
        "AppController.bulkRenameShelves",
        "AppController.bulkRenameReturnCabinets",
        "AppController.relabelCleanShelves",
        "AppController.renumberMany",
        "AppController.bulkUpdateParents",
        "AppController.bulkCreateParents",
    ] {
        assert_eq!(
            process_havocs(&ir, proc),
            Vec::<String>::new(),
            "{proc} must not emit spurious related-entity havoc"
        );
    }

    // All three rekeyed parent-row locks must be downgraded to `Key::Unknown`.
    for proc in [
        "AppController.finishTab",
        "AppController.finishBinder",
        "AppController.finishSock",
    ] {
        let locks = process_locks(&ir, proc);
        assert_eq!(
            locks,
            vec![Lock::Key { key: Key::Unknown }],
            "{proc} parent lock must be unknown after updateMany rekey"
        );
    }

    // The control parent whose referenced column was not touched stays a known key lock.
    let clean_locks = process_locks(&ir, "AppController.finishCleanTab");
    assert!(
        matches!(
            clean_locks.as_slice(),
            [Lock::Key {
                key: Key::Known { .. }
            }]
        ),
        "untouched referenced column should keep known parent lock, got {clean_locks:?}"
    );
}

#[test]
fn tracked_child_nested_bulk_writes_still_havoc_the_child_itself() {
    // Even though nested `createMany` and `updateMany` do not descend into
    // further relation writes, they STILL stay in `nested.writes`, so if
    // `OrderLine` itself is tracked, it MUST still be havocked.
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  SHIPPED
}

enum LineStatus {
  OPEN
  PICKED
}

model Order {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
  lines  OrderLine[]
}

model OrderLine {
  id      String     @id @default(uuid())
  orderId String
  order   Order      @relation(fields: [orderId], references: [id])
  status  LineStatus @default(OPEN)
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED"]

[entities.OrderLine]
terminal = ["PICKED"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('create-many')
  createMany(@Body() body: { lines: any }) {
    return this.prisma.order.create({
      data: { lines: { createMany: { data: body.lines } } },
    });
  }

  @Post(':id/update-many')
  updateMany(@Param('id') id: string, @Body() body: { patch: any }) {
    return this.prisma.order.update({
      where: { id, status: 'PENDING' },
      data: { lines: { updateMany: { where: {}, data: body.patch } } },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-tracked-child-bulk");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    assert_eq!(
        process_havocs(&ir, "AppController.createMany"),
        vec!["OrderLine"],
        "nested createMany must still havoc tracked OrderLine without havocking Order"
    );
    assert_eq!(
        process_havocs(&ir, "AppController.updateMany"),
        vec!["OrderLine"],
        "nested updateMany must still havoc tracked OrderLine without havocking Order"
    );
}

#[test]
fn ambiguous_relation_name_and_default_table_settings_fail_closed() {
    // Unparseable `@relation(name: "a\"b")` must fail closed and havoc Order.
    let schema_ambiguous = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  SHIPPED
}

model Order {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
  lines  OrderLine[] @relation(name: "a\"b")
}

model OrderLine {
  id      String @id @default(uuid())
  orderId String
  order   Order  @relation(name: "a\"b", fields: [orderId], references: [id])
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED"]
"#;
    let controller = r#"
import { Body, Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create(@Body() body: { lines: any }) {
    return this.prisma.order.create({
      data: { lines: { create: body.lines } },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-ambiguous-rel");
    write_project(&dir.0, schema_ambiguous, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");
    assert_eq!(
        process_havocs(&ir, "AppController.create"),
        vec!["Order"],
        "ambiguous relation name must fail closed and havoc Order"
    );
}

#[test]
fn r1_on_update_cascade_into_tracked_field_fails_closed() {
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
  CANCELLED
}

model Org {
  id       String          @id @default(uuid())
  statuses StatusCatalog[]
}

model StatusCatalog {
  code   OrderStatus @id
  label  String
  orgId  String?
  org    Org?        @relation(fields: [orgId], references: [id])
  orders Order[]
}

model Order {
  id        String        @id @default(uuid())
  status    OrderStatus   @default(PENDING)
  statusRef StatusCatalog @relation(fields: [status], references: [code], onUpdate: Cascade)
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED", "CANCELLED"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller()
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('catalog/update-many')
  bulkUpdate(@Body() body: { patch: any }) {
    return this.prisma.statusCatalog.updateMany({ where: {}, data: body.patch });
  }

  @Post('catalog/update-many-return')
  bulkUpdateReturn(@Body() body: { patch: any }) {
    return this.prisma.statusCatalog.updateManyAndReturn({ where: {}, data: body.patch });
  }

  @Post('catalog/relabel')
  relabelOnly(@Body() body: { label: string }) {
    return this.prisma.statusCatalog.updateMany({ where: {}, data: { label: body.label } });
  }

  @Post('orders/:id/update-ref')
  updateRef(@Param('id') id: string, @Body() body: { patch: any }) {
    return this.prisma.order.update({
      where: { id },
      data: { statusRef: { update: body.patch } },
    });
  }

  @Post('orgs/:id/update-statuses')
  updateOrgStatuses(@Param('id') id: string, @Body() body: { patch: any }) {
    return this.prisma.org.update({
      where: { id },
      data: { statuses: { updateMany: { where: {}, data: body.patch } } },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-r1-cascade-tracked-col");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    for proc in [
        "AppController.bulkUpdate",
        "AppController.bulkUpdateReturn",
        "AppController.updateRef",
        "AppController.updateOrgStatuses",
    ] {
        assert_eq!(
            process_havocs(&ir, proc),
            vec!["Order"],
            "{proc} may cascade into Order.status and must havoc Order"
        );
    }
    assert_eq!(
        process_havocs(&ir, "AppController.relabelOnly"),
        Vec::<String>::new(),
        "updating non-referenced StatusCatalog.label does not cascade into Order.status"
    );
}

#[test]
fn r1_transitive_two_hop_on_update_cascade_downgrades_parent_lock() {
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum Status {
  OPEN
  DONE
}

model Org {
  id           String        @id @default(uuid())
  grandParents GrandParent[]
}

model GrandParent {
  id      String   @id @default(uuid())
  code    String   @unique
  orgId   String?
  org     Org?     @relation(fields: [orgId], references: [id])
  parents Parent[]
}

model Parent {
  id              String      @id @default(uuid())
  grandParentCode String      @unique
  grandParent     GrandParent @relation(fields: [grandParentCode], references: [code], onUpdate: Cascade)
  items           Item[]
}

model Item {
  id         String @id @default(uuid())
  parentCode String
  parent     Parent @relation(fields: [parentCode], references: [grandParentCode], onUpdate: Cascade)
  status     Status @default(OPEN)
}
"#;
    let config = r#"
[entities.Item]
terminal = ["DONE"]
"#;

    for (tag, writer) in [
        (
            "bulk",
            "return this.prisma.grandParent.updateMany({ where: {}, data: body.patch });",
        ),
        (
            "bulk-return",
            "return this.prisma.grandParent.updateManyAndReturn({ where: {}, data: body.patch });",
        ),
        (
            "nested-update",
            "return this.prisma.parent.update({ where: { id }, data: { grandParent: { update: body.patch } } });",
        ),
        (
            "nested-update-many",
            "return this.prisma.org.update({ where: { id }, data: { grandParents: { updateMany: { where: {}, data: body.patch } } } });",
        ),
    ] {
        let controller = format!(
            r#"
import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ PrismaService }} from './prisma.service.js';

@Controller()
export class AppController {{
  constructor(private readonly prisma: PrismaService) {{}}

  @Post('rekey/:id')
  rekey(@Param('id') id: string, @Body() body: {{ patch: any }}) {{
    {writer}
  }}

  @Post('items/:id/done')
  finishItem(@Param('id') id: string) {{
    return this.prisma.$transaction(async (tx) => {{
      const item = await tx.item.findUniqueOrThrow({{ where: {{ id }} }});
      await tx.$queryRaw`SELECT id FROM "Parent" WHERE "grandParentCode" = ${{item.parentCode}} FOR UPDATE`;
      return tx.item.update({{ where: {{ id }}, data: {{ status: 'DONE' }} }});
    }});
  }}
}}
"#
        );
        let dir = common::TempDir::new(&format!("nested-r1-2hop-{tag}"));
        write_project(&dir.0, schema_src, config, &controller);
        let ir = anabasis::extract(&dir.0).expect("extract");
        let locks = process_locks(&ir, "AppController.finishItem");
        assert_eq!(
            locks,
            vec![Lock::Key { key: Key::Unknown }],
            "2-hop ON UPDATE CASCADE ({tag}) must downgrade Item's parent lock to Unknown"
        );
    }
}

#[test]
fn r1_relation_whitespace_before_colon_preserves_fk_and_cascade() {
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
}

model Tenant {
  id        String     @id @default(uuid())
  customers Customer[]
}

model Customer {
  id       String  @id @default(uuid())
  tenantId String?
  tenant   Tenant? @relation(fields : [tenantId], references : [id], onDelete: Cascade)
  orders   Order[]
}

model Order {
  id         String      @id @default(uuid())
  status     OrderStatus @default(PENDING)
  customerId String?
  customer   Customer?   @relation(fields : [customerId], references : [id], onDelete: Cascade)
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/update-customer')
  updateCustomer(@Param('id') id: string, @Body() body: { customer: any }) {
    return this.prisma.order.update({
      where: { id, status: 'PENDING' },
      data: { status: 'PAID', customer: { update: body.customer } },
    });
  }
}
"#;
    let parsed = schema::parse(schema_src).expect("schema parses");
    assert_eq!(
        parsed
            .model("Order")
            .unwrap()
            .field("customer")
            .unwrap()
            .relation,
        Some((vec!["customerId".to_owned()], vec!["id".to_owned()]))
    );
    let dir = common::TempDir::new("nested-r1-ws-colon");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");
    assert_eq!(
        process_havocs(&ir, "AppController.updateCustomer"),
        vec!["Order"],
        "whitespace before `:` in @relation(fields : [...]) must still detect FK cascade back to Order"
    );

    // Non-M:N relation missing `fields:` on both sides must fail closed in inverse_relation.
    let broken = schema::parse(
        r#"
datasource db {
  provider = "postgresql"
}

model A {
  id String @id
  bs B[]
}

model B {
  id String @id
  a  A?
}
"#,
    )
    .expect("parses");
    assert_eq!(broken.inverse_relation(0, "bs"), None);
    assert_eq!(broken.inverse_relation(1, "a"), None);
}

#[test]
fn r2_parent_rekeyed_through_relation_input_fails_closed() {
    // Updating a referenced column on `Parent` via a relation input (`connect`,
    // `create`, `disconnect`) triggers `ON UPDATE CASCADE` into `Item.status`
    // (or `Item.parentCode`).
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum Status {
  OPEN
  DONE
}

model StatusCatalog {
  code    Status   @id
  parents Parent[]
}

model Parent {
  id         String         @id @default(uuid())
  statusCode Status?        @unique
  statusRef  StatusCatalog? @relation(fields: [statusCode], references: [code], onUpdate: Cascade)
  items      Item[]
}

model Item {
  id     String  @id @default(uuid())
  status Status  @default(OPEN)
  parent Parent? @relation(fields: [status], references: [statusCode], onUpdate: Cascade)
}
"#;
    let config = r#"
[entities.Item]
terminal = ["DONE"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller()
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('parents/:id/connect')
  viaConnect(@Param('id') id: string) {
    return this.prisma.parent.update({
      where: { id },
      data: { statusRef: { connect: { code: 'DONE' } } },
    });
  }

  @Post('parents/:id/create')
  viaCreate(@Param('id') id: string, @Body() body: { catalog: any }) {
    return this.prisma.parent.update({
      where: { id },
      data: { statusRef: { create: body.catalog } },
    });
  }

  @Post('parents/:id/disconnect')
  viaDisconnect(@Param('id') id: string) {
    return this.prisma.parent.update({
      where: { id },
      data: { statusRef: { disconnect: true } },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-r2-rel-input-rekey");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    for proc in [
        "AppController.viaConnect",
        "AppController.viaCreate",
        "AppController.viaDisconnect",
    ] {
        assert_eq!(
            process_havocs(&ir, proc),
            vec!["Item"],
            "{proc} updates Parent.statusCode via statusRef and must cascade havoc into Item"
        );
    }
}

#[test]
fn r2_non_fk_nested_connect_disconnect_set_connectorcreate_rekey_fails_closed() {
    // From the non-FK side (`Bucket.parents`), `connect`, `disconnect`, `set`,
    // and `connectOrCreate` update existing `Parent.bucketCode` rows, which
    // triggers `ON UPDATE CASCADE` into `Item.status`.
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum Status {
  OPEN
  DONE
}

model Bucket {
  id      String   @id @default(uuid())
  code    Status   @unique
  parents Parent[]
}

model Parent {
  id         String  @id @default(uuid())
  bucketCode Status? @unique
  bucket     Bucket? @relation(fields: [bucketCode], references: [code], onUpdate: Cascade)
  items      Item[]
}

model Item {
  id     String  @id @default(uuid())
  status Status  @default(OPEN)
  parent Parent? @relation(fields: [status], references: [bucketCode], onUpdate: Cascade)
}
"#;
    let config = r#"
[entities.Item]
terminal = ["DONE"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller()
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('buckets/:id/connect')
  viaConnect(@Param('id') id: string, @Body() body: { parentId: string }) {
    return this.prisma.bucket.update({
      where: { id },
      data: { parents: { connect: { id: body.parentId } } },
    });
  }

  @Post('buckets/:id/disconnect')
  viaDisconnect(@Param('id') id: string, @Body() body: { parentId: string }) {
    return this.prisma.bucket.update({
      where: { id },
      data: { parents: { disconnect: { id: body.parentId } } },
    });
  }

  @Post('buckets/:id/set')
  viaSet(@Param('id') id: string, @Body() body: { parentId: string }) {
    return this.prisma.bucket.update({
      where: { id },
      data: { parents: { set: [{ id: body.parentId }] } },
    });
  }

  @Post('buckets/connect-or-create')
  viaConnectOrCreate(@Body() body: { parentId: string }) {
    return this.prisma.bucket.create({
      data: {
        code: 'DONE',
        parents: { connectOrCreate: { where: { id: body.parentId }, create: {} } },
      },
    });
  }

  // Control: creating brand-new Parent rows cannot update existing Parent rows.
  @Post('buckets/create-only')
  viaCreateOnly() {
    return this.prisma.bucket.create({
      data: {
        code: 'DONE',
        parents: { create: {} },
      },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-r2-non-fk-rekey");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    for proc in [
        "AppController.viaConnect",
        "AppController.viaDisconnect",
        "AppController.viaSet",
        "AppController.viaConnectOrCreate",
    ] {
        assert_eq!(
            process_havocs(&ir, proc),
            vec!["Item"],
            "{proc} rekeys existing Parent rows from non-FK side and must havoc Item"
        );
    }
    assert_eq!(
        process_havocs(&ir, "AppController.viaCreateOnly"),
        Vec::<String>::new(),
        "creating a new Parent row cannot trigger ON UPDATE CASCADE on existing Item rows"
    );
}

#[test]
fn r2_concrete_nested_and_top_level_delete_cascades_to_tracked_children() {
    // Concrete nested `delete` / `deleteMany` and top-level `delete` / `deleteMany`
    // on untracked ancestors must propagate `ON DELETE CASCADE` / `SET NULL` to
    // tracked descendants holding an FK.
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
}

model Tenant {
  id        String     @id @default(uuid())
  customers Customer[]
}

model Customer {
  id       String  @id @default(uuid())
  tenantId String?
  tenant   Tenant? @relation(fields: [tenantId], references: [id], onDelete: Cascade)
  orders   Order[]
}

model Order {
  id         String      @id @default(uuid())
  status     OrderStatus @default(PENDING)
  customerId String?
  customer   Customer?   @relation(fields: [customerId], references: [id], onDelete: Cascade)
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED"]
"#;
    let controller = r#"
import { Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller()
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('orders/:id/delete-tenant')
  nestedGrandparentDelete(@Param('id') id: string) {
    return this.prisma.order.update({
      where: { id, status: 'PENDING' },
      data: {
        status: 'PAID',
        customer: { update: { tenant: { delete: true } } },
      },
    });
  }

  @Post('orders/:id/delete-customer')
  nestedParentDelete(@Param('id') id: string) {
    return this.prisma.order.update({
      where: { id },
      data: { customer: { delete: true } },
    });
  }

  @Post('tenants/:id/delete-customers')
  nestedDeleteMany(@Param('id') id: string) {
    return this.prisma.tenant.update({
      where: { id },
      data: { customers: { deleteMany: {} } },
    });
  }

  @Post('customers/:id/delete')
  topLevelDelete(@Param('id') id: string) {
    return this.prisma.customer.delete({ where: { id } });
  }

  @Post('tenants/delete-many')
  topLevelGrandparentDeleteMany() {
    return this.prisma.tenant.deleteMany({});
  }
}
"#;
    let dir = common::TempDir::new("nested-r2-delete-cascade");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    for proc in [
        "AppController.nestedGrandparentDelete",
        "AppController.nestedParentDelete",
        "AppController.nestedDeleteMany",
        "AppController.topLevelDelete",
        "AppController.topLevelGrandparentDeleteMany",
    ] {
        assert_eq!(
            process_havocs(&ir, proc),
            vec!["Order"],
            "{proc} must propagate ON DELETE cascade havoc to Order"
        );
    }
}

#[test]
fn r2_or_whole_update_with_scalar_data_field_preserves_sibling_relation_writes() {
    // When a 1:1 related model (`OrderMeta`) declares a scalar field named `data`,
    // `{ meta: { update: { data: { source: 'web' }, product: { update: ... } } } }`
    // is a direct `OrderMetaUpdateWithoutOrderInput`, NOT a `{ where, data }`
    // wrapper. Sibling relation writes (`product`) must not be dropped.
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  SHIPPED
}

enum ProductStatus {
  ACTIVE
  ARCHIVED
}

model Order {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
  meta   OrderMeta?
}

model OrderMeta {
  id        String   @id @default(uuid())
  orderId   String   @unique
  order     Order    @relation(fields: [orderId], references: [id])
  data      Json?
  productId String?
  product   Product? @relation(fields: [productId], references: [id])
}

model Product {
  id     String        @id @default(uuid())
  status ProductStatus @default(ACTIVE)
  metas  OrderMeta[]
}
"#;
    let config = r#"
[entities.Order]
terminal = ["SHIPPED"]

[entities.Product]
terminal = ["ARCHIVED"]
"#;
    let controller = r#"
import { Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('orders')
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/meta-and-product')
  updateMetaAndProduct(@Param('id') id: string) {
    return this.prisma.order.update({
      where: { id },
      data: {
        meta: {
          update: {
            data: { source: 'web' },
            product: { update: { status: 'ARCHIVED' } },
          },
        },
      },
    });
  }

  // Control: normal `{ where, data }` wrapper with no relation writes stays clean.
  @Post(':id/meta-only')
  updateMetaOnly(@Param('id') id: string) {
    return this.prisma.order.update({
      where: { id },
      data: {
        meta: {
          update: {
            where: { orderId: id },
            data: { data: { source: 'web' } },
          },
        },
      },
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-r2-or-whole-data");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    assert_eq!(
        process_havocs(&ir, "AppController.updateMetaAndProduct"),
        vec!["Product"],
        "scalar `data` field in direct 1:1 update payload must not hide sibling `product` write"
    );
    assert_eq!(
        process_havocs(&ir, "AppController.updateMetaOnly"),
        Vec::<String>::new(),
        "normal `{{ where, data }}` wrapper without relation writes must stay havoc-free"
    );
}

#[test]
fn r2_parent_rekeyed_catches_automatic_updated_at_cascade() {
    // Prisma writes `@updatedAt` automatically on every `update` / `updateMany`
    // even when `data` omits it. If a child FK references a `@unique @updatedAt`
    // column, `parent_rekeyed_at` must still mark the FK moved.
    let schema_src = r#"
datasource db {
  provider = "postgresql"
}

enum Status {
  OPEN
  DONE
}

model Parent {
  id        String   @id @default(uuid())
  label     String
  updatedAt DateTime @unique @updatedAt
  items     Item[]
}

model Item {
  id              String   @id @default(uuid())
  parentUpdatedAt DateTime
  parent          Parent   @relation(fields: [parentUpdatedAt], references: [updatedAt], onUpdate: Cascade)
  status          Status   @default(OPEN)
}
"#;
    let config = r#"
[entities.Item]
terminal = ["DONE"]
"#;
    let controller = r#"
import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller()
export class AppController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('parents/relabel')
  relabel(@Body() body: { label: string }) {
    return this.prisma.parent.updateMany({ where: {}, data: { label: body.label } });
  }

  @Post('items/:id/done')
  finishItem(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      const item = await tx.item.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Parent" WHERE "updatedAt" = ${item.parentUpdatedAt} FOR UPDATE`;
      return tx.item.update({ where: { id }, data: { status: 'DONE' } });
    });
  }
}
"#;
    let dir = common::TempDir::new("nested-r2-updated-at");
    write_project(&dir.0, schema_src, config, controller);
    let ir = anabasis::extract(&dir.0).expect("extract");

    let locks = process_locks(&ir, "AppController.finishItem");
    assert_eq!(
        locks,
        vec![Lock::Key { key: Key::Unknown }],
        "automatic @updatedAt write on Parent must downgrade Item's parent lock to Unknown"
    );
}
