//! Regression, soundness, and performance tests for issue #192:
//! Bounded IR size, nesting depth, and peak memory during `anabasis extract`
//! on multi-entity schemas with deeply nested `try/catch` call chains,
//! `safely()` helpers, early returns, and multi-entity havocs.

mod common;

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

use anabasis::ir::{Ir, Op};

const ENTITY_NAMES: [&str; 25] = [
    "Order",
    "Payment",
    "Invoice",
    "Shipment",
    "Ledger",
    "Account",
    "Payout",
    "Refund",
    "Settlement",
    "Batch",
    "Job",
    "Task",
    "Event",
    "Audit",
    "Hold",
    "Transfer",
    "Receipt",
    "Booking",
    "Reservation",
    "Ticket",
    "Cart",
    "Item",
    "Quota",
    "Lease",
    "Alert",
];

#[derive(Debug, Default, Clone, Copy)]
struct IrStats {
    total_ops: usize,
    if_ops: usize,
    havoc_ops: usize,
    leave_ops: usize,
    block_ops: usize,
    max_depth: usize,
}

fn measure_ops(ops: &[Op], depth: usize, stats: &mut IrStats) {
    if !ops.is_empty() && depth > stats.max_depth {
        stats.max_depth = depth;
    }
    for op in ops {
        stats.total_ops += 1;
        match op {
            Op::If {
                then, otherwise, ..
            } => {
                stats.if_ops += 1;
                measure_ops(then, depth + 1, stats);
                measure_ops(otherwise, depth + 1, stats);
            }
            Op::Block { body, .. } => {
                stats.block_ops += 1;
                measure_ops(body, depth + 1, stats);
            }
            Op::Transaction { body, .. } | Op::ForEach { body, .. } => {
                measure_ops(body, depth + 1, stats);
            }
            Op::Havoc { .. } => {
                stats.havoc_ops += 1;
            }
            Op::Leave { .. } => {
                stats.leave_ops += 1;
            }
            _ => {}
        }
    }
}

fn measure_ir(ir: &Ir) -> (IrStats, usize) {
    let mut stats = IrStats::default();
    for proc in &ir.processes {
        measure_ops(&proc.body, 0, &mut stats);
    }
    let json = serde_json::to_string_pretty(ir).expect("serialize IR");
    (stats, json.len())
}

fn multi_entity_schema() -> String {
    let mut s = String::from(
        r#"datasource db {
  provider = "postgresql"
}

enum LifecycleStatus {
  PENDING
  ACTIVE
  DONE
  FAILED
  CANCELLED
}
"#,
    );
    for name in ENTITY_NAMES {
        let _ = write!(
            s,
            r#"
model {name} {{
  id     String          @id @default(uuid())
  status LifecycleStatus @default(PENDING)
  note   String?
}}
"#
        );
    }
    s
}

fn multi_entity_config() -> String {
    let mut s = String::new();
    for name in ENTITY_NAMES {
        let _ = writeln!(
            s,
            "[entities.{name}]\nterminal = [\"DONE\", \"CANCELLED\"]\n"
        );
    }
    s
}

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

