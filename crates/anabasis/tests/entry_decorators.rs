//! Integration tests for `[entry_points] decorators` (#59):
//! custom/library method decorators recognized as concurrent `message` entry
//! points, config validation, `[scope]` and NestJS DI interaction, built-in
//! decorator precedence, and negative/fail-closed behavior.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use anabasis::check::{
    self, Checker, Options, Pattern, Promise, Report, Scope, TriggerKind, Verdict,
};
use anabasis::ir::{FoundBy, Ir, Trigger};
use common::{BIN, TempDir};

const SCHEMA: &str = r#"datasource db {
  provider = "postgresql"
}

enum PaymentStatus {
  PENDING
  AUTHORIZED
  SETTLED
  REFUNDED
}

model Payment {
  id     String        @id @default(uuid())
  status PaymentStatus @default(PENDING)
}
"#;

const WEBHOOK_LIB: &str = r#"export function WebhookHandler(_event?: unknown): MethodDecorator {
  return () => {};
}

export function OnEvent(_event?: unknown): MethodDecorator {
  return () => {};
}

export function Interval(_ms?: number): MethodDecorator {
  return () => {};
}

export function UnconfiguredHook(_event?: string): MethodDecorator {
  return () => {};
}
"#;

fn write_project(root: &Path, files: &[(&str, &str)]) {
    for (rel, content) in [("prisma/schema.prisma", SCHEMA)]
        .into_iter()
        .chain(files.iter().copied())
    {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, content).expect("write");
    }
}

fn extract_ir(dir: &Path) -> Ir {
    anabasis::extract(dir).unwrap_or_else(|e| panic!("{}: {e:?}", dir.display()))
}

