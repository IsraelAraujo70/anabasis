//! Tests for #164: structural `Uncovered::exact` classification in the IR
//! and `anabasis mutate` giving verdicts when a mutant's only new `Uncovered`
//! entries are exact omissions (while keeping any non-exact / havoc entry
//! `not_modeled`, never `killed`).

mod common;

use std::fs;
use std::path::Path;

use anabasis::ir::{self, Loc, Uncovered};
use anabasis::mutate::{self, Operator, Options, Status};
use common::{TempDir, case_twin};

fn write_project(dir: &Path, controller_ts: &str) {
    fs::create_dir_all(dir.join("prisma")).expect("prisma dir");
    fs::create_dir_all(dir.join("src/orders")).expect("orders dir");
    fs::write(
        dir.join("prisma/schema.prisma"),
        r#"datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
  SHIPPED
  CANCELLED
}

model Account {
  id     String  @id @default(uuid())
  orders Order[]
}

model Order {
  id        String      @id @default(uuid())
  customer  String
  status    OrderStatus @default(PENDING)
  accountId String?
  account   Account?    @relation(fields: [accountId], references: [id])
}
"#,
    )
    .expect("schema.prisma");
    fs::write(
        dir.join("anabasis.toml"),
        "[entities.Order]\nterminal = [\"SHIPPED\", \"CANCELLED\"]\n",
    )
    .expect("anabasis.toml");
    fs::write(dir.join("src/orders/orders.controller.ts"), controller_ts)
        .expect("orders.controller.ts");
}

#[test]
fn uncovered_exact_serializes_cleanly_and_round_trips() {
    let non_exact = Uncovered::new(
        Loc {
            file: "src/a.ts".into(),
            line: 10,
            column: 5,
        },
        "raw SQL",
    );
    let json = serde_json::to_value(&non_exact).expect("serialize non-exact");
    assert_eq!(
        json,
        serde_json::json!({ "at": "src/a.ts:10:5", "why": "raw SQL" }),
        "exact: false must be omitted from JSON"
    );
    let back: Uncovered = serde_json::from_value(json).expect("deserialize non-exact");
    assert_eq!(back, non_exact);
    assert!(!back.exact);

    let exact = Uncovered::exact(
        Loc {
            file: "src/a.ts".into(),
            line: 12,
            column: 7,
        },
        "lock outside tx",
    );
    let json = serde_json::to_value(&exact).expect("serialize exact");
    assert_eq!(
        json,
        serde_json::json!({ "at": "src/a.ts:12:7", "why": "lock outside tx", "exact": true }),
        "exact: true must serialize explicitly"
    );
    let back: Uncovered = serde_json::from_value(json).expect("deserialize exact");
    assert_eq!(back, exact);
    assert!(back.exact);

    // Unknown fields remain denied.
    let bad = serde_json::json!({
        "at": "src/a.ts:12:7",
        "why": "x",
        "exact": true,
        "extra": 1
    });
    assert!(serde_json::from_value::<Uncovered>(bad).is_err());
}

