//! Regression tests for issue #117: the plain catch form (`route` with the
//! catch copied at each place) must place a catch point before the body's
//! first operation — including a leading `if`, loop, or non-plain rollback
//! transaction — matching the soundness of #115's `once` form.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;

use anabasis::check::report::PlaceFinding;
use anabasis::check::{self, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::{Ir, Op};

const SCHEMA: &str = r#"
datasource db {
  provider = "postgresql"
}

enum JobStatus {
  PENDING
  DONE
  FAILED
}

model Job {
  id     String    @id @default(uuid())
  status JobStatus @default(PENDING)
}
"#;

const CONFIG: &str = r#"
[entities.Job]
terminal = ["DONE", "FAILED"]
"#;

const PRISMA_SERVICE: &str = r#"
import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client';

@Injectable()
export class PrismaService extends PrismaClient {}
"#;

fn write_project(dir: &common::TempDir, schema: &str, config: &str, controller: &str) {
    fs::create_dir_all(dir.0.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.0.join("src")).expect("src dir");
    fs::write(dir.0.join("prisma/schema.prisma"), schema).expect("schema");
    fs::write(dir.0.join("anabasis.toml"), config).expect("config");
    fs::write(dir.0.join("src/prisma.service.ts"), PRISMA_SERVICE).expect("prisma");
    fs::write(dir.0.join("src/jobs.controller.ts"), controller).expect("controller");
}

fn check_with(ir: &Ir, checker: Checker) -> Report {
    check::check(
        ir,
        &Options {
            checker,
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .expect("check succeeds")
}

type Places = BTreeMap<String, BTreeSet<String>>;

fn reported(report: &Report, promise: Promise) -> Places {
    let mut out = Places::new();
    for entity in &report.entities {
        for p in entity.promises.iter().filter(|p| p.promise == promise) {
            for f in p.per_place() {
                match f {
                    PlaceFinding::Write {
                        at, transitions, ..
                    } => {
                        out.entry(format!("{}:{}", at.file, at.line))
                            .or_default()
                            .extend(
                                transitions
                                    .iter()
                                    .map(|t| format!("{} -> {}", t.from, t.to)),
                            );
                    }
                    PlaceFinding::Unguarded { at, .. } => {
                        out.entry(format!("{}:{}", at.file, at.line)).or_default();
                    }
                    PlaceFinding::State { state, .. } => {
                        out.entry(state.to_owned()).or_default();
                    }
                }
            }
        }
    }
    out
}

fn user_places(report: &Report) -> BTreeMap<String, (Verdict, BTreeSet<String>)> {
    report
        .promises
        .iter()
        .map(|p| {
            let places = p
                .per_place()
                .map(|f| format!("{}:{}", f.at.file, f.at.line))
                .collect();
            (p.promise.clone(), (p.verdict, places))
        })
        .collect()
}

fn summary(report: &Report) -> Vec<String> {
    let mut out = Vec::new();
    for p in &report.promises {
        out.push(format!(
            "user:{} verdict={:?} states={}",
            p.promise, p.verdict, p.states
        ));
    }
    out.push(format!("{:?}", user_places(report)));
    for e in &report.entities {
        out.push(format!("{} states={}", e.entity, e.states));
        for promise in Promise::ALL {
            out.push(format!(
                "{} {promise} {} {:?}",
                e.entity,
                report.verdict(promise),
                reported(report, promise)
            ));
        }
    }
    out
}

fn check_with_tlc_parity(ir: &Ir) -> Report {
    let es = check_with(ir, Checker::everystate());
    match Checker::tlc() {
        Ok(tlc) => {
            let tlc_report = check_with(ir, tlc);
            assert_eq!(
                summary(&es),
                summary(&tlc_report),
                "everystate (left) and TLC (right) must agree exactly"
            );
        }
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {}
    }
    es
}

fn has_block(ops: &[Op]) -> bool {
    ops.iter().any(|op| match op {
        Op::Block { .. } => true,
        Op::If {
            then, otherwise, ..
        } => has_block(then) || has_block(otherwise),
        Op::Transaction { body, .. } | Op::ForEach { body, .. } => has_block(body),
        _ => false,
    })
}

/// Issue #117 reproducer: inside a row-locked transaction, code before a
/// leading `if` in `try` may throw into `catch` before `row.status` is ever
/// tested. In the plain catch form, `transition-is-guarded` MUST fail at the
/// catch's unguarded write, and `everystate` and `TLC` must agree exactly.
#[test]
fn plain_catch_leading_if_is_not_treated_as_guarded() {
    let dir = common::TempDir::new("issue-117-leading-if");
    let controller = r#"
import { Controller, Param, Post, Body } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function parse(raw: unknown): void;

@Controller('jobs')
export class JobsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  async create() {
    return this.prisma.job.create({ data: {} });
  }

  @Post(':id/run')
  async run(@Param('id') id: string, @Body() input: unknown) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$executeRaw`SELECT id FROM "Job" WHERE id = ${id} FOR UPDATE`;
      const row = await tx.job.findUniqueOrThrow({ where: { id } });
      try {
        parse(input);
        if (row.status === 'DONE') {
          throw new Error('already done');
        } else {
          await tx.job.update({ where: { id }, data: { status: 'DONE' } });
        }
      } catch {
        await tx.job.update({ where: { id }, data: { status: 'FAILED' } });
      }
    });
  }
}
"#;
    write_project(&dir, SCHEMA, CONFIG, controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "unexpected uncovered: {:?}",
        ir.uncovered
    );

    // Ensure this scenario exercises the plain catch form (no `Op::Block`),
    // not the `once` form.
    let run_proc = ir
        .processes
        .iter()
        .find(|p| p.id == "JobsController.run")
        .expect("JobsController.run process");
    assert!(
        !has_block(&run_proc.body),
        "expected plain catch form (no Op::Block), got: {:#?}",
        run_proc.body
    );

    let report = check_with_tlc_parity(&ir);
    assert_eq!(
        report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated,
        "catch write reachable before leading `if` must violate transition-is-guarded"
    );
    let unguarded = reported(&report, Promise::TransitionIsGuarded);
    assert!(
        unguarded.contains_key("src/jobs.controller.ts:29"),
        "expected catch update at line 29 to be reported unguarded, got: {unguarded:?}"
    );
}