/// Writes a realistic multi-entity NestJS + Prisma project with:
/// - 25 entities
/// - 5-layer nested `try/catch` call chain:
///   1. `PipelineController.runScheduled` (outer cron/controller `try/catch`)
///   2. `RunnerService.run` (`try/catch` whose `catch` logs, calls `safely()`, and rethrows)
///   3. `CoordinatorService.execute` (`try/catch` over 3 multi-stage services, `catch` calls `safely()` and rethrows)
///   4. `StageService.runStage*` (`try/catch` blocks, early returns, DB reads/writes, `safely()`, multi-entity havocs)
///   5. `SafeHelper.safely` (inner `try/catch` helper wrapping DB/opaque calls)
/// - `PipelineController.runFlatTry`: non-nested `try/catch` with multi-entity havocs (`once == false` path)
/// - `PipelineController.runEarlyReturns`: sequential early returns interleaved with multi-entity havocs
fn write_blowup_project(dir: &Path, stages: usize, havocs_per_stage: usize) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src")).expect("src dir");
    fs::write(dir.join("prisma/schema.prisma"), multi_entity_schema()).expect("schema");
    fs::write(dir.join("anabasis.toml"), multi_entity_config()).expect("config");
    fs::write(dir.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma service");

    fs::write(
        dir.join("src/safe.helper.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function externalSink(payload: unknown): Promise<void>;

@Injectable()
export class SafeHelper {
  constructor(private readonly prisma: PrismaService) {}

  async safely(work: () => Promise<void>): Promise<void> {
    try {
      await work();
    } catch (err) {
      await this.prisma.alert.updateMany({
        where: { status: 'PENDING' },
        data: { status: 'ACTIVE' },
      });
      await externalSink(err);
    }
  }

  async dispatchOpaque(id: string): Promise<void> {
    await externalSink({ db: this.prisma, id });
  }
}
"#,
    )
    .expect("safe helper");

    let mut stage_methods = String::new();
    let mut coord_calls = String::new();
    for s in 0..stages {
        let mut body = String::new();
        let _ = writeln!(
            body,
            r#"    const job = await this.prisma.job.findUnique({{ where: {{ id }} }});
    if (!job || job.status === 'CANCELLED') return;
    await this.prisma.order.updateMany({{
      where: {{ id, status: 'PENDING' }},
      data: {{ status: 'ACTIVE' }},
    }});"#
        );
        for h in 0..havocs_per_stage {
            let _ = writeln!(
                body,
                r#"    try {{
      await this.safe.dispatchOpaque(`${{id}}-s{s}-h{h}`);
      const check{h} = await this.prisma.task.findUnique({{ where: {{ id }} }});
      if (!check{h}) return;
      await this.prisma.task.updateMany({{
        where: {{ id, status: 'PENDING' }},
        data: {{ status: 'ACTIVE' }},
      }});
    }} catch (innerErr) {{
      await this.safe.safely(async () => {{
        await this.prisma.audit.updateMany({{
          where: {{ id, status: 'PENDING' }},
          data: {{ status: 'FAILED' }},
        }});
      }});
      throw innerErr;
    }}"#
            );
        }
        let _ = writeln!(
            stage_methods,
            r#"  async runStage{s}(id: string): Promise<void> {{
    try {{
{body}
    }} catch (stageErr) {{
      await this.safe.safely(async () => {{
        await this.prisma.event.updateMany({{
          where: {{ id, status: 'PENDING' }},
          data: {{ status: 'FAILED' }},
        }});
      }});
      throw stageErr;
    }}
  }}