fn check_ir(ir: &Ir, scope: Scope) -> Report {
    check::check(
        ir,
        &Options {
            checker: Checker::everystate(),
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope,
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

#[test]
fn configured_decorators_extract_channel_arguments_and_fallbacks() {
    let tmp = TempDir::new("entry-decorators-args");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
decorators = ["WebhookHandler", "OnEvent", "Interval"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/handlers.ts",
                r#"import { Injectable } from '@nestjs/common';
import { PrismaClient, PaymentStatus } from '@prisma/client';
import { Interval, OnEvent, WebhookHandler, WebhookHandler as AliasedWebhook } from './lib.js';

const PaymentEvents = { SETTLED: 'payment.settled.const' } as const;

@Injectable()
export class PaymentHandlers {
  constructor(private readonly prisma: PrismaClient) {}

  @WebhookHandler('payment.settled')
  async withString(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }

  @WebhookHandler({ name: 'payment.named' })
  async withNamedObj(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }

  @OnEvent(['payment.first', 'payment.second'])
  async withArray(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }

  @OnEvent(PaymentEvents.SETTLED)
  async withExpr(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }

  @Interval(5000)
  async withNumber(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }

  @OnEvent()
  async withEmptyParens(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }

  @OnEvent
  async withBareDecorator(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }

  @WebhookHandler('')
  async withEmptyString(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }

  @AliasedWebhook('payment.aliased')
  async withAlias(id: string) {
    await this.prisma.payment.updateMany({ where: { id, status: PaymentStatus.AUTHORIZED }, data: { status: PaymentStatus.SETTLED } });
  }
}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    assert!(ir.uncovered.is_empty(), "uncovered: {:#?}", ir.uncovered);

    let trigger_of = |id: &str| -> &Trigger {
        &ir.processes
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing process {id} in {:#?}", ir.processes))
            .trigger
    };

    assert_eq!(
        trigger_of("PaymentHandlers.withString"),
        &Trigger::Message {
            transport: Some("WebhookHandler".into()),
            channel: "payment.settled".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentHandlers.withNamedObj"),
        &Trigger::Message {
            transport: Some("WebhookHandler".into()),
            channel: "payment.named".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentHandlers.withArray"),
        &Trigger::Message {
            transport: Some("OnEvent".into()),
            channel: "payment.first".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentHandlers.withExpr"),
        &Trigger::Message {
            transport: Some("OnEvent".into()),
            channel: "PaymentEvents.SETTLED".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentHandlers.withNumber"),
        &Trigger::Message {
            transport: Some("Interval".into()),
            channel: "5000".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentHandlers.withEmptyParens"),
        &Trigger::Message {
            transport: Some("OnEvent".into()),
            channel: "withEmptyParens".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentHandlers.withBareDecorator"),
        &Trigger::Message {
            transport: Some("OnEvent".into()),
            channel: "withBareDecorator".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentHandlers.withEmptyString"),
        &Trigger::Message {
            transport: Some("WebhookHandler".into()),
            channel: "withEmptyString".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentHandlers.withAlias"),
        &Trigger::Message {
            transport: Some("WebhookHandler".into()),
            channel: "payment.aliased".into(),
        }
    );
    for p in &ir.processes {
        assert_eq!(p.trigger.found_by(), FoundBy::Framework);
    }
}

#[test]
fn configured_decorator_interacts_with_scope_include_and_exclude() {
    let tmp = TempDir::new("entry-decorators-scope");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
decorators = ["WebhookHandler"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/payments.ts",
                r#"import { Controller, Injectable, Param, Post } from '@nestjs/common';
import { PrismaClient, PaymentStatus } from '@prisma/client';
import { WebhookHandler } from './lib.js';

@Controller('payments')
export class PaymentsController {
  constructor(private readonly prisma: PrismaClient) {}

  @Post()
  create() {
    return this.prisma.payment.create({ data: {} });
  }

  @Post(':id/authorize')
  authorize(@Param('id') id: string) {
    return this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.AUTHORIZED },
    });
  }

  @Post(':id/refund')
  refund(@Param('id') id: string) {
    return this.prisma.payment.updateMany({
      where: { id, status: { in: [PaymentStatus.AUTHORIZED, PaymentStatus.SETTLED] } },
      data: { status: PaymentStatus.REFUNDED },
    });
  }
}

@Injectable()
export class PaymentWebhookHandler {
  constructor(private readonly prisma: PrismaClient) {}

  @WebhookHandler('payment.settled')
  async onSettled(event: { paymentId: string }) {
    const payment = await this.prisma.payment.findUniqueOrThrow({ where: { id: event.paymentId } });
    if (payment.status !== PaymentStatus.AUTHORIZED) return;
    await this.prisma.payment.update({
      where: { id: event.paymentId },
      data: { status: PaymentStatus.SETTLED },
    });
  }
}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    assert!(ir.uncovered.is_empty(), "{:#?}", ir.uncovered);

    // Unscoped: the unguarded webhook races refund and violates promises.
    let unscoped = check_ir(&ir, Scope::default());
    assert_eq!(
        unscoped.verdict(Promise::TerminalIsFinal),
        Verdict::Violated
    );
    assert_eq!(
        unscoped.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
    assert_eq!(
        unscoped.verdict(Promise::NoStaleTransition),
        Verdict::Violated
    );

    // Include by exact method matches the decorated handler.
    let only_webhook = Scope {
        include: vec![Pattern::Method("PaymentWebhookHandler.onSettled".into())],
        exclude: vec![],
    };
    only_webhook.validate(&ir).expect("method scope matches");
    let webhook_report = check_ir(&ir, only_webhook);
    assert_eq!(
        webhook_report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );

    // Exclude by trigger = "message" removes the webhook and records it as excluded.
    let no_messages = Scope {
        include: vec![],
        exclude: vec![Pattern::Trigger(TriggerKind::Message)],
    };
    no_messages.validate(&ir).expect("trigger scope matches");
    let excluded_report = check_ir(&ir, no_messages);
    assert_eq!(
        excluded_report.verdict(Promise::TerminalIsFinal),
        Verdict::Holds
    );
    assert_eq!(
        excluded_report.verdict(Promise::TransitionIsGuarded),
        Verdict::Holds
    );
    let scope_rep = excluded_report.entities[0]
        .scope
        .as_ref()
        .expect("scope report");
    assert!(
        scope_rep
            .excluded
            .iter()
            .any(|e| e.process == "PaymentWebhookHandler.onSettled" && e.writes),
        "{scope_rep:#?}"
    );
}

#[test]
fn configured_decorator_with_injectable_and_module_di_providers() {
    let tmp = TempDir::new("entry-decorators-di");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
decorators = ["WebhookHandler"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/app.ts",
                r#"import { Global, Inject, Injectable, Module } from '@nestjs/common';
import { PrismaClient, PaymentStatus } from '@prisma/client';
import { WebhookHandler } from './lib.js';

export const PAYMENT_STORE = Symbol('PAYMENT_STORE');

export abstract class PaymentStore {
  abstract settle(id: string): Promise<void>;
}

@Injectable()
export class PrismaService extends PrismaClient {}

@Injectable()
export class PrismaPaymentStore extends PaymentStore {
  constructor(private readonly prisma: PrismaService) {
    super();
  }

  async settle(id: string) {
    await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.AUTHORIZED },
      data: { status: PaymentStatus.SETTLED },
    });
  }
}

@Injectable()
export class PaymentWebhookHandler {
  constructor(@Inject(PAYMENT_STORE) private readonly store: PaymentStore) {}

  @WebhookHandler('payment.settled')
  async onSettled(event: { paymentId: string }) {
    await this.store.settle(event.paymentId);
  }
}

@Global()
@Module({
  providers: [PrismaService],
  exports: [PrismaService],
})
export class DbModule {}

@Module({
  imports: [DbModule],
  providers: [
    PaymentWebhookHandler,
    { provide: PAYMENT_STORE, useClass: PrismaPaymentStore },
  ],
})
export class PaymentsModule {}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    assert!(ir.uncovered.is_empty(), "{:#?}", ir.uncovered);
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == "PaymentWebhookHandler.onSettled")
        .expect("handler extracted");
    assert_eq!(
        proc.trigger,
        Trigger::Message {
            transport: Some("WebhookHandler".into()),
            channel: "payment.settled".into(),
        }
    );
    let body_json = serde_json::to_value(&proc.body).expect("json");
    assert_eq!(body_json[0]["op"], "write", "{body_json:#}");
    assert_eq!(body_json[0]["to"], "SETTLED", "{body_json:#}");
}

#[test]
fn config_validation_rejects_invalid_duplicate_and_unknown_decorator_entries() {
    // Valid empty and identifier lists load cleanly through `anabasis::extract`.
    let valid_tmp = TempDir::new("entry-decorators-valid-config");
    write_project(
        &valid_tmp.0,
        &[(
            "anabasis.toml",
            "[entry_points]\ndecorators = [\"StripeWebhookHandler\", \"OnEvent\", \"$Custom_1\"]\n",
        )],
    );
    let ir = extract_ir(&valid_tmp.0);
    assert!(ir.processes.is_empty());

    // Invalid names, duplicates, and unknown fields are rejected at project load.
    for (idx, (toml, expected_substr)) in [
        (
            "[entry_points]\ndecorators = [\"\"]\n",
            "empty decorator name",
        ),
        (
            "[entry_points]\ndecorators = [\"@OnEvent\"]\n",
            "must not start with '@'",
        ),
        (
            "[entry_points]\ndecorators = [\"On Event\"]\n",
            "must not contain whitespace",
        ),
        (
            "[entry_points]\ndecorators = [\" OnEvent\"]\n",
            "must not contain whitespace",
        ),
        (
            "[entry_points]\ndecorators = [\"123Handler\"]\n",
            "plain decorator identifier",
        ),
        (
            "[entry_points]\ndecorators = [\"Stripe.WebhookHandler\"]\n",
            "plain decorator identifier",
        ),
        (
            "[entry_points]\ndecorators = [\"OnEvent()\"]\n",
            "plain decorator identifier",
        ),
        (
            "[entry_points]\ndecorators = [\"OnEvent\", \"OnEvent\"]\n",
            "duplicate decorator \"OnEvent\"",
        ),
        (
            "[entry_points]\ndecorator = [\"OnEvent\"]\n",
            "unknown field",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let tmp = TempDir::new(&format!("entry-decorators-invalid-{idx}"));
        write_project(&tmp.0, &[("anabasis.toml", toml)]);
        let err = anabasis::extract(&tmp.0).expect_err(&format!("must reject {toml:?}"));
        let msg = err.to_string();
        assert!(
            msg.contains(expected_substr),
            "toml={toml:?}: expected `{expected_substr}` in `{msg}`"
        );
    }

    // CLI surfaces the config validation error with exit code 2.
    let tmp = TempDir::new("entry-decorators-invalid-cli");
    write_project(
        &tmp.0,
        &[(
            "anabasis.toml",
            "[entry_points]\ndecorators = [\"@OnEvent\"]\n",
        )],
    );
    let out = Command::new(BIN)
        .args(["check".as_ref(), tmp.0.as_os_str()])
        .output()
        .expect("run anabasis");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("must not start with '@'"), "{stderr}");
}

#[test]
fn unconfigured_and_non_db_and_unsupported_decorator_forms_stay_fail_closed() {
    let tmp = TempDir::new("entry-decorators-negative");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
decorators = ["WebhookHandler"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/default-dec.ts",
                r#"export default function DefaultHook(_ev: string): MethodDecorator {
  return () => {};
}
"#,
            ),
            (
                "src/handlers.ts",
                r#"import { PrismaClient, PaymentStatus } from '@prisma/client';
import { UnconfiguredHook, WebhookHandler } from './lib.js';
import * as lib from './lib.js';
import DefaultHook from './default-dec.js';

export class MixedHandlers {
  constructor(private readonly prisma: PrismaClient) {}

  // Configured: extracted as a process and NOT reported in uncovered.
  @WebhookHandler('payment.settled')
  async settled(id: string) {
    await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.AUTHORIZED },
      data: { status: PaymentStatus.SETTLED },
    });
  }

  // Configured, does not reach DB: extracted with empty body, no uncovered.
  @WebhookHandler('payment.ping')
  ping(payload: string) {
    return payload.length;
  }

  // Unconfigured decorator reaching DB: stays in uncovered.
  @UnconfiguredHook('payment.failed')
  async onUnconfigured(id: string) {
    await this.prisma.payment.update({ where: { id }, data: { status: PaymentStatus.REFUNDED } });
  }

  // Member-expression decorator reaching DB: fail-closed in uncovered.
  @lib.WebhookHandler('payment.member')
  async onMember(id: string) {
    await this.prisma.payment.update({ where: { id }, data: { status: PaymentStatus.REFUNDED } });
  }

  // Default-imported decorator reaching DB: fail-closed in uncovered.
  @DefaultHook('payment.default')
  async onDefault(id: string) {
    await this.prisma.payment.update({ where: { id }, data: { status: PaymentStatus.REFUNDED } });
  }

  // Decorated arrow-function property reaching DB: fail-closed in uncovered.
  @WebhookHandler('payment.arrow')
  onArrow = async (id: string) => {
    await this.prisma.payment.update({ where: { id }, data: { status: PaymentStatus.REFUNDED } });
  };
}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    let ids: Vec<&str> = ir.processes.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, vec!["MixedHandlers.settled", "MixedHandlers.ping"]);
    assert!(
        ir.processes
            .iter()
            .find(|p| p.id == "MixedHandlers.ping")
            .unwrap()
            .body
            .is_empty()
    );

    let uncovered_msgs: Vec<&str> = ir.uncovered.iter().map(|u| u.why.as_str()).collect();
    assert!(
        !uncovered_msgs
            .iter()
            .any(|m| m.contains("MixedHandlers.settled")),
        "configured method must not appear in uncovered: {uncovered_msgs:#?}"
    );
    assert!(
        uncovered_msgs
            .iter()
            .any(|m| m.contains("MixedHandlers.onUnconfigured")),
        "unconfigured decorator must stay in uncovered: {uncovered_msgs:#?}"
    );
    assert!(
        uncovered_msgs
            .iter()
            .any(|m| m.contains("MixedHandlers.onMember")),
        "member-expression decorator must stay fail-closed in uncovered: {uncovered_msgs:#?}"
    );
    assert!(
        uncovered_msgs
            .iter()
            .any(|m| m.contains("MixedHandlers.onDefault")),
        "default-imported decorator must stay fail-closed in uncovered: {uncovered_msgs:#?}"
    );
    assert!(
        uncovered_msgs
            .iter()
            .any(|m| m.contains("MixedHandlers.onArrow")),
        "decorated arrow field must stay fail-closed in uncovered: {uncovered_msgs:#?}"
    );
    assert!(
        uncovered_msgs
            .iter()
            .any(|m| m.contains("configured entry decorator")),
        "unreached-write message should mention configured entry decorators: {uncovered_msgs:#?}"
    );
}

#[test]
fn builtin_nestjs_decorators_keep_precedence_on_name_collisions_and_coexistence() {
    let tmp = TempDir::new("entry-decorators-collision");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
decorators = ["Post", "Cron", "EventPattern", "WebhookHandler"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/alt-lib.ts",
                r#"export function Cron(_arg?: string): MethodDecorator {
  return () => {};
}
"#,
            ),
            (
                "src/app.ts",
                r#"import { Controller, Post } from '@nestjs/common';
import { EventPattern, Transport } from '@nestjs/microservices';
import { Cron } from '@nestjs/schedule';
import { PrismaClient, PaymentStatus } from '@prisma/client';
import { WebhookHandler } from './lib.js';
import { Cron as AltCron } from './alt-lib.js';

export const TRANSPORT = Transport.KAFKA;

@Controller('payments')
export class PaymentsController {
  constructor(private readonly prisma: PrismaClient) {}

  // Built-in @Post wins even when "Post" is configured AND @WebhookHandler appears first.
  @WebhookHandler('payment.refund')
  @Post(':id/refund')
  async refund(id: string) {
    await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.SETTLED },
      data: { status: PaymentStatus.REFUNDED },
    });
  }

  // Built-in @EventPattern keeps Kafka transport detection.
  @EventPattern('payments.settled')
  async onKafka(id: string) {
    await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.AUTHORIZED },
      data: { status: PaymentStatus.SETTLED },
    });
  }

  // Built-in @Cron keeps Trigger::Cron.
  @Cron('0 * * * *')
  async sweep() {
    await this.prisma.payment.updateMany({
      where: { status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.AUTHORIZED },
    });
  }

  // Non-NestJS @Cron from another module uses the configured custom decorator.
  @AltCron('every-5m')
  async altSweep() {
    await this.prisma.payment.updateMany({
      where: { status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.AUTHORIZED },
    });
  }
}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    assert!(ir.uncovered.is_empty(), "{:#?}", ir.uncovered);
    let trigger_of =
        |id: &str| -> &Trigger { &ir.processes.iter().find(|p| p.id == id).expect(id).trigger };
    assert_eq!(
        trigger_of("PaymentsController.refund"),
        &Trigger::Http {
            route: "POST /payments/:id/refund".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentsController.onKafka"),
        &Trigger::Message {
            transport: Some("kafka".into()),
            channel: "payments.settled".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentsController.sweep"),
        &Trigger::Cron {
            schedule: "0 * * * *".into(),
        }
    );
    assert_eq!(
        trigger_of("PaymentsController.altSweep"),
        &Trigger::Message {
            transport: Some("Cron".into()),
            channel: "every-5m".into(),
        }
    );
}

#[test]
fn configured_decorator_combines_with_generic_mode() {
    let tmp = TempDir::new("entry-decorators-generic");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
mode = "generic"
decorators = ["WebhookHandler"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/app.ts",
                r#"import { PrismaClient, PaymentStatus } from '@prisma/client';
import { WebhookHandler } from './lib.js';

// Non-exported class: generic mode alone would skip it, but the configured
// decorator extracts its handler as a framework message process.
class InternalWebhookHandler {
  constructor(private readonly prisma: PrismaClient) {}

  @WebhookHandler('payment.settled')
  async onSettled(id: string) {
    await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.AUTHORIZED },
      data: { status: PaymentStatus.SETTLED },
    });
  }
}

