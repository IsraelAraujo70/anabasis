//! Regression and soundness tests for issue #185:
//! - Memoized `Rc` DAG traversals across `value_reaches_db`, `func_reaches_db`,
//!   `value_contains`, `collect_mutable_ids`, `mark_value_sites`, `forget_random`,
//!   and `CondObj` argument helpers.
//! - Indexed class lookup in `class_field_db_written*` and shared project-wide
//!   indexes across `extract_once` fixpoint iterations.
//! - Soundness checks ensuring memoization never hides `lost_queues`, `havoc`,
//!   `Mutable`, `Sql`, `Reaching`, mutual-recursion taint, or `shared_db`
//!   propagation across files and subclasses.

mod common;

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anabasis::ir::Op;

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
"#;

const CONFIG: &str = r#"
[entities.Order]
terminal = ["CANCELLED"]
"#;

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

fn write_base(dir: &Path, config: &str) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src")).expect("src dir");
    fs::write(dir.join("anabasis.toml"), config).expect("config");
    fs::write(dir.join("prisma/schema.prisma"), SCHEMA).expect("schema");
    fs::write(dir.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma service");
}

fn has_havoc(ops: &[Op]) -> bool {
    ops.iter().any(|op| match op {
        Op::Havoc { .. } => true,
        Op::If {
            then, otherwise, ..
        } => has_havoc(then) || has_havoc(otherwise),
        Op::Transaction { body, .. } | Op::ForEach { body, .. } | Op::Block { body, .. } => {
            has_havoc(body)
        }
        _ => false,
    })
}

#[test]
fn dag_closure_taint_stays_linear_and_sound() {
    let dir = common::TempDir::new("perf-185-closures");
    write_base(&dir.0, CONFIG);
    let depth = 24;
    let mut src = String::from(
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function enqueueJob(fn: () => unknown): void;

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('safe')
  async safe(id: string, flag: boolean) {
    const f0 = () => id;
"#,
    );
    for i in 1..=depth {
        let _ = writeln!(
            src,
            "    const f{i} = () => (flag ? f{}() : f{}());",
            i - 1,
            i - 1
        );
    }
    let _ = writeln!(
        src,
        r#"    enqueueJob(f{depth});
    await this.prisma.order.update({{ where: {{ id }}, data: {{ status: 'PAID' }} }});
  }}

  @Post('tainted')
  async tainted(id: string, flag: boolean) {{
    const g0 = () => this.prisma.order.update({{ where: {{ id }}, data: {{ status: 'CANCELLED' }} }});"#
    );
    for i in 1..=depth {
        let _ = writeln!(
            src,
            "    const g{i} = () => (flag ? g{}() : g{}());",
            i - 1,
            i - 1
        );
    }
    let _ = writeln!(
        src,
        r#"    await enqueueJob(g{depth});
  }}
}}
"#
    );
    fs::write(dir.0.join("src/orders.controller.ts"), src).expect("controller");

    let start = Instant::now();
    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "closure DAG extraction took {:?}",
        start.elapsed()
    );

    let safe = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.safe")
        .expect("safe process");
    assert!(!has_havoc(&safe.body), "safe closure DAG must not havoc");

    let tainted = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.tainted")
        .expect("tainted process");
    assert!(
        has_havoc(&tainted.body),
        "DB-reaching closure DAG must still havoc"
    );
    assert_eq!(
        ir.uncovered.len(),
        1,
        "only tainted route should be uncovered, got: {:#?}",
        ir.uncovered
    );
}

#[test]
fn dag_mutual_recursion_cycle_never_caches_false_negative() {
    let dir = common::TempDir::new("perf-185-cycle");
    write_base(&dir.0, CONFIG);
    fs::write(
        dir.0.join("src/orders.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function enqueuePair(x: unknown, y: unknown): void;

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('cycle')
  async cycle(id: string, flag: boolean) {
    function ping(): unknown {
      if (flag) {
        return pong();
      }
      return this.prisma.order.update({ where: { id }, data: { status: 'PAID' } });
    }
    function pong(): unknown {
      return ping();
    }
    const wrapper = () => (flag ? pong() : ping());
    // Inspect `wrapper` (which visits `pong` -> `ping` -> `pong` cycle and `ping` -> DB),
    // then pass `pong` directly: `pong` must NOT have been cached as false.
    enqueuePair(wrapper, pong);
  }
}
"#,
    )
    .expect("controller");

    let ir = anabasis::extract(&dir.0).expect("extract");
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.cycle")
        .expect("cycle process");
    assert!(
        has_havoc(&proc.body),
        "mutually recursive DB-reaching closure must havoc"
    );
    assert!(
        !ir.uncovered.is_empty(),
        "mutually recursive DB-reaching closure must report uncovered"
    );
}