"#
        );
        let _ = writeln!(coord_calls, "      await this.stages.runStage{s}(id);");
    }

    fs::write(
        dir.join("src/stage.service.ts"),
        format!(
            r#"
import {{ Injectable }} from '@nestjs/common';
import {{ PrismaService }} from './prisma.service';
import {{ SafeHelper }} from './safe.helper';

@Injectable()
export class StageService {{
  constructor(
    private readonly prisma: PrismaService,
    private readonly safe: SafeHelper,
  ) {{}}

{stage_methods}
}}
"#
        ),
    )
    .expect("stage service");

    fs::write(
        dir.join("src/coordinator.service.ts"),
        format!(
            r#"
import {{ Injectable }} from '@nestjs/common';
import {{ PrismaService }} from './prisma.service';
import {{ SafeHelper }} from './safe.helper';
import {{ StageService }} from './stage.service';

@Injectable()
export class CoordinatorService {{
  constructor(
    private readonly prisma: PrismaService,
    private readonly safe: SafeHelper,
    private readonly stages: StageService,
  ) {{}}

  async execute(id: string): Promise<void> {{
    try {{
{coord_calls}
      await this.prisma.batch.updateMany({{
        where: {{ id, status: 'ACTIVE' }},
        data: {{ status: 'DONE' }},
      }});
    }} catch (coordErr) {{
      await this.safe.safely(async () => {{
        await this.prisma.job.updateMany({{
          where: {{ id, status: 'ACTIVE' }},
          data: {{ status: 'FAILED' }},
        }});
      }});
      throw coordErr;
    }}
  }}
}}
"#
        ),
    )
    .expect("coordinator service");

    fs::write(
        dir.join("src/runner.service.ts"),
        r#"
import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service';
import { SafeHelper } from './safe.helper';
import { CoordinatorService } from './coordinator.service';

declare function logFailure(msg: string, err: unknown): void;

@Injectable()
export class RunnerService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly safe: SafeHelper,
    private readonly coordinator: CoordinatorService,
  ) {}

  async run(id: string): Promise<void> {
    try {
      await this.coordinator.execute(id);
    } catch (error) {
      logFailure('runner failed', error);
      await this.safe.safely(async () => {
        await this.prisma.ledger.updateMany({
          where: { id, status: 'ACTIVE' },
          data: { status: 'FAILED' },
        });
      });
      throw error;
    }
  }
}
"#,
    )
    .expect("runner service");

    let mut flat_body = String::new();
    for h in 0..(stages * havocs_per_stage) {
        let _ = writeln!(
            flat_body,
            "      await this.safe.dispatchOpaque(`${{id}}-flat-{h}`);"
        );
    }

    let mut early_body = String::new();
    for h in 0..(stages * havocs_per_stage) {
        let _ = writeln!(
            early_body,
            r#"    await this.safe.dispatchOpaque(`${{id}}-early-{h}`);
    const r{h} = await this.prisma.order.findUnique({{ where: {{ id }} }});
    if (!r{h}) return;"#
        );
    }

    fs::write(
        dir.join("src/pipeline.controller.ts"),
        format!(
            r#"
import {{ Controller, Post }} from '@nestjs/common';
import {{ PrismaService }} from './prisma.service';
import {{ RunnerService }} from './runner.service';
import {{ SafeHelper }} from './safe.helper';

@Controller('pipeline')
export class PipelineController {{
  constructor(
    private readonly prisma: PrismaService,
    private readonly runner: RunnerService,
    private readonly safe: SafeHelper,
  ) {{}}

  @Post('scheduled')
  async runScheduled(id: string): Promise<void> {{
    try {{
      await this.runner.run(id);
    }} catch (_outerErr) {{
      await this.prisma.order.updateMany({{
        where: {{ id, status: 'ACTIVE' }},
        data: {{ status: 'FAILED' }},
      }});
    }}
  }}

  @Post('flat-try')
  async runFlatTry(id: string): Promise<void> {{
    try {{
{flat_body}
    }} catch (_err) {{
      await this.prisma.order.updateMany({{
        where: {{ id, status: 'ACTIVE' }},
        data: {{ status: 'FAILED' }},
      }});
    }}
  }}

  @Post('early-returns')
  async runEarlyReturns(id: string): Promise<void> {{
{early_body}
    await this.prisma.order.updateMany({{
      where: {{ id, status: 'ACTIVE' }},
      data: {{ status: 'DONE' }},
    }});
  }}
}}
"#
        ),
    )
    .expect("pipeline controller");
}