export class ExportedService {
  constructor(private readonly prisma: PrismaClient) {}

  async refund(id: string) {
    await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.SETTLED },
      data: { status: PaymentStatus.REFUNDED },
    });
  }
}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    let webhook = ir
        .processes
        .iter()
        .find(|p| p.id == "InternalWebhookHandler.onSettled")
        .expect("internal decorated handler extracted");
    assert_eq!(
        webhook.trigger,
        Trigger::Message {
            transport: Some("WebhookHandler".into()),
            channel: "payment.settled".into(),
        }
    );
    assert_eq!(webhook.trigger.found_by(), FoundBy::Framework);

    let exported = ir
        .processes
        .iter()
        .find(|p| p.id == "ExportedService.refund")
        .expect("exported service method extracted");
    assert_eq!(exported.trigger, Trigger::Exported);
    assert_eq!(exported.trigger.found_by(), FoundBy::Generic);
}

#[test]
fn corpus_case_59_misses_webhook_when_decorator_config_is_removed() {
    let case_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases/59-payment-webhook-decorator/buggy");
    let tmp = TempDir::new("entry-decorators-case-59-without-config");
    common::copy_project(&case_dir, &tmp.0);
    fs::write(
        tmp.0.join("anabasis.toml"),
        "[entities.Payment]\nterminal = [\"REFUNDED\"]\n",
    )
    .expect("rewrite anabasis.toml");

    let ir = extract_ir(&tmp.0);
    assert!(
        !ir.processes
            .iter()
            .any(|p| p.id == "PaymentWebhookHandler.onSettled"),
        "without [entry_points].decorators the webhook must not be extracted: {:#?}",
        ir.processes
    );
    assert!(
        ir.uncovered
            .iter()
            .any(|u| u.why.contains("PaymentWebhookHandler.onSettled")),
        "without [entry_points].decorators the webhook must be reported in uncovered: {:#?}",
        ir.uncovered
    );
}