/// Control case (zero false alarms): when `row.status` IS tested before
/// entering `try` inside the row-locked transaction (and the try only writes
/// non-terminal `RUNNING`), the catch write remains guarded and all promises
/// hold with exact `everystate == TLC` parity.
#[test]
fn plain_catch_guarded_before_try_has_no_false_alarm() {
    let dir = common::TempDir::new("issue-117-guarded-before-try");
    let schema = r#"
datasource db {
  provider = "postgresql"
}

enum JobStatus {
  PENDING
  RUNNING
  DONE
  FAILED
}

model Job {
  id     String    @id @default(uuid())
  status JobStatus @default(PENDING)
}
"#;
    let controller = r#"
import { Controller, Param, Post, Body } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function parse(raw: unknown): void;

@Controller('jobs')
export class JobsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  async create() {
    return this.prisma.job.create({ data: {} });
  }

  @Post(':id/start')
  async start(@Param('id') id: string, @Body() input: unknown) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$executeRaw`SELECT id FROM "Job" WHERE id = ${id} FOR UPDATE`;
      const row = await tx.job.findUniqueOrThrow({ where: { id } });
      if (row.status !== 'PENDING') {
        throw new Error('not pending');
      }
      try {
        parse(input);
        await tx.job.update({ where: { id }, data: { status: 'RUNNING' } });
      } catch {
        await tx.job.update({ where: { id }, data: { status: 'FAILED' } });
      }
    });
  }

  @Post(':id/complete')
  async complete(@Param('id') id: string) {
    await this.prisma.job.update({
      where: { id, status: 'RUNNING' },
      data: { status: 'DONE' },
    });
  }
}
"#;
    write_project(&dir, schema, CONFIG, controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "unexpected uncovered: {:?}",
        ir.uncovered
    );

    let report = check_with_tlc_parity(&ir);
    assert_eq!(report.verdict(Promise::TransitionIsGuarded), Verdict::Holds);
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Holds);
    assert_eq!(report.verdict(Promise::NoStaleTransition), Verdict::Holds);
    assert_eq!(report.verdict(Promise::NoDeadState), Verdict::Holds);
}

/// Leading `if` with a terminal-status guard in `try` that does NOT throw in
/// the guarded branch (`if (row.status !== 'PENDING') { /* noop */ } else { ... }`):
/// an exception before the `if` must still reach `catch` on a terminal status
/// and break both `transition-is-guarded` and `terminal-is-final`.
#[test]
fn plain_catch_leading_if_without_throw_still_breaks_guarded_and_terminal() {
    let dir = common::TempDir::new("issue-117-leading-if-no-throw");
    let controller = r#"
import { Controller, Param, Post, Body } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function parse(raw: unknown): void;

@Controller('jobs')
export class JobsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  async create() {
    return this.prisma.job.create({ data: {} });
  }

  @Post(':id/run')
  async run(@Param('id') id: string, @Body() input: unknown) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$executeRaw`SELECT id FROM "Job" WHERE id = ${id} FOR UPDATE`;
      const row = await tx.job.findUniqueOrThrow({ where: { id } });
      try {
        parse(input);
        if (row.status === 'PENDING') {
          await tx.job.update({ where: { id }, data: { status: 'DONE' } });
        }
      } catch {
        await tx.job.update({ where: { id }, data: { status: 'FAILED' } });
      }
    });
  }
}
"#;
    write_project(&dir, SCHEMA, CONFIG, controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "unexpected uncovered: {:?}",
        ir.uncovered
    );

    let report = check_with_tlc_parity(&ir);
    assert_eq!(
        report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated,
        "catch write reachable before leading `if` must violate transition-is-guarded"
    );
    assert_eq!(
        report.verdict(Promise::TerminalIsFinal),
        Verdict::Violated,
        "catch write reachable before leading `if` must violate terminal-is-final"
    );
}