fn read_vm_hwm_kb() -> Option<u64> {
    let status = fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

#[test]
fn nested_try_catch_multi_entity_havoc_stays_bounded() {
    for (label, stages, havocs) in [("small", 2, 2), ("medium", 3, 2), ("large", 4, 3)] {
        let dir = common::TempDir::new(&format!("perf-192-nested-try-{label}"));
        write_blowup_project(&dir.0, stages, havocs);

        let t0 = Instant::now();
        let ir = anabasis::extract(&dir.0).expect("extract");
        let extract_elapsed = t0.elapsed();
        let t1 = Instant::now();
        let (stats, json_bytes) = measure_ir(&ir);
        let json_elapsed = t1.elapsed();
        let hwm_kb = read_vm_hwm_kb().unwrap_or(0);
        eprintln!(
            "perf-192 [{label}] ({stages} stages x {havocs} havocs, 25 entities): extract={extract_elapsed:?} json={json_elapsed:?} total_ops={} if={} havoc={} leave={} block={} max_depth={} json_bytes={json_bytes} vm_hwm_kb={hwm_kb} ({:.2} MiB)",
            stats.total_ops,
            stats.if_ops,
            stats.havoc_ops,
            stats.leave_ops,
            stats.block_ops,
            stats.max_depth,
            hwm_kb as f64 / 1024.0,
        );
        for p in &ir.processes {
            let mut ps = IrStats::default();
            measure_ops(&p.body, 0, &mut ps);
            let pjson = serde_json::to_string_pretty(p).expect("proc json").len();
            eprintln!(
                "  proc {:35} total={:6} if={:6} havoc={:6} leave={:6} block={:4} depth={:4} json={:10}",
                p.id,
                ps.total_ops,
                ps.if_ops,
                ps.havoc_ops,
                ps.leave_ops,
                ps.block_ops,
                ps.max_depth,
                pjson
            );
        }
        if label == "large" {
            assert!(
                stats.max_depth <= 20,
                "max IR nesting depth blew up: {}",
                stats.max_depth
            );
            assert!(stats.if_ops <= 260, "if op count blew up: {}", stats.if_ops);
            assert!(
                stats.leave_ops <= 320,
                "leave op count blew up: {}",
                stats.leave_ops
            );
            assert!(
                json_bytes <= 1_200_000,
                "pretty-printed IR JSON blew up: {json_bytes} bytes"
            );
        }
    }
}

fn checkers() -> Vec<anabasis::check::Checker> {
    let mut out = vec![anabasis::check::Checker::everystate()];
    match anabasis::check::Checker::tlc() {
        Ok(tlc) => out.push(tlc),
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => eprintln!("TLC skipped: ANABASIS_TLC_JAR is not set"),
    }
    out
}

fn user_finding_locs(findings: &[anabasis::check::report::UserFinding]) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    for f in findings {
        match f {
            anabasis::check::report::UserFinding::Step { at, .. } => {
                out.push((at.file.clone(), at.line));
            }
            anabasis::check::report::UserFinding::Havoc { places, .. } => {
                for p in places {
                    out.push((p.at.file.clone(), p.at.line));
                }
            }
        }
    }
    out
}

fn user_verdict(rep: &anabasis::check::Report, name: &str) -> anabasis::check::Verdict {
    rep.promises
        .iter()
        .find(|p| p.promise == name)
        .unwrap_or_else(|| panic!("missing user promise `{name}`"))
        .verdict
}

fn check_single_instance(dir: &Path, checker: anabasis::check::Checker) -> anabasis::check::Report {
    let ir = anabasis::extract(dir).expect("extract");
    anabasis::check::check(
        &ir,
        &anabasis::check::Options {
            checker,
            instances: 1,
            values: (-2, 2),
            rows: anabasis::check::DEFAULT_ROWS,
            symmetry: anabasis::check::DEFAULT_SYMMETRY,
            budget: anabasis::check::Budget::HOUR,
            scope: anabasis::check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .expect("check")
}

const SOUNDNESS_SCHEMA: &str = r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  ACTIVE
  DONE
  FAILED
}

model Order {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
}

model Audit {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
}

model Event {
  id     String      @id @default(uuid())
  status OrderStatus @default(PENDING)
}
"#;

const SOUNDNESS_CONFIG: &str = r#"
[entities.Order]
terminal = ["DONE"]

[entities.Audit]
terminal = ["DONE"]

[entities.Event]
terminal = ["DONE"]
"#;

const NEVER_FAILED_PROMISE: &str = r#"
import { promise } from './anabasis.js';

promise<Order>('never-failed', (row) => row.status !== 'FAILED');
"#;

const ANABASIS_DTS: &str = r#"
export type OrderStatus = 'PENDING' | 'ACTIVE' | 'DONE' | 'FAILED';
export interface Order {
  id: string;
  status: OrderStatus;
}
export declare function promise<T>(name: string, rule: (row: T) => boolean): void;
"#;

fn write_soundness_base(dir: &Path) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src")).expect("src dir");
    fs::write(dir.join("prisma/schema.prisma"), SOUNDNESS_SCHEMA).expect("schema");
    fs::write(dir.join("anabasis.toml"), SOUNDNESS_CONFIG).expect("config");
    fs::write(dir.join("anabasis.d.ts"), ANABASIS_DTS).expect("dts");
    fs::write(dir.join("anabasis.promises.ts"), NEVER_FAILED_PROMISE).expect("promises");
    fs::write(dir.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
}

/// Soundness regression (Mutation Proof #1 target):
/// A callee whose early-return control flow emits a non-catch `Block`
/// (`catch_body: false`) inside an outer `try/catch` MUST still get catch
/// points between its statements. Only an exception thrown mid-callee (after
/// `PENDING -> ACTIVE` and before `ACTIVE -> DONE`) lets the outer `catch`
/// transition `ACTIVE -> FAILED` and violate `never-failed`.
#[test]
fn mid_try_exception_in_callee_block_still_violates_promise() {
    let dir = common::TempDir::new("perf-192-callee-block");
    write_soundness_base(&dir.0);
    fs::write(
        dir.0.join("src/orders.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  private async runHelper(id: string, a: boolean, b: boolean): Promise<void> {
    // Both branches fall through to the writes below, forcing `eliminate_exits`
    // to emit a `Block(frame, catch_body = false)`.
    if (a) {
      if (b) return;
      await this.prisma.audit.updateMany({ where: { id }, data: { status: 'ACTIVE' } });
    } else {
      await this.prisma.audit.updateMany({ where: { id }, data: { status: 'DONE' } });
    }
    await this.prisma.order.create({
      data: { status: 'PENDING' },
    });
    await this.prisma.order.updateMany({
      where: { status: 'PENDING' },
      data: { status: 'ACTIVE' },
    });
    await this.prisma.order.updateMany({
      where: { status: 'ACTIVE' },
      data: { status: 'DONE' },
    });
  }

  @Post('process')
  async process(id: string, a: boolean, b: boolean): Promise<void> {
    try {
      await this.runHelper(id, a, b);
    } catch (_err) {
      await this.prisma.order.updateMany({
        where: { id, status: 'ACTIVE' },
        data: { status: 'FAILED' },
      });
    }
  }
}
"#,
    )
    .expect("controller");

    for checker in checkers() {
        let rep = check_single_instance(&dir.0, checker);
        assert_eq!(
            user_verdict(&rep, "never-failed"),
            anabasis::check::Verdict::Violated,
            "mid-callee exception inside non-catch Block must reach outer catch"
        );
    }
}