#[test]
fn generic_mode_with_configured_decorator_keeps_typed_params_rest_and_defaults() {
    let tmp = TempDir::new("entry-decorators-generic-r1");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
mode = "generic"
decorators = ["WebhookHandler"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/app.ts",
                r#"import { Controller, Injectable, Param, Post } from '@nestjs/common';
import { PrismaClient, PaymentStatus } from '@prisma/client';
import { WebhookHandler } from './lib.js';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaClient) {}

  async settle(id: string, guard?: PaymentStatus) {
    const where = guard ? { id, status: guard } : { id };
    await this.prisma.payment.updateMany({
      where,
      data: { status: PaymentStatus.SETTLED },
    });
  }
}

@Controller('payments')
export class PaymentsController {
  constructor(private readonly payments: PaymentsService) {}

  @Post(':id/settle')
  settle(@Param('id') id: string) {
    return this.payments.settle(id, PaymentStatus.AUTHORIZED);
  }
}

export class PaymentWebhookHandler {
  constructor(private readonly payments: PaymentsService) {}

  @WebhookHandler('payment.settled')
  async onSettled(event: { paymentId: string }, payments: PaymentsService) {
    await payments.settle(event.paymentId);
  }

  @WebhookHandler('payment.default_arg')
  async onDefaultArg(
    event: { paymentId: string },
    _ = this.payments.settle(event.paymentId),
  ) {
    return event.paymentId;
  }