#[test]
fn dag_instance_and_mutable_taint_stay_linear_and_sound() {
    let dir = common::TempDir::new("perf-185-instance");
    write_base(&dir.0, CONFIG);
    let depth = 24;
    let mut src = String::from(
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function auditLog(x: unknown): void;

class CleanPair {
  constructor(public left: unknown, public right: unknown) {}
}

class TaintedPair {
  constructor(public left: unknown, public right: unknown) {}
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('clean')
  async clean(id: string, flag: boolean) {
    const box: Record<string, unknown> = {};
    box.tag = id;
    const p0 = new CleanPair(box, box);
"#,
    );
    for i in 1..=depth {
        let _ = writeln!(
            src,
            "    const p{i} = new CleanPair(p{}, p{});",
            i - 1,
            i - 1
        );
    }
    let _ = writeln!(
        src,
        r#"    const merged = flag ? p{depth} : p{depth};
    auditLog(merged);
    await this.prisma.order.update({{ where: {{ id }}, data: {{ status: 'PAID' }} }});
  }}

  @Post('tainted')
  async tainted(id: string, flag: boolean) {{
    const box: Record<string, unknown> = {{}};
    box.tag = id;
    const q0 = new TaintedPair(box, box);"#
    );
    for i in 1..=depth {
        let _ = writeln!(
            src,
            "    const q{i} = new TaintedPair(q{}, q{});",
            i - 1,
            i - 1
        );
    }
    let _ = writeln!(
        src,
        r#"    const merged = flag ? q{depth} : box;
    box.delegate = this.prisma.order;
    auditLog(merged);
  }}
}}
"#
    );
    fs::write(dir.0.join("src/orders.controller.ts"), src).expect("controller");

    let start = Instant::now();
    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "instance/mutable DAG extraction took {:?}",
        start.elapsed()
    );

    let clean = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.clean")
        .expect("clean process");
    assert!(!has_havoc(&clean.body), "clean instance DAG must not havoc");

    let tainted = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.tainted")
        .expect("tainted process");
    assert!(
        has_havoc(&tainted.body),
        "mutated container inside instance DAG must still havoc"
    );
    assert!(
        !ir.uncovered.is_empty(),
        "mutated container inside instance DAG must be uncovered"
    );
}

#[test]
fn dag_reaching_merge_and_sql_stay_linear_and_sound() {
    let dir = common::TempDir::new("perf-185-reaching-sql");
    write_base(&dir.0, CONFIG);
    let depth = 24;
    let mut src = String::from(
        r#"
import { Controller, Post } from '@nestjs/common';
import { Prisma } from '@prisma/client';
import { PrismaService } from './prisma.service';

declare const fallback: any;
declare function externalSql(x: unknown): any;

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('reaching')
  async reaching(id: string, flag: boolean) {
    const r0 = flag ? this.prisma.order : fallback;
"#,
    );
    for i in 1..=depth {
        let _ = writeln!(src, "    const r{i} = flag ? r{} : r{};", i - 1, i - 1);
    }
    let _ = writeln!(
        src,
        r#"    await r{depth}.update({{ where: {{ id }}, data: {{ status: 'PAID' }} }});
  }}

  @Post('sql-dag')
  async sqlDag(id: string, flag: boolean) {{
    const s0 = flag ? Prisma.sql`WHERE id = ${{id}}` : Prisma.sql`WHERE id = ${{id}}`;"#
    );
    for i in 1..=depth {
        let _ = writeln!(src, "    const s{i} = flag ? s{} : s{};", i - 1, i - 1);
    }
    let _ = writeln!(
        src,
        r#"    const frag = externalSql(s{depth});
    await this.prisma.$executeRaw`UPDATE "Order" SET status = 'PAID' ${{frag}}`;
  }}
}}
"#
    );
    fs::write(dir.0.join("src/orders.controller.ts"), src).expect("controller");

    let start = Instant::now();
    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "reaching/sql DAG extraction took {:?}",
        start.elapsed()
    );

    let reaching = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.reaching")
        .expect("reaching process");
    assert!(has_havoc(&reaching.body), "reaching DAG must havoc");

    let sql_dag = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.sqlDag")
        .expect("sqlDag process");
    assert!(
        has_havoc(&sql_dag.body),
        "dynamic SQL fragment through DAG must havoc"
    );
}