/// Soundness regression for deeply nested `try/catch` (rethrow AND swallow):
/// 1. Innermost `try` moves `PENDING -> ACTIVE` then `ACTIVE -> DONE`; inner
///    `catch` logs via `safely()` and rethrows through middle `catch` into
///    outer `catch` (`ACTIVE -> FAILED`).
/// 2. Innermost `try` moves `PENDING -> ACTIVE` then `ACTIVE -> DONE`; inner
///    `catch` swallows (no `throw`) after logging, yet inner `catch` itself
///    may throw into outer `catch` (`ACTIVE -> FAILED`).
#[test]
fn nested_try_catch_rethrow_and_swallow_still_violate_promise() {
    for (name, inner_rethrows) in [("rethrow", true), ("swallow", false)] {
        let dir = common::TempDir::new(&format!("perf-192-nested-{name}"));
        write_soundness_base(&dir.0);
        let rethrow_stmt = if inner_rethrows {
            "throw innerErr;"
        } else {
            ""
        };
        fs::write(
            dir.0.join("src/orders.controller.ts"),
            format!(
                r#"
import {{ Controller, Post }} from '@nestjs/common';
import {{ PrismaService }} from './prisma.service';

@Controller('orders')
export class OrdersController {{
  constructor(private readonly prisma: PrismaService) {{}}

  private async safely(work: () => Promise<void>): Promise<void> {{
    try {{
      await work();
    }} catch (_e) {{
      await this.prisma.event.updateMany({{ where: {{ status: 'PENDING' }}, data: {{ status: 'ACTIVE' }} }});
    }}
  }}

  private async innerStage(id: string): Promise<void> {{
    try {{
      await this.prisma.order.updateMany({{
        where: {{ id, status: 'PENDING' }},
        data: {{ status: 'ACTIVE' }},
      }});
      await this.prisma.order.updateMany({{
        where: {{ id, status: 'ACTIVE' }},
        data: {{ status: 'DONE' }},
      }});
    }} catch (innerErr) {{
      await this.safely(async () => {{
        await this.prisma.audit.updateMany({{ where: {{ id }}, data: {{ status: 'ACTIVE' }} }});
      }});
      {rethrow_stmt}
    }}
  }}

  private async runner(id: string): Promise<void> {{
    try {{
      await this.innerStage(id);
    }} catch (midErr) {{
      await this.safely(async () => {{
        await this.prisma.audit.updateMany({{ where: {{ id }}, data: {{ status: 'DONE' }} }});
      }});
      throw midErr;
    }}
  }}

  @Post('run')
  async run(id: string): Promise<void> {{
    try {{
      await this.runner(id);
    }} catch (_outerErr) {{
      await this.prisma.order.updateMany({{
        where: {{ id, status: 'ACTIVE' }},
        data: {{ status: 'FAILED' }},
      }});
    }}
  }}
}}
"#
            ),
        )
        .expect("controller");

        for checker in checkers() {
            let rep = check_single_instance(&dir.0, checker);
            assert_eq!(
                user_verdict(&rep, "never-failed"),
                anabasis::check::Verdict::Violated,
                "nested try/catch ({name}) must violate never-failed via mid-try exception"
            );
        }
    }
}