  @WebhookHandler('payment.rest_arg')
  async onRestArg(...args: unknown[]) {
    await (args[0] as PaymentsService).settle('id');
  }
}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    let body_of = |id: &str| {
        serde_json::to_value(
            &ir.processes
                .iter()
                .find(|p| p.id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
                .body,
        )
        .expect("json")
    };

    // Reproducer A: typed service parameter is resolved (not dropped to body: []).
    let on_settled = body_of("PaymentWebhookHandler.onSettled");
    assert!(
        on_settled.to_string().contains("\"SETTLED\""),
        "typed PaymentsService param must not vanish: {on_settled:#}"
    );

    // Side-effecting default parameter is evaluated (unawaited DB call emits havoc,
    // not body: []).
    let on_default = body_of("PaymentWebhookHandler.onDefaultArg");
    assert!(
        on_default.to_string().contains("\"havoc\"")
            && on_default.to_string().contains("\"Payment\""),
        "default parameter side effect must not vanish: {on_default:#}"
    );

    // Non-primitive rest parameter in generic mode collapses to havoc (not silence).
    let on_rest = body_of("PaymentWebhookHandler.onRestArg");
    assert!(
        on_rest.to_string().contains("\"havoc\""),
        "non-primitive rest param must emit havoc: {on_rest:#}"
    );

    // End-to-end check must detect the unguarded settlement violation.
    let report = check_ir(&ir, Scope::default());
    assert_eq!(
        report.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );
}