/// Every lock omission outside a transaction that matches Postgres semantics is
/// marked `exact: true`, and every non-exact / unsound lock case stays
/// `exact: false` (conservative default).
#[test]
fn extractor_marks_only_sound_plain_client_locks_outside_tx_as_exact() {
    let dir = TempDir::new("exact-uncovered-classification");
    let app = dir.0.join("app");
    write_project(
        &app,
        r#"import { Controller, Post } from '@nestjs/common';
import { PrismaClient } from '@prisma/client';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaClient) {}

  @Post('exact-row-for-update')
  async exactRowForUpdate(id: string) {
    await this.prisma.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('exact-row-for-no-key-update')
  async exactRowForNoKeyUpdate(id: string) {
    await this.prisma.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR NO KEY UPDATE`;
  }

  @Post('exact-advisory-xact')
  async exactAdvisoryXact(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${id}))`;
  }

  @Post('exact-row-with-comment-and-alias')
  async exactRowWithCommentAndAlias(id: string) {
    await this.prisma.$queryRaw`SELECT /* lock */ 1, o.id FROM public."Order" o WHERE o.id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-comment-quote-desync-row')
  async nonExactCommentQuoteDesyncRow(id: string) {
    await this.prisma.$queryRaw`SELECT /* ' */ evil_fn(id) /* ' */ FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-comment-quote-desync-advisory')
  async nonExactCommentQuoteDesyncAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(/* ' */ evil_fn(${id}) /* ' */)`;
  }

  @Post('non-exact-comment-before-paren-row')
  async nonExactCommentBeforeParenRow(id: string) {
    await this.prisma.$queryRaw`SELECT evil_fn/* */(id) FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-comment-before-paren-advisory')
  async nonExactCommentBeforeParenAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(evil_fn/* */(${id}))`;
  }

  @Post('non-exact-quoted-session-advisory')
  async nonExactQuotedSessionAdvisory(id: string) {
    await this.prisma.$queryRaw`SELECT "pg_advisory_lock"/* */(1) FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-dollar-quoted-desync')
  async nonExactDollarQuotedDesync(id: string) {
    await this.prisma.$queryRaw`SELECT $$'$$, pg_advisory_lock(1), $$'$$ FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-escape-string-desync')
  async nonExactEscapeStringDesync(id: string) {
    await this.prisma.$queryRawUnsafe("SELECT E'\\'a', pg_advisory_lock(1), E'a\\'' FROM \"Order\" WHERE id = $1 FOR UPDATE", id);
  }

  @Post('non-exact-nested-block-comment')
  async nonExactNestedBlockComment(id: string) {
    await this.prisma.$queryRaw`SELECT /* /* */ id FROM "Order" WHERE id = ${id} FOR UPDATE -- */ "pg_advisory_lock"/* */(1) FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-schema-qualified-harmless-fn')
  async nonExactSchemaQualifiedHarmlessFn(id: string) {
    await this.prisma.$queryRaw`SELECT my_schema.lower(id) FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-select-into')
  async nonExactSelectInto(id: string) {
    await this.prisma.$queryRaw`SELECT id INTO order_snapshot FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-composite-field-fn')
  async nonExactCompositeFieldFn(id: string) {
    await this.prisma.$queryRaw`SELECT o.evil_fn FROM "Order" o WHERE o.id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-cr-line-comment')
  async nonExactCrLineComment(id: string) {
    await this.prisma.$queryRawUnsafe("SELECT id FROM \"Order\" WHERE id = $1 FOR UPDATE -- \r ; SELECT pg_advisory_lock(1)", id);
  }

  @Post('non-exact-cooked-template-escape')
  async nonExactCookedTemplateEscape(id: string) {
    await this.prisma.$queryRaw`SELECT /* \x2a/ pg_advisory_lock(1), /\x2a */ id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-relation-field-fn')
  async nonExactRelationFieldFn(id: string) {
    await this.prisma.$queryRaw`SELECT o.account FROM "Order" o WHERE o.id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-nbsp-whitespace')
  async nonExactNbspWhitespace(id: string) {
    await this.prisma.$queryRawUnsafe('SELECT o.id\u00A0AS\u00A0x FROM "Order" o WHERE o.id = $1 FOR UPDATE', id);
  }

  @Post('non-exact-other-schema')
  async nonExactOtherSchema(id: string) {
    await this.prisma.$queryRaw`SELECT id FROM other_schema."Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-case-folded-table')
  async nonExactCaseFoldedTable(id: string) {
    await this.prisma.$queryRaw`SELECT id FROM "order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-session-advisory')
  async nonExactSessionAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_lock(hashtext(${id}))`;
  }

  @Post('non-exact-shared-advisory')
  async nonExactSharedAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock_shared(hashtext(${id}))`;
  }

  @Post('non-exact-try-advisory')
  async nonExactTryAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_try_advisory_xact_lock(hashtext(${id}))`;
  }

  @Post('non-exact-compound-session-advisory')
  async nonExactCompoundSessionAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(1), pg_advisory_lock(hashtext(${id}))`;
  }

  @Post('non-exact-nested-session-advisory')
  async nonExactNestedSessionAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(pg_advisory_lock(hashtext(${id})))`;
  }

  @Post('non-exact-impure-advisory')
  async nonExactImpureAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(side_effect(${id}))`;
  }

  @Post('non-exact-unparsed-advisory')
  async nonExactUnparsedAdvisory(id: string) {
    await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(1, 2) FROM "Order" WHERE id = ${id}`;
  }

  @Post('non-exact-impure-row-lock')
  async nonExactImpureRowLock(id: string) {
    await this.prisma.$queryRaw`SELECT side_effect(id) FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-multi-stmt-row-lock')
  async nonExactMultiStmtRowLock(id: string) {
    await this.prisma.$queryRawUnsafe('SELECT 1; BEGIN; SELECT id FROM "Order" WHERE id = $1 FOR UPDATE', id);
  }

  @Post('non-exact-nowait-row-lock')
  async nonExactNowaitRowLock(id: string) {
    await this.prisma.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE NOWAIT`;
  }

  @Post('non-exact-skip-locked')
  async nonExactSkipLocked(id: string) {
    await this.prisma.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE SKIP LOCKED`;
  }

  @Post('non-exact-non-unique-row-lock')
  async nonExactNonUniqueRowLock(customer: string) {
    await this.prisma.$queryRaw`SELECT id FROM "Order" WHERE customer = ${customer} FOR UPDATE`;
  }

  @Post('non-exact-separate-conn-inside-tx')
  async nonExactSeparateConnInsideTx(id: string) {
    await this.prisma.$transaction(async (_tx) => {
      await this.prisma.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${id}))`;
    });
  }

  @Post('non-exact-escaped-tx-handle')
  async nonExactEscapedTxHandle(id: string) {
    let saved: any;
    await this.prisma.$transaction(async (tx) => {
      saved = tx;
    });
    await saved.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  @Post('non-exact-raw-update')
  async nonExactRawUpdate(id: string) {
    await this.prisma.$executeRaw`UPDATE "Order" SET status = 'CANCELLED' WHERE id = ${id}`;
  }
}
"#,
    );

    let ir = anabasis::extract(&app).unwrap_or_else(|e| panic!("extract failed: {e:?}"));
    assert_eq!(ir.ir, ir::VERSION);

    // Find uncovered entry by line text so the test does not depend on `why` wording.
    let src = fs::read_to_string(app.join("src/orders/orders.controller.ts")).expect("read src");
    let line_of = |needle: &str| -> u32 {
        src.lines()
            .enumerate()
            .find_map(|(i, l)| l.contains(needle).then_some(i as u32 + 1))
            .unwrap_or_else(|| panic!("missing line containing `{needle}`"))
    };
    let entry_at = |needle: &str| -> &Uncovered {
        let line = line_of(needle);
        ir.uncovered
            .iter()
            .find(|u| u.at.line == line)
            .unwrap_or_else(|| {
                panic!(
                    "expected uncovered entry at line {line} (`{needle}`), got:\n{:#?}",
                    ir.uncovered
                )
            })
    };

    // Exact omissions:
    assert!(
        entry_at("SELECT id FROM \"Order\" WHERE id = ${id} FOR UPDATE`;").exact,
        "plain FOR UPDATE outside tx must be exact"
    );
    assert!(
        entry_at("FOR NO KEY UPDATE`;").exact,
        "plain FOR NO KEY UPDATE outside tx must be exact"
    );
    assert!(
        entry_at("SELECT pg_advisory_xact_lock(hashtext(${id}))`;").exact,
        "plain pg_advisory_xact_lock outside tx must be exact"
    );
    assert!(
        entry_at("SELECT /* lock */ 1, o.id FROM public.\"Order\" o").exact,
        "plain FOR UPDATE with benign comment and real column on alias must be exact"
    );

    // Non-exact cases (must ALL have exact == false):
    for (label, needle) in [
        (
            "comment quote desync in row lock",
            "SELECT /* ' */ evil_fn(id)",
        ),
        (
            "comment quote desync in advisory lock",
            "pg_advisory_xact_lock(/* ' */ evil_fn",
        ),
        (
            "comment before paren in row lock",
            "SELECT evil_fn/* */(id)",
        ),
        (
            "comment before paren in advisory lock",
            "pg_advisory_xact_lock(evil_fn/* */",
        ),
        (
            "quoted session advisory lock with comment",
            "SELECT \"pg_advisory_lock\"/* */(1)",
        ),
        ("dollar-quoted string desync", "SELECT $$'$$"),
        ("E-escape string desync", r#"SELECT E'\\'a'"#),
        ("nested block comment desync", "SELECT /* /* */ id"),
        (
            "schema-qualified function sharing built-in name",
            "my_schema.lower(id)",
        ),
        ("SELECT INTO write", "SELECT id INTO order_snapshot"),
        (
            "Postgres composite-type field-style function call",
            "SELECT o.evil_fn FROM \"Order\" o",
        ),
        ("bare CR ending line comment", "FOR UPDATE -- \\r"),
        ("tagged template cooked escape desync", r#"SELECT /* \x2a/"#),
        (
            "Prisma virtual relation field composite fn",
            "SELECT o.account FROM \"Order\" o",
        ),
        (
            "non-ASCII NBSP whitespace desync",
            r#"SELECT o.id\u00A0AS\u00A0x"#,
        ),
        ("non-public schema table", "FROM other_schema.\"Order\""),
        (
            "case-mismatched table name",
            "FROM \"order\" WHERE id = ${id}",
        ),
        (
            "session advisory lock",
            "SELECT pg_advisory_lock(hashtext(${id}))`;",
        ),
        ("shared advisory lock", "pg_advisory_xact_lock_shared"),
        ("try advisory lock", "pg_try_advisory_xact_lock"),
        (
            "compound session advisory lock",
            "pg_advisory_xact_lock(1), pg_advisory_lock",
        ),
        (
            "nested session advisory lock",
            "pg_advisory_xact_lock(pg_advisory_lock",
        ),
        (
            "impure advisory key fn",
            "pg_advisory_xact_lock(side_effect",
        ),
        ("unparsed advisory lock", "pg_advisory_xact_lock(1, 2)"),
        ("impure row lock select", "SELECT side_effect(id)"),
        ("multi-statement row lock", "SELECT 1; BEGIN;"),
        ("FOR UPDATE NOWAIT", "FOR UPDATE NOWAIT"),
        ("FOR UPDATE SKIP LOCKED", "FOR UPDATE SKIP LOCKED"),
        ("non-unique column row lock", "WHERE customer = ${customer}"),
        (
            "row lock on plain client inside tx",
            "      await this.prisma.$queryRaw`SELECT id FROM \"Order\" WHERE id = ${id} FOR UPDATE`;",
        ),
        (
            "advisory lock on plain client inside tx",
            "      await this.prisma.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${id}))`;",
        ),
        (
            "escaped tx handle outside tx",
            "await saved.$queryRaw`SELECT id FROM \"Order\"",
        ),
        ("raw SQL UPDATE", "UPDATE \"Order\" SET status"),
    ] {
        let u = entry_at(needle);
        assert!(!u.exact, "{label} must NOT be marked exact; got {u:?}");
    }

    // Exact count check: only the 4 sound cases are exact.
    let exact_count = ir.uncovered.iter().filter(|u| u.exact).count();
    assert_eq!(
        exact_count, 4,
        "unexpected exact entries: {:#?}",
        ir.uncovered
    );
}

/// An `unwrap-transaction` mutant whose only new `Uncovered` entry is an exact
/// lock-outside-tx (`FOR UPDATE` or `pg_advisory_xact_lock`) receives a real
/// verdict instead of `not_modeled`.
#[test]
fn unwrap_transaction_with_exact_lock_outside_tx_gets_verdict() {
    for (case, expected_killed) in [
        ("02-order-ship-cancel", 2usize),
        ("22-order-uuidv7", 2usize),
        ("03-account-lock-keys", 4usize),
        ("25-order-ambient-tx", 1usize),
        ("98-payment-client-subclass-tx", 3usize),
        ("121-booking-static-tx-store", 3usize),
    ] {
        let fixed = case_twin(case, "fixed");
        let report = mutate::mutate_project(
            &fixed,
            &Options {
                operators: vec![Operator::UnwrapTransaction],
                ..Options::default()
            },
        )
        .unwrap_or_else(|e| panic!("{case}: {e:?}"));

        // On 02, 22, and 03 every unwrap-transaction mutant gets a verdict (0 not_modeled).
        // On 25, 98, 121 only the wrapper-body `$transaction` stays not_modeled (1 each).
        let expected_not_modeled = match case {
            "25-order-ambient-tx"
            | "98-payment-client-subclass-tx"
            | "121-booking-static-tx-store" => 1,
            _ => 0,
        };
        assert_eq!(
            report.score.not_modeled, expected_not_modeled,
            "{case}: unexpected not_modeled count:\n{:#?}",
            report.mutants
        );
        assert_eq!(
            report.score.killed, expected_killed,
            "{case}: unexpected killed count:\n{:#?}",
            report.mutants
        );
    }
}

/// A mutant introducing a non-exact / havoc `Uncovered` entry (even alongside
/// an exact lock-outside-tx entry!) MUST stay `not_modeled` and NEVER `killed`.
#[test]
fn mutant_with_non_exact_or_mixed_exact_and_non_exact_stays_not_modeled() {
    // 1. Real corpus twin `125-order-after-commit-notify`: unwrapping the
    //    service-level `runInTx` calls hits BOTH an exact lock-outside-tx entry
    //    AND non-exact `afterCommit.push` / unawaited-promise entries -> must
    //    stay `not_modeled`, never `killed`.
    let fixed_125 = case_twin("125-order-after-commit-notify", "fixed");
    let report_125 = mutate::mutate_project(
        &fixed_125,
        &Options {
            operators: vec![Operator::UnwrapTransaction],
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("125: {e:?}"));
    assert!(
        report_125.mutants.len() >= 3,
        "expected unwrap-transaction mutants on 125: {:#?}",
        report_125.mutants
    );
    for o in &report_125.mutants {
        assert_eq!(
            o.status,
            Status::NotModeled,
            "125 {}: mixed exact + non-exact mutant must stay not_modeled, got {o:#?}",
            o.id
        );
        assert!(o.killed_by.is_empty());
    }

    // 2. Synthetic project:
    //    - `shipExact`: `$transaction` with pure `FOR UPDATE` -> unwrapped is `Killed`
    //    - `shipImpure`: `$transaction` with impure `SELECT side_effect(id) ... FOR UPDATE`
    //      -> unwrapped introduces non-exact uncovered -> `NotModeled` (never `Killed`)
    //    - `shipMixed`: `$transaction` with BOTH pure `FOR UPDATE` (exact) AND
    //      impure `SELECT side_effect(id) ... FOR UPDATE` (non-exact) -> `NotModeled` (never `Killed`)
    let dir = TempDir::new("mutate-exact-vs-non-exact");
    let app = dir.0.join("app");
    write_project(
        &app,
        r#"import { Controller, Post } from '@nestjs/common';
import { OrderStatus, PrismaClient } from '@prisma/client';

@Controller('orders')
export class OrdersController {
  constructor(private readonly prisma: PrismaClient) {}

  @Post()
  async create() {
    await this.prisma.order.create({ data: { customer: 'c' } });
  }

  @Post('pay')
  async pay(id: string) {
    await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { status: OrderStatus.PAID },
    });
  }

  @Post('cancel')
  async cancel(id: string) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PAID) throw new Error('bad');
      await tx.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    });
  }

  @Post('ship-exact')
  async shipExact(id: string) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PAID) throw new Error('bad');
      await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post('ship-impure')
  async shipImpure(id: string) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT side_effect(id) FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PAID) throw new Error('bad');
      await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  @Post('ship-mixed')
  async shipMixed(id: string) {
    await this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      await tx.$queryRaw`SELECT side_effect(id) FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PAID) throw new Error('bad');
      await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }
}
"#,
    );

    let report = mutate::mutate_project(
        &app,
        &Options {
            operators: vec![Operator::UnwrapTransaction],
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("mutate_project failed: {e:?}"));

    assert_eq!(report.mutants.len(), 4, "{:#?}", report.mutants);
    // Order in file: cancel, shipExact, shipImpure, shipMixed.
    assert_eq!(
        report.mutants[0].status,
        Status::Killed,
        "cancel unwrap (exact lock) should be killed: {:#?}",
        report.mutants[0]
    );
    assert_eq!(
        report.mutants[1].status,
        Status::Killed,
        "shipExact unwrap (exact lock) should be killed: {:#?}",
        report.mutants[1]
    );
    assert_eq!(
        report.mutants[2].status,
        Status::NotModeled,
        "shipImpure unwrap (non-exact lock) must stay not_modeled: {:#?}",
        report.mutants[2]
    );
    assert!(report.mutants[2].killed_by.is_empty());
    assert_eq!(
        report.mutants[3].status,
        Status::NotModeled,
        "shipMixed unwrap (both exact and non-exact locks) must stay not_modeled: {:#?}",
        report.mutants[3]
    );
    assert!(report.mutants[3].killed_by.is_empty());
}