/// Soundness regression (Mutation Proof #2 target):
/// 1. Two consecutive `Havoc` ops for the SAME entity at DIFFERENT source lines
///    must BOTH stay in the IR (never merged by `finalize::normalize`), so
///    per-place findings and baselines never lose a site.
/// 2. Inside a `try/catch`, a havoc on an unrelated entity (`Audit`) between
///    two `Order` writes (`PENDING -> ACTIVE`, `ACTIVE -> DONE`) must NOT
///    suppress the mid-`try` catch point after `PENDING -> ACTIVE`.
#[test]
fn distinct_site_havocs_and_interleaved_writes_stay_sound() {
    let dir = common::TempDir::new("perf-192-havoc-sites");
    write_soundness_base(&dir.0);
    fs::write(
        dir.0.join("src/orders.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function externalAudit(delegate: unknown): Promise<void>;

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('two-raw')
  async twoRaw(): Promise<void> {
    await externalAudit(this.prisma.audit);
    await externalAudit(this.prisma.audit);
  }

  @Post('interleaved')
  async interleaved(id: string): Promise<void> {
    try {
      await this.prisma.order.updateMany({
        where: { id, status: 'PENDING' },
        data: { status: 'ACTIVE' },
      });
      await externalAudit(this.prisma.audit);
      await this.prisma.order.updateMany({
        where: { id, status: 'ACTIVE' },
        data: { status: 'DONE' },
      });
    } catch (_err) {
      await this.prisma.order.updateMany({
        where: { id, status: 'ACTIVE' },
        data: { status: 'FAILED' },
      });
    }
  }
}
"#,
    )
    .expect("controller");

    let ir = anabasis::extract(&dir.0).expect("extract");
    let two_raw = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.twoRaw")
        .expect("twoRaw");
    let mut lines = Vec::new();
    for op in &two_raw.body {
        if let Op::Havoc { entity, at, .. } = op
            && entity == "Audit"
        {
            lines.push(at.line);
        }
    }
    assert_eq!(
        lines.len(),
        2,
        "both distinct-line Audit havocs must be preserved in IR: {:#?}",
        two_raw.body
    );
    assert_ne!(lines[0], lines[1], "havoc sites must be distinct lines");

    for checker in checkers() {
        let rep = check_single_instance(&dir.0, checker);
        assert_eq!(
            user_verdict(&rep, "never-failed"),
            anabasis::check::Verdict::Violated,
            "mid-try exception around unrelated-entity havoc must still violate never-failed"
        );
    }
}