#[test]
fn framework_mode_custom_decorator_resolves_project_code_params_and_preserves_external_dtos() {
    let tmp = TempDir::new("entry-decorators-framework-r1");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
decorators = ["OnEvent", "WebhookHandler"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/app.ts",
                r#"import type Stripe from 'stripe';
import { Injectable } from '@nestjs/common';
import { PrismaClient, PaymentStatus } from '@prisma/client';
import { OnEvent, WebhookHandler } from './lib.js';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaClient) {}

  async settle(id: string) {
    await this.prisma.payment.updateMany({
      where: { id },
      data: { status: PaymentStatus.SETTLED },
    });
  }
}

export class PaymentSettledEvent {
  constructor(
    readonly paymentId: string,
    private readonly payments: PaymentsService,
  ) {}

  settle() {
    return this.payments.settle(this.paymentId);
  }
}

export interface EventWithService {
  paymentId: string;
  payments: PaymentsService;
}

@Injectable()
export class EventHandlers {
  constructor(
    private readonly prisma: PrismaClient,
    private readonly payments: PaymentsService,
  ) {}

  // Reproducer B: project class event with DB-writing method.
  @OnEvent('payment.class_event')
  async onClassEvent(event: PaymentSettledEvent) {
    await event.settle();
  }

  // Non-destructured interface containing a project class fails closed to havoc.
  @OnEvent('payment.iface_event')
  async onIfaceEvent(event: EventWithService) {
    await event.payments.settle(event.paymentId);
  }