#[test]
fn dag_after_commit_lost_queue_soundness() {
    let dir = common::TempDir::new("perf-185-after-commit");
    let config = r#"
[entities.Order]
terminal = ["CANCELLED"]

[transactions]
wrappers = ["TxService.run"]
ambient = ["AmbientPrisma"]
"#;
    write_base(&dir.0, config);
    fs::write(
        dir.0.join("src/tx.service.ts"),
        r#"
import { AsyncLocalStorage } from 'node:async_hooks';
import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service';

export const txStore = new AsyncLocalStorage<{ tx: unknown; afterCommit: Array<() => Promise<void>> }>();

@Injectable()
export class AmbientPrisma {}

@Injectable()
export class TxService {
  constructor(private readonly prisma: PrismaService) {}

  async run<T>(work: () => Promise<T>): Promise<T> {
    const existing = txStore.getStore();
    if (existing) {
      return work();
    }
    const afterCommit: Array<() => Promise<void>> = [];
    const result = await this.prisma.$transaction(async (tx) =>
      txStore.run({ tx, afterCommit }, work),
    );
    for (const hook of afterCommit) {
      await hook();
    }
    return result;
  }
}
"#,
    )
    .expect("tx service");

    let depth = 20;
    let mut ctrl = String::from(
        r#"
import { Controller, Post } from '@nestjs/common';
import { AmbientPrisma, TxService, txStore } from './tx.service';

declare function escapeQueue(x: unknown): void;

class Box {
  constructor(public a: unknown, public b: unknown) {}
}

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly tx: TxService,
    private readonly prisma: AmbientPrisma,
  ) {}

  @Post('queue-dag')
  async queueDag(id: string) {
    await this.tx.run(async () => {
      await (this.prisma as any).order.update({ where: { id }, data: { status: 'PAID' } });
      const ctx = txStore.getStore();
      const q = ctx?.afterCommit;
      const b0 = new Box(q, q);
"#,
    );
    for i in 1..=depth {
        let _ = writeln!(ctrl, "      const b{i} = new Box(b{}, b{});", i - 1, i - 1);
    }
    ctrl.push_str(&format!(
        r#"      escapeQueue(b{depth});
    }});
  }}
}}
"#
    ));
    fs::write(dir.0.join("src/orders.controller.ts"), ctrl).expect("controller");

    let start = Instant::now();
    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "afterCommit DAG extraction took {:?}",
        start.elapsed()
    );
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.queueDag")
        .expect("queueDag process");
    assert!(
        has_havoc(&proc.body),
        "AfterCommit queue escaped inside shared DAG must still mark queue lost and havoc"
    );
    assert!(
        !ir.uncovered.is_empty(),
        "escaped AfterCommit queue must report uncovered"
    );
}