/// Regression for the `once == false` handler-duplication OOM shape:
/// A non-nested `try/catch` containing 12 multi-entity havocs whose `catch`
/// ALSO emits a multi-entity havoc (25 entities) previously copied the 25-op
/// catch handler 301 times at nesting depth 301 (~150 MB pretty-printed JSON).
#[test]
fn flat_try_with_multi_entity_havoc_catch_stays_bounded() {
    let dir = common::TempDir::new("perf-192-flat-havoc-catch");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.0.join("src")).expect("src dir");
    fs::write(dir.0.join("prisma/schema.prisma"), multi_entity_schema()).expect("schema");
    fs::write(dir.0.join("anabasis.toml"), multi_entity_config()).expect("config");
    fs::write(dir.0.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    let mut try_calls = String::new();
    for i in 0..12 {
        let _ = writeln!(
            try_calls,
            "      await externalDispatch({{ db: this.prisma, step: {i}, id }});"
        );
    }
    fs::write(
        dir.0.join("src/batch.controller.ts"),
        format!(
            r#"
import {{ Controller, Post }} from '@nestjs/common';
import {{ PrismaService }} from './prisma.service';

declare function externalDispatch(payload: unknown): Promise<void>;

@Controller('batch')
export class BatchController {{
  constructor(private readonly prisma: PrismaService) {{}}

  @Post('run')
  async run(id: string): Promise<void> {{
    try {{
{try_calls}
    }} catch (err) {{
      await externalDispatch({{ db: this.prisma, err, id }});
    }}
  }}
}}
"#
        ),
    )
    .expect("controller");

    let ir = anabasis::extract(&dir.0).expect("extract");
    let (stats, json_bytes) = measure_ir(&ir);
    assert_eq!(
        stats.havoc_ops, 325,
        "12 try havocs + 1 catch havoc x 25 entities = 325 havocs"
    );
    assert!(
        stats.max_depth <= 4,
        "depth must stay O(1), got {}",
        stats.max_depth
    );
    assert!(
        stats.if_ops <= 20,
        "if_ops must stay O(statements), got {}",
        stats.if_ops
    );
    assert!(
        json_bytes <= 150_000,
        "pretty-printed IR JSON must stay small, got {json_bytes} bytes"
    );
}

/// Round 1 soundness regression (#192 R1 #1):
/// When an inner `catch` starts with a `$transaction` containing a `CountHavoc`
/// (which halts without a skip edge), `Router::block` must NOT pop the outer
/// catch place emitted immediately after the inner `Block(catch_body = true)`.
/// Otherwise the outer `catch` write becomes unreachable and disappears from
/// findings (a false pass if the child havoc is baselined).
#[test]
fn r1_nested_try_inner_catch_tx_with_count_havoc_still_reaches_outer_catch() {
    let dir = common::TempDir::new("perf-192-r1-count-havoc-tx");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.0.join("src")).expect("src dir");
    fs::write(
        dir.0.join("prisma/schema.prisma"),
        r#"
datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  ACTIVE
  DONE
  FAILED
}

model Order {
  id       String      @id @default(uuid())
  status   OrderStatus @default(PENDING)
  children Child[]
}

model Child {
  id      String      @id @default(uuid())
  orderId String
  order   Order       @relation(fields: [orderId], references: [id])
  status  OrderStatus @default(PENDING)
}
"#,
    )
    .expect("schema");
    fs::write(
        dir.0.join("anabasis.toml"),
        r#"
[entities.Order]
terminal = ["DONE"]

[entities.Child]
terminal = ["DONE"]
"#,
    )
    .expect("config");
    fs::write(
        dir.0.join("anabasis.promises.ts"),
        r#"
import { promise, rows } from './anabasis.js';

promise<Order>('order-ok', (o) =>
  o.status !== 'FAILED' && rows<Child>((c) => c.orderId === o.id).count() <= 1,
);
"#,
    )
    .expect("promises");
    fs::write(dir.0.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    fs::write(
        dir.0.join("src/orders.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('run')
  async run(id: string): Promise<void> {
    try {
      try {
        await this.prisma.order.create({
          data: { status: 'ACTIVE' },
        });
        throw new Error('inner failure');
      } catch (_e1) {
        await this.prisma.$transaction(async (tx) => {
          await tx.$executeRaw`DELETE FROM "Child" WHERE "orderId" = ${id}`;
        });
        await this.prisma.child.updateMany({
          where: { id, status: 'PENDING' },
          data: { status: 'DONE' },
        });
      }
    } catch (_e2) {
      await this.prisma.order.updateMany({
        where: { id, status: 'ACTIVE' },
        data: { status: 'FAILED' },
      });
    }
  }
}
"#,
    )
    .expect("controller");

    for checker in checkers() {
        let rep = check_single_instance(&dir.0, checker);
        let p = rep
            .promises
            .iter()
            .find(|p| p.promise == "order-ok")
            .expect("order-ok promise");
        assert_eq!(p.verdict, anabasis::check::Verdict::Violated);
        let locs = user_finding_locs(&p.findings);
        let outer_catch_reported = locs
            .iter()
            .any(|(file, line)| file == "src/orders.controller.ts" && (26..=30).contains(line));
        assert!(
            outer_catch_reported,
            "outer catch write must still be reachable and reported alongside child CountHavoc; got findings: {:#?}",
            p.findings
        );
    }
}