  // Non-plain untyped default parameter fails closed to havoc.
  @OnEvent('payment.default_svc')
  async onDefaultSvc(id: string, svc = this.payments) {
    await svc.settle(id);
  }

  // External package DTO (`Stripe.Event`) stays a plain Value::Name so row-id
  // correlation (`event.data.object.id`) is preserved for compare-and-set.
  @WebhookHandler({
    event: 'payment_intent.succeeded',
    retries: 3,
  })
  async onStripeWebhook(event: Stripe.Event) {
    const payment = await this.prisma.payment.findUniqueOrThrow({
      where: { id: event.data.object.id },
    });
    if (payment.status !== PaymentStatus.AUTHORIZED) return;
    await this.prisma.payment.updateMany({
      where: { id: event.data.object.id, status: payment.status },
      data: { status: PaymentStatus.SETTLED },
    });
  }
}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    let proc_of = |id: &str| {
        ir.processes
            .iter()
            .find(|p| p.id == id)
            .unwrap_or_else(|| panic!("missing {id}"))
    };

    let class_body = serde_json::to_value(&proc_of("EventHandlers.onClassEvent").body).unwrap();
    assert!(
        class_body.to_string().contains("\"SETTLED\""),
        "project class event method must be modeled: {class_body:#}"
    );

    let iface_body = serde_json::to_value(&proc_of("EventHandlers.onIfaceEvent").body).unwrap();
    assert!(
        iface_body.to_string().contains("\"havoc\""),
        "interface carrying project class must fail closed to havoc: {iface_body:#}"
    );

    let default_body = serde_json::to_value(&proc_of("EventHandlers.onDefaultSvc").body).unwrap();
    assert!(
        default_body.to_string().contains("\"havoc\""),
        "non-plain default parameter must fail closed to havoc: {default_body:#}"
    );

    // External DTO preserves row-id correlation AND multiline expression arg collapses to one line.
    let stripe_proc = proc_of("EventHandlers.onStripeWebhook");
    assert_eq!(
        stripe_proc.trigger,
        Trigger::Message {
            transport: Some("WebhookHandler".into()),
            channel: "{ event: 'payment_intent.succeeded', retries: 3, }".into(),
        }
    );
    let stripe_body = serde_json::to_value(&stripe_proc.body).unwrap();
    assert!(
        stripe_body
            .to_string()
            .contains("\"id\":\"event.data.object.id\""),
        "external Stripe.Event DTO must preserve row correlation: {stripe_body:#}"
    );
    assert!(
        !stripe_body.to_string().contains("\"havoc\""),
        "external Stripe.Event DTO must not falsely havoc: {stripe_body:#}"
    );
}