/// Leading `tx` containing a havoc inside `try` (plain form): throwing before
/// entering the transaction must still reach `catch` directly without running
/// the transaction's havoc, catching a `terminal-is-final` / `transition-is-guarded`
/// violation at the catch write with exact `everystate == TLC` parity.
#[test]
fn plain_catch_leading_havoc_tx_still_reaches_catch_before_tx() {
    let dir = common::TempDir::new("issue-117-leading-havoc-tx");
    let schema = r#"
datasource db {
  provider = "postgresql"
}

enum JobStatus {
  PENDING
  DONE
  FAILED
}

model Job {
  id     String    @id @default(uuid())
  status JobStatus @default(PENDING)
  items  Item[]
}

model Item {
  id    String @id @default(uuid())
  jobId String
  job   Job    @relation(fields: [jobId], references: [id])
}
"#;
    let promises = r#"
import type { Job, Item } from './src/generated/prisma/client.js';
import { promise, rows } from './anabasis.js';

promise<Job>('never-failed-with-items', (j) => j.status !== 'FAILED' && rows<Item>((i) => i.jobId === j.id).count() <= 1);
"#;
    let controller = r#"
import { Controller, Param, Post, Body } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function parse(raw: unknown): void;

@Controller('jobs')
export class JobsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  async create() {
    return this.prisma.job.create({ data: {} });
  }

  @Post(':id/finish')
  async finish(@Param('id') id: string) {
    await this.prisma.job.update({
      where: { id, status: 'PENDING' },
      data: { status: 'DONE' },
    });
  }

  @Post(':id/process')
  async process(@Param('id') id: string, @Body() input: unknown) {
    try {
      parse(input);
      await this.prisma.$transaction(async (tx) => {
        await tx.item.deleteMany({ where: { jobId: id } });
      });
    } catch {
      await this.prisma.job.update({ where: { id }, data: { status: 'FAILED' } });
    }
  }
}
"#;
    write_project(&dir, schema, CONFIG, controller);
    fs::write(dir.0.join("anabasis.promises.ts"), promises).expect("promises");

    let ir = anabasis::extract(&dir.0).expect("extract");
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == "JobsController.process")
        .expect("JobsController.process");
    assert!(
        !has_block(&proc.body),
        "expected plain catch form (no Op::Block), got: {:#?}",
        proc.body
    );

    let report = check_with_tlc_parity(&ir);
    assert_eq!(
        report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
    assert_eq!(report.verdict(Promise::TerminalIsFinal), Verdict::Violated);
    let terminal = reported(&report, Promise::TerminalIsFinal);
    assert!(
        terminal.contains_key("src/jobs.controller.ts:32"),
        "expected catch write at line 32 to violate terminal-is-final, got: {terminal:?}"
    );
    let user = user_places(&report);
    let (verdict, places) = user
        .get("never-failed-with-items")
        .expect("never-failed-with-items user promise");
    assert_eq!(*verdict, Verdict::Violated);
    assert!(
        places.contains("src/jobs.controller.ts:32"),
        "catch write at line 32 must be reached before CountHavoc in tx, got: {places:?}"
    );
}

/// Leading `for..of` loop inside `try` (plain form) in a row-locked
/// transaction: an exception before the loop reaches `catch` before any status
/// test inside the loop body, violating `transition-is-guarded`.
#[test]
fn plain_catch_leading_loop_is_not_treated_as_guarded() {
    let dir = common::TempDir::new("issue-117-leading-loop");
    let controller = r#"
import { Controller, Param, Post, Body } from '@nestjs/common';
import { PrismaService } from './prisma.service';

declare function parse(raw: unknown): void;

@Controller('jobs')
export class JobsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  async create() {
    return this.prisma.job.create({ data: {} });
  }

  @Post(':id/batch')
  async batch(@Param('id') id: string, @Body() input: unknown) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$executeRaw`SELECT id FROM "Job" WHERE id = ${id} FOR UPDATE`;
      const row = await tx.job.findUniqueOrThrow({ where: { id } });
      const items = await tx.job.findMany({});
      try {
        parse(input);
        for (const _item of items) {
          if (row.status === 'DONE') {
            throw new Error('done');
          }
          await tx.job.update({ where: { id }, data: { status: 'DONE' } });
        }
      } catch {
        await tx.job.update({ where: { id }, data: { status: 'FAILED' } });
      }
    });
  }
}
"#;
    write_project(&dir, SCHEMA, CONFIG, controller);

    let ir = anabasis::extract(&dir.0).expect("extract");
    assert!(
        ir.uncovered.is_empty(),
        "unexpected uncovered: {:?}",
        ir.uncovered
    );

    let report = check_with_tlc_parity(&ir);
    assert_eq!(
        report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
    let unguarded = reported(&report, Promise::TransitionIsGuarded);
    assert!(
        unguarded.contains_key("src/jobs.controller.ts:31"),
        "expected catch update at line 31 to be reported unguarded, got: {unguarded:?}"
    );
}