#[test]
fn large_project_shared_db_fixpoint_and_subclass_stay_fast_and_sound() {
    let dir = common::TempDir::new("perf-185-shared-db");
    write_base(&dir.0, CONFIG);

    // Reverse-ordered 3-hop shared_db chain + subclass inheriting a DB-tainted field.
    fs::write(
        dir.0.join("src/a_consumer.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { Hop2Service, SubSlotService } from './z_chain.service';

@Controller('chain')
export class ChainController {
  constructor(
    private readonly hop2: Hop2Service,
    private readonly sub: SubSlotService,
  ) {}

  @Post('read-hop2')
  async readHop2(id: string) {
    await (this.hop2.slot as any).update({ where: { id }, data: { status: 'PAID' } });
  }

  @Post('read-sub')
  async readSub(id: string) {
    await this.sub.useParentSlot(id);
  }
}
"#,
    )
    .expect("chain controller");

    fs::write(
        dir.0.join("src/z_chain.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service';

@Injectable()
export class BaseSlotService {
  slot: unknown;
  constructor(private readonly prisma: PrismaService) {}
  seed() {
    this.slot = this.prisma.order;
  }
}

@Injectable()
export class SubSlotService extends BaseSlotService {
  async useParentSlot(id: string) {
    await (this.slot as any).update({ where: { id }, data: { status: 'PAID' } });
  }
}

@Injectable()
export class Hop1Service {
  slot: unknown;
  constructor(private readonly base: BaseSlotService) {}
  relay() {
    this.slot = this.base.slot;
  }
}

@Injectable()
export class Hop2Service {
  slot: unknown;
  constructor(private readonly hop1: Hop1Service) {}
  relay() {
    this.slot = this.hop1.slot;
  }
}
"#,
    )
    .expect("chain service");

    fs::write(
        dir.0.join("src/z_seed.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { BaseSlotService, Hop1Service, Hop2Service } from './z_chain.service';

@Controller('seed')
export class SeedController {
  constructor(
    private readonly base: BaseSlotService,
    private readonly hop1: Hop1Service,
    private readonly hop2: Hop2Service,
  ) {}

  @Post('hop2')
  async relay2() {
    this.hop2.relay();
  }

  @Post('hop1')
  async relay1() {
    this.hop1.relay();
  }

  @Post('seed')
  async seed() {
    this.base.seed();
  }
}
"#,
    )
    .expect("seed controller");

    let n_files = 60;
    let mut ctrl_imports = String::new();
    let mut ctor_params = Vec::new();
    let mut routes = String::new();
    for i in 0..n_files {
        let mut methods = String::new();
        for m in 0..8 {
            let _ = writeln!(
                methods,
                "  helper{m}(a: string, b: number) {{ const x = {{ a, b, tag: 'svc-{i}-{m}' }}; return x.a; }}"
            );
        }
        let svc = format!(
            r#"import {{ Injectable }} from '@nestjs/common';
import {{ PrismaService }} from './prisma.service';

@Injectable()
export class Worker{i:03}Service {{
  constructor(private readonly prisma: PrismaService) {{}}
{methods}
  async process(id: string) {{
    const k0 = this.helper0(id, 0);
    const k1 = this.helper1(k0, 1);
    const k2 = this.helper2(k1, 2);
    const k3 = this.helper3(k2, 3);
    await this.prisma.order.update({{ where: {{ id: k3 }}, data: {{ status: 'PAID' }} }});
  }}
}}
"#
        );
        fs::write(dir.0.join(format!("src/worker_{i:03}.service.ts")), svc).expect("worker svc");
        let _ = writeln!(
            ctrl_imports,
            "import {{ Worker{i:03}Service }} from './worker_{i:03}.service';"
        );
        ctor_params.push(format!("private readonly w{i:03}: Worker{i:03}Service"));
        let _ = writeln!(
            routes,
            "  @Post('r{i:03}') async r{i:03}(id: string) {{ await this.w{i:03}.process(id); }}"
        );
    }
    let workers_ctrl = format!(
        r#"import {{ Controller, Post }} from '@nestjs/common';
{ctrl_imports}
@Controller('workers')
export class WorkersController {{
  constructor({}) {{}}
{routes}
}}
"#,
        ctor_params.join(", ")
    );
    fs::write(dir.0.join("src/workers.controller.ts"), workers_ctrl).expect("workers ctrl");

    let start = Instant::now();
    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "60-file shared_db extraction took {:?}",
        start.elapsed()
    );

    let read_hop2 = ir
        .processes
        .iter()
        .find(|p| p.id == "ChainController.readHop2")
        .expect("readHop2");
    assert!(
        has_havoc(&read_hop2.body),
        "reverse-ordered 3-hop shared_db chain must converge and havoc"
    );

    let read_sub = ir
        .processes
        .iter()
        .find(|p| p.id == "ChainController.readSub")
        .expect("readSub");
    assert!(
        has_havoc(&read_sub.body),
        "subclass reading parent's DB-tainted field must havoc"
    );
}

#[test]
fn taint_memo_respects_enclosing_frame_context_for_local_class_method() {
    // Round 1 soundness regression (#185): a shared non-cacheable `Rc<Func>`
    // (`new Box().run`, whose `env` is `None`) scanned first under a frame where
    // an outer local `cb` is safe must NOT be cached as `false` when scanned
    // again in the same query under a frame where `cb` writes to the DB.
    let dir = common::TempDir::new("perf-185-frame-context");
    write_base(&dir.0, CONFIG);
    fs::write(
        dir.0.join("src/orders.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function externalRunner(fns: Array<() => void>): void;

async function markPaid(prisma: PrismaService, orderId: string) {
  await prisma.order.update({ where: { id: orderId }, data: { status: 'PAID' } });
}

function makeBox(cb: () => void, sharedFn?: () => void) {
  class Box {
    run() {
      cb();
    }
  }
  const fn = sharedFn ?? new Box().run;
  return { fn, invoke: () => fn() };
}

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('normal')
  async normal(orderId: string) {
    await markPaid(this.prisma, orderId);
  }

  @Post('shared-fn')
  async sharedFn(orderId: string) {
    const real = makeBox(() => {
      void markPaid(this.prisma, orderId);
    });
    const decoy = makeBox(() => {}, real.fn);
    externalRunner([decoy.invoke, real.invoke]);
  }

  @Post('shared-fn-top')
  async sharedFnTop(orderId: string) {
    // Round 2 soundness regression (#185): `real.fn` is scanned first at
    // top-level (`base_frame == frames.len()`) where outer local `cb` is
    // absent (`lookup_in` returns `None`), then scanned again under
    // `real.invoke`'s frame where `cb` writes to the DB.
    const real = makeBox(() => {
      void markPaid(this.prisma, orderId);
    });
    externalRunner([real.fn, real.invoke]);
  }
}
"#,
    )
    .expect("controller");

    let ir = anabasis::extract(&dir.0).expect("extract");
    for name in ["OrdersController.sharedFn", "OrdersController.sharedFnTop"] {
        let proc = ir
            .processes
            .iter()
            .find(|p| p.id == name)
            .unwrap_or_else(|| panic!("missing {name}"));
        assert!(
            has_havoc(&proc.body),
            "{name}: local class method reaching DB under second frame context must havoc"
        );
    }
    assert!(
        ir.uncovered.len() >= 2,
        "both routes must report uncovered, got: {:#?}",
        ir.uncovered
    );
}

#[test]
fn extract_fixpoint_rebuilds_module_graph_when_shared_db_globals_grow() {
    // Round 1 soundness regression (#185): `ModuleGraph` reads `module_value`
    // (which consults `shared_db.globals`). When Pass 1 taints a module-level
    // `useValue` holder into `shared_db.globals`, Pass 2 must rebuild
    // `ModuleGraph` so `graph.incomplete` flags the tainted container and
    // `@Inject('ORDER_REPO')` falls back to `havoc`.
    let dir = common::TempDir::new("perf-185-module-graph");
    write_base(&dir.0, CONFIG);
    fs::write(
        dir.0.join("src/orders.module.ts"),
        r#"
import { Controller, Inject, Injectable, Module, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

export interface OrderRepo {
  save(id: string): Promise<void>;
}

@Injectable()
export class SafeRepo implements OrderRepo {
  async save(_id: string) {}
}

const HOLDER: { db?: unknown } = { db: null };

@Controller('orders')
export class OrderController {
  constructor(
    private readonly prisma: PrismaService,
    @Inject('ORDER_REPO') private readonly repo: OrderRepo,
  ) {}

  @Post('seed')
  async seed() {
    HOLDER.db = this.prisma;
  }

  @Post('run')
  async run(id: string) {
    await this.repo.save(id);
  }
}

@Module({
  providers: [
    { provide: 'HOLDER', useValue: HOLDER },
    { provide: 'ORDER_REPO', useClass: SafeRepo },
  ],
  controllers: [OrderController],
})
export class AppModule {}
"#,
    )
    .expect("module");

    let ir = anabasis::extract(&dir.0).expect("extract");
    let run = ir
        .processes
        .iter()
        .find(|p| p.id == "OrderController.run")
        .expect("run process");
    assert!(
        has_havoc(&run.body),
        "Pass 2 must rebuild ModuleGraph after shared_db.globals grows and havoc opaque injection"
    );
}