#[test]
fn framework_mode_custom_decorator_fails_closed_on_r2_soundness_shapes() {
    let tmp = TempDir::new("entry-decorators-framework-r2");
    write_project(
        &tmp.0,
        &[
            (
                "anabasis.toml",
                r#"[entities.Payment]
terminal = ["REFUNDED"]

[entry_points]
decorators = ["OnEvent", "WebhookHandler"]
"#,
            ),
            ("src/lib.ts", WEBHOOK_LIB),
            (
                "src/svc.ts",
                r#"import { Injectable } from '@nestjs/common';
import { PrismaClient, PaymentStatus } from '@prisma/client';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaClient) {}

  async settle(id: string) {
    await this.prisma.payment.updateMany({
      where: { id },
      data: { status: PaymentStatus.SETTLED },
    });
  }
}

export const paymentsService = new PaymentsService(null as unknown as PrismaClient);
"#,
            ),
            (
                "src/app.ts",
                r#"import type Stripe from 'stripe';
import { Injectable } from '@nestjs/common';
import { PrismaClient, PaymentStatus } from '@prisma/client';
import { OnEvent, WebhookHandler } from './lib.js';
import * as svcMod from './svc.js';
import { PaymentsService, paymentsService } from './svc.js';

interface Envelope<T> {
  payload: T;
}

interface GenericExtendsEvent extends Envelope<PaymentsService> {
  paymentId: string;
}

interface EventWithService {
  paymentId: string;
  payments: PaymentsService;
}

@Injectable()
export class R2Handlers {
  constructor(
    private readonly prisma: PrismaClient,
    private readonly payments: PaymentsService,
  ) {}

  // R2-1: Readonly<EventWithService> (non-destructured unimplemented interface).
  @OnEvent('r2.readonly_iface')
  async onReadonlyIface(event: Readonly<EventWithService>) {
    await event.payments.settle(event.paymentId);
  }

  // R2-2.1: Project namespace-imported QualifiedName (`svcMod.PaymentsService`).
  @OnEvent('r2.ns_qualified')
  async onNamespaceQualified(payments: svcMod.PaymentsService, id: string) {
    await payments.settle(id);
  }

  // R2-2.2: Generic extends `Envelope<PaymentsService>`.
  @OnEvent('r2.generic_extends')
  async onGenericExtends(event: GenericExtendsEvent) {
    await event.payload.settle(event.paymentId);
  }

  // R2-2.3: Named tuple rest parameter.
  @OnEvent('r2.named_tuple_rest')
  async onNamedTupleRest(...args: [id: string, payments: PaymentsService]) {
    await args[1].settle(args[0]);
  }

  // R2-2.4: `typeof paymentsService` (`TSTypeQuery`).
  @OnEvent('r2.typeof_query')
  async onTypeof(svc: typeof paymentsService, id: string) {
    await svc.settle(id);
  }

  // R2-2.6: `any` parameter.
  @OnEvent('r2.any_param')
  async onAny(svc: any, id: string) {
    await svc.settle(id);
  }

  // R2-3.1: Default inside ArrayPattern.rest.
  @OnEvent('r2.array_rest_default')
  async onArrayRestDefault([id, ...[svc = this.payments]]: [string, ...Stripe.Event[]]) {
    await (svc as PaymentsService).settle(id);
  }

  // R2-3.2: Default inside formal params.rest destructuring.
  @OnEvent('r2.formal_rest_default')
  async onFormalRestDefault(...[id, svc = this.payments]: Stripe.Event[]) {
    await (svc as unknown as PaymentsService).settle(id as unknown as string);
  }

  // R2-3.3: Destructured object rest `{ id, ...rest }` on plain type.
  @OnEvent('r2.object_rest')
  async onObjectRest({ id, ...rest }: { id: string }) {
    await (rest as any).payments.settle(id);
  }

  // R2-4: Plain sibling binding in destructured external DTO with nested plain default
  // keeps row-id correlation (`id` stays Value::Name, no false havoc).
  @WebhookHandler('payment.destructured_dto')
  async onDestructuredDto({ id, mode = 'fast' }: Stripe.Event & { id: string; mode?: string }) {
    void mode;
    const payment = await this.prisma.payment.findUniqueOrThrow({ where: { id } });
    if (payment.status !== PaymentStatus.AUTHORIZED) return;
    await this.prisma.payment.updateMany({
      where: { id, status: payment.status },
      data: { status: PaymentStatus.SETTLED },
    });
  }
}
"#,
            ),
        ],
    );

    let ir = extract_ir(&tmp.0);
    let body_of = |id: &str| {
        serde_json::to_value(
            &ir.processes
                .iter()
                .find(|p| p.id == id)
                .unwrap_or_else(|| panic!("missing {id}"))
                .body,
        )
        .expect("json")
    };

    for id in [
        "R2Handlers.onReadonlyIface",
        "R2Handlers.onNamespaceQualified",
        "R2Handlers.onGenericExtends",
        "R2Handlers.onNamedTupleRest",
        "R2Handlers.onTypeof",
        "R2Handlers.onAny",
        "R2Handlers.onArrayRestDefault",
        "R2Handlers.onFormalRestDefault",
        "R2Handlers.onObjectRest",
    ] {
        let body = body_of(id);
        assert!(
            body.to_string().contains("\"havoc\""),
            "{id} must fail closed to havoc: {body:#}"
        );
    }

    let dto_body = body_of("R2Handlers.onDestructuredDto");
    assert!(
        dto_body.to_string().contains("\"id\":\"id\""),
        "destructured external DTO sibling `id` must preserve row correlation: {dto_body:#}"
    );
    assert!(
        !dto_body.to_string().contains("\"havoc\""),
        "destructured external DTO must not falsely havoc: {dto_body:#}"
    );
}