/// Round 1 soundness regression (#192 R1 #2):
/// Unrolling a constant-array `for ... of` loop emits alternating havoc sites
/// `[Havoc(Queue, S1), Havoc(Order, S2), Havoc(Queue, S1), Havoc(Order, S2)]`.
/// `finalize::normalize` must NOT coalesce the second `S1` back into the first
/// `S1` across the intervening `S2`, or `S1` can only run while `Order` is
/// absent (`instances = 1`) and the parent-havoc finding at `S1` is lost.
#[test]
fn r1_unrolled_loop_interleaved_havoc_sites_preserve_parent_finding() {
    let dir = common::TempDir::new("perf-192-r1-interleaved-havoc");
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.0.join("src")).expect("src dir");
    fs::write(
        dir.0.join("prisma/schema.prisma"),
        r#"
datasource db {
  provider = "postgresql"
}

enum QueueStatus {
  OPEN
  CLOSED
}

enum OrderStatus {
  PENDING
  ACTIVE
  DONE
}

model Queue {
  id     String      @id @default(uuid())
  status QueueStatus @default(OPEN)
  orders Order[]
}

model Order {
  id      String      @id @default(uuid())
  queueId String
  queue   Queue       @relation(fields: [queueId], references: [id])
  status  OrderStatus @default(PENDING)
}
"#,
    )
    .expect("schema");
    fs::write(
        dir.0.join("anabasis.toml"),
        r#"
[entities.Queue]
terminal = ["CLOSED"]

[entities.Order]
terminal = ["DONE"]
"#,
    )
    .expect("config");
    fs::write(
        dir.0.join("anabasis.promises.ts"),
        r#"
import { promise } from './anabasis.js';

promise<Order & { queue: Queue }>('active-needs-open-queue', (o) =>
  o.status !== 'ACTIVE' || o.queue.status === 'OPEN',
);
"#,
    )
    .expect("promises");
    fs::write(dir.0.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    fs::write(
        dir.0.join("src/orders.controller.ts"),
        r#"
import { Controller, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaService) {}

  async touchQueue(id: string): Promise<void> {
    await this.prisma.queue.updateMany({ where: { id }, data: { status: 'CLOSED' } });
  }

  async touchOrder(id: string): Promise<void> {
    await this.prisma.order.updateMany({ where: { id }, data: { status: 'ACTIVE' } });
  }

  @Post('process')
  async process(id: string): Promise<void> {
    for (const _ of [1, 2]) {
      void this.touchQueue(id);
      void this.touchOrder(id);
    }
  }
}
"#,
    )
    .expect("controller");

    let ir = anabasis::extract(&dir.0).expect("extract");
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == "OrdersController.process")
        .expect("process");
    let queue_havocs = proc
        .body
        .iter()
        .filter(|op| matches!(op, Op::Havoc { entity, .. } if entity == "Queue"))
        .count();
    assert_eq!(
        queue_havocs, 2,
        "interleaved Queue havocs across Order havoc must NOT coalesce: {:#?}",
        proc.body
    );

    for checker in checkers() {
        let rep = check_single_instance(&dir.0, checker);
        let p = rep
            .promises
            .iter()
            .find(|p| p.promise == "active-needs-open-queue")
            .expect("active-needs-open-queue promise");
        assert_eq!(p.verdict, anabasis::check::Verdict::Violated);
        let locs = user_finding_locs(&p.findings);
        let queue_site_reported = locs
            .iter()
            .any(|(file, line)| file == "src/orders.controller.ts" && *line == 20);
        assert!(
            queue_site_reported,
            "second Queue havoc after Order havoc must report finding at line 20; got: {:#?}",
            p.findings
        );
    }
}
