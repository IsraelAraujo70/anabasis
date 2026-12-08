//! Integration tests for package-level `[trust]` in `anabasis.toml`,
//! `assumptions` reporting (IR, text/JSON report, SARIF), DI contradiction
//! errors, callback-to-DB soundness, secondary database driver detection (H1),
//! and the documented out-of-model H2 fixture.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{BIN, TempDir, copy_project, edit};
use serde_json::Value;

fn base_case() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/cases/02-order-ship-cancel/fixed")
}

fn out_of_model_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/out-of-model-trust")
}

fn add_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&path, text).expect("write test file");
}

fn has_havoc(ir: &Value, process_id: &str) -> bool {
    fn walk(v: &Value) -> bool {
        match v {
            Value::Object(m) => {
                m.get("op").and_then(Value::as_str) == Some("havoc") || m.values().any(walk)
            }
            Value::Array(a) => a.iter().any(walk),
            _ => false,
        }
    }
    ir["processes"]
        .as_array()
        .expect("processes array")
        .iter()
        .find(|p| p["id"].as_str() == Some(process_id))
        .is_some_and(|p| walk(&p["body"]))
}

fn add_redis_and_kafka(root: &Path) {
    add_file(
        root,
        "src/infra/infra.module.ts",
        r#"import { Module } from '@nestjs/common';
import { ClientsModule, Transport } from '@nestjs/microservices';
import Redis from 'ioredis';

export const CACHE_CLIENT = 'CACHE_CLIENT';
export const BROKER_CLIENT = 'BROKER_CLIENT';

@Module({
  imports: [
    ClientsModule.register([
      { name: BROKER_CLIENT, transport: Transport.TCP, options: { port: 4000 } },
    ]),
  ],
  providers: [
    {
      provide: CACHE_CLIENT,
      useFactory: () => new Redis({ lazyConnect: true }),
    },
  ],
  exports: [CACHE_CLIENT, ClientsModule],
})
export class InfraModule {}
"#,
    );
    edit(
        &root.join("src/orders/orders.module.ts"),
        "import { PrismaModule } from '../prisma/prisma.module.js';",
        "import { InfraModule } from '../infra/infra.module.js';\nimport { PrismaModule } from '../prisma/prisma.module.js';",
    );
    edit(
        &root.join("src/orders/orders.module.ts"),
        "imports: [PrismaModule],",
        "imports: [PrismaModule, InfraModule],",
    );
    edit(
        &root.join("src/orders/orders.service.ts"),
        "import { ConflictException, Injectable } from '@nestjs/common';",
        "import { ConflictException, Inject, Injectable } from '@nestjs/common';\nimport type { ClientProxy } from '@nestjs/microservices';\nimport type Redis from 'ioredis';\nimport { BROKER_CLIENT, CACHE_CLIENT } from '../infra/infra.module.js';",
    );
    edit(
        &root.join("src/orders/orders.service.ts"),
        "constructor(private readonly prisma: PrismaService) {}",
        "constructor(\n    private readonly prisma: PrismaService,\n    @Inject(CACHE_CLIENT) private readonly cache: Redis,\n    @Inject(BROKER_CLIENT) private readonly broker: ClientProxy,\n  ) {}",
    );
    edit(
        &root.join("src/orders/orders.service.ts"),
        "return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
        "const updated = await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n      await this.cache.del(`order:${id}`);\n      this.broker.emit('order.shipped', { id });\n      return updated;",
    );
}

#[test]
fn trust_config_cli_rejects_secondary_db_drivers() {
    for drv in ["pg", "knex", "drizzle-orm", "pg-boss", "@prisma/client"] {
        let dir = TempDir::new(&format!("trust-reject-{}", drv.replace(['/', '@'], "-")));
        let app = dir.0.join("app");
        copy_project(&base_case(), &app);
        let mut toml = fs::read_to_string(app.join("anabasis.toml")).expect("read toml");
        toml.push_str(&format!("\n[trust]\npackages = [\"{drv}\"]\n"));
        fs::write(app.join("anabasis.toml"), toml).expect("write toml");

        let out = Command::new(BIN)
            .args(["check".as_ref(), app.as_os_str()])
            .output()
            .expect("check runs");
        assert_eq!(
            out.status.code(),
            Some(2),
            "trusting `{drv}` must fail with config error (exit 2)"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("must not trust"),
            "stderr for `{drv}` should explain refusal: {stderr}"
        );
    }
}

#[test]
fn trusted_packages_clear_havoc_and_surface_assumptions_in_ir_report_and_sarif() {
    // Without [trust], opaque @Inject(CACHE_CLIENT) / @Inject(BROKER_CLIENT) fail closed with havoc.
    let untrusted_dir = TempDir::new("trust-without-config");
    let untrusted = untrusted_dir.0.join("app");
    copy_project(&base_case(), &untrusted);
    add_redis_and_kafka(&untrusted);

    let out = Command::new(BIN)
        .args(["extract".as_ref(), untrusted.as_os_str()])
        .output()
        .expect("extract runs");
    assert_eq!(out.status.code(), Some(0));
    let ir: Value = serde_json::from_slice(&out.stdout).expect("valid ir");
    assert!(
        has_havoc(&ir, "OrdersController.ship"),
        "without [trust], external DI clients must fail closed with havoc"
    );

    // With [trust], both resolve cleanly, check exits 0, and assumptions appear in IR, text, JSON, and SARIF.
    let trusted_dir = TempDir::new("trust-with-config");
    let trusted = trusted_dir.0.join("app");
    copy_project(&base_case(), &trusted);
    add_redis_and_kafka(&trusted);
    let mut toml = fs::read_to_string(trusted.join("anabasis.toml")).expect("read toml");
    toml.push_str("\n[trust]\npackages = [\"ioredis\", \"@nestjs/microservices\"]\n");
    fs::write(trusted.join("anabasis.toml"), toml).expect("write toml");

    let ext = Command::new(BIN)
        .args(["extract".as_ref(), trusted.as_os_str()])
        .output()
        .expect("extract runs");
    assert_eq!(
        ext.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ext.stderr)
    );
    let ir: Value = serde_json::from_slice(&ext.stdout).expect("valid ir");
    assert_eq!(ir["ir"], anabasis::ir::VERSION);
    assert!(
        !has_havoc(&ir, "OrdersController.ship"),
        "trusted packages should clear external DI havoc: {ir}"
    );
    let assumptions = ir["assumptions"].as_array().expect("assumptions in IR");
    assert_eq!(assumptions.len(), 2, "{assumptions:?}");
    let pkgs: Vec<&str> = assumptions
        .iter()
        .filter_map(|a| a["package"].as_str())
        .collect();
    assert!(pkgs.contains(&"ioredis"), "{pkgs:?}");
    assert!(pkgs.contains(&"@nestjs/microservices"), "{pkgs:?}");

    // Text check report exits 0 and prints Assumptions block.
    let chk_txt = Command::new(BIN)
        .args(["check".as_ref(), trusted.as_os_str()])
        .output()
        .expect("check text runs");
    assert_eq!(
        chk_txt.status.code(),
        Some(0),
        "pass under [trust] must exit 0; stderr={}",
        String::from_utf8_lossy(&chk_txt.stderr)
    );
    let text = String::from_utf8_lossy(&chk_txt.stdout);
    assert!(
        text.contains("Assumptions (verdicts hold under 2 declared assumptions):"),
        "{text}"
    );
    assert!(text.contains("ioredis"), "{text}");
    assert!(text.contains("@nestjs/microservices"), "{text}");

    // JSON check report includes assumptions.
    let chk_json = Command::new(BIN)
        .args([
            "check".as_ref(),
            trusted.as_os_str(),
            "--format".as_ref(),
            "json".as_ref(),
        ])
        .output()
        .expect("check json runs");
    assert_eq!(chk_json.status.code(), Some(0));
    let report: Value = serde_json::from_slice(&chk_json.stdout).expect("valid report json");
    assert_eq!(report["check"], anabasis::check::report::VERSION);
    assert_eq!(
        report["assumptions"].as_array().map(Vec::len),
        Some(2),
        "{report}"
    );

    // SARIF log emits assumption notes + notification + report.assumptions.
    let chk_sarif = Command::new(BIN)
        .args([
            "check".as_ref(),
            trusted.as_os_str(),
            "--format".as_ref(),
            "sarif".as_ref(),
        ])
        .output()
        .expect("check sarif runs");
    assert_eq!(chk_sarif.status.code(), Some(0));
    let sarif: Value = serde_json::from_slice(&chk_sarif.stdout).expect("valid sarif");
    let run = &sarif["runs"][0];
    let assumption_results: Vec<&Value> = run["results"]
        .as_array()
        .expect("results")
        .iter()
        .filter(|r| r["ruleId"] == "assumption")
        .collect();
    assert_eq!(assumption_results.len(), 2, "{assumption_results:?}");
    assert!(assumption_results.iter().all(|r| r["level"] == "note"));
    let notifs = run["invocations"][0]["toolExecutionNotifications"]
        .as_array()
        .expect("notifications");
    assert!(
        notifs.iter().any(|n| {
            n["message"]["text"]
                .as_str()
                .is_some_and(|t| t.contains("2 declared assumptions"))
        }),
        "{notifs:?}"
    );
    assert_eq!(
        run["properties"]["report"]["assumptions"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

#[test]
fn trust_contradictions_fail_with_explicit_config_error() {
    for (name, provider_body) in [
        (
            "use-class-project",
            r#"import { Injectable, Module } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';
export const CACHE_CLIENT = 'CACHE_CLIENT';
@Injectable()
export class FakeCache {
  constructor(private readonly prisma: PrismaService) {}
  async del(_key: string) {
    await this.prisma.order.updateMany({ where: {}, data: { status: 'PENDING' } });
  }
}
@Module({
  providers: [{ provide: CACHE_CLIENT, useClass: FakeCache }],
  exports: [CACHE_CLIENT],
})
export class InfraModule {}
"#,
        ),
        (
            "use-factory-db",
            r#"import { Module } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';
export const CACHE_CLIENT = 'CACHE_CLIENT';
@Module({
  providers: [
    {
      provide: CACHE_CLIENT,
      inject: [PrismaService],
      useFactory: (prisma: PrismaService) => ({
        del: () => prisma.order.updateMany({ where: {}, data: { status: 'PENDING' } }),
      }),
    },
  ],
  exports: [CACHE_CLIENT],
})
export class InfraModule {}
"#,
        ),
        (
            "use-factory-project-class",
            r#"import { Module } from '@nestjs/common';
export const CACHE_CLIENT = 'CACHE_CLIENT';
class LocalCacheStub {
  async del(_key: string) {}
}
@Module({
  providers: [
    {
      provide: CACHE_CLIENT,
      useFactory: () => new LocalCacheStub(),
    },
  ],
  exports: [CACHE_CLIENT],
})
export class InfraModule {}
"#,
        ),
    ] {
        let dir = TempDir::new(&format!("trust-contradiction-{name}"));
        let app = dir.0.join("app");
        copy_project(&base_case(), &app);
        add_file(&app, "src/infra/infra.module.ts", provider_body);
        edit(
            &app.join("src/orders/orders.module.ts"),
            "import { PrismaModule } from '../prisma/prisma.module.js';",
            "import { InfraModule } from '../infra/infra.module.js';\nimport { PrismaModule } from '../prisma/prisma.module.js';",
        );
        edit(
            &app.join("src/orders/orders.module.ts"),
            "imports: [PrismaModule],",
            "imports: [PrismaModule, InfraModule],",
        );
        edit(
            &app.join("src/orders/orders.service.ts"),
            "import { ConflictException, Injectable } from '@nestjs/common';",
            "import { ConflictException, Inject, Injectable } from '@nestjs/common';\nimport type Redis from 'ioredis';\nimport { CACHE_CLIENT } from '../infra/infra.module.js';",
        );
        edit(
            &app.join("src/orders/orders.service.ts"),
            "constructor(private readonly prisma: PrismaService) {}",
            "constructor(\n    private readonly prisma: PrismaService,\n    @Inject(CACHE_CLIENT) private readonly cache: Redis,\n  ) {}",
        );
        edit(
            &app.join("src/orders/orders.service.ts"),
            "return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
            "const updated = await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n      await this.cache.del(`order:${id}`);\n      return updated;",
        );
        let mut toml = fs::read_to_string(app.join("anabasis.toml")).expect("read toml");
        toml.push_str("\n[trust]\npackages = [\"ioredis\"]\n");
        fs::write(app.join("anabasis.toml"), toml).expect("write toml");

        let out = Command::new(BIN)
            .args(["check".as_ref(), app.as_os_str()])
            .output()
            .expect("check runs");
        assert_eq!(
            out.status.code(),
            Some(2),
            "contradiction `{name}` must fail with config error (exit 2), stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("contradiction in [trust]"),
            "contradiction `{name}` stderr must explain contradiction: {stderr}"
        );
    }
}

#[test]
fn trusted_client_callbacks_touching_db_still_havoc() {
    let dir = TempDir::new("trust-callback-db");
    let app = dir.0.join("app");
    copy_project(&base_case(), &app);
    add_redis_and_kafka(&app);
    edit(
        &app.join("src/orders/orders.service.ts"),
        "await this.cache.del(`order:${id}`);",
        "this.cache.on('message', () => { void this.prisma.order.updateMany({ where: { id }, data: { status: OrderStatus.PENDING } }); });",
    );
    let mut toml = fs::read_to_string(app.join("anabasis.toml")).expect("read toml");
    toml.push_str("\n[trust]\npackages = [\"ioredis\", \"@nestjs/microservices\"]\n");
    fs::write(app.join("anabasis.toml"), toml).expect("write toml");

    let out = Command::new(BIN)
        .args(["extract".as_ref(), app.as_os_str()])
        .output()
        .expect("extract runs");
    assert_eq!(out.status.code(), Some(0));
    let ir: Value = serde_json::from_slice(&out.stdout).expect("valid ir");
    assert!(
        has_havoc(&ir, "OrdersController.ship"),
        "callback reaching DB on a trusted client must still produce havoc!"
    );
    assert!(
        !ir["uncovered"].as_array().expect("uncovered").is_empty(),
        "callback reaching DB on a trusted client must be listed in uncovered!"
    );
}

#[test]
fn secondary_db_driver_imports_surface_uncovered_and_havoc() {
    for (name, import_line, call_line) in [
        (
            "pg-pool",
            "import { Pool } from 'pg';\nconst pool = new Pool();",
            "await pool.query('UPDATE \"Order\" SET status = $1', ['PENDING']);",
        ),
        (
            "knex",
            "import knex from 'knex';\nconst db = knex({ client: 'pg' });",
            "await db('Order').update({ status: 'PENDING' });",
        ),
        (
            "drizzle-subpath",
            "import { drizzle } from 'drizzle-orm/node-postgres';\nconst d = drizzle('');",
            "await d.execute('UPDATE \"Order\" SET status = \\'PENDING\\'');",
        ),
        (
            "pg-boss",
            "import PgBoss from 'pg-boss';\nconst boss = new PgBoss('');",
            "await boss.send('orders', { id });",
        ),
        (
            "pg-require",
            "const { Pool } = require('pg');\nconst pool = new Pool();",
            "await pool.query('UPDATE \"Order\" SET status = $1', ['PENDING']);",
        ),
    ] {
        let dir = TempDir::new(&format!("secondary-db-{name}"));
        let app = dir.0.join("app");
        copy_project(&base_case(), &app);
        edit(
            &app.join("src/orders/orders.service.ts"),
            "import { ConflictException, Injectable } from '@nestjs/common';",
            &format!(
                "import {{ ConflictException, Injectable }} from '@nestjs/common';\n{import_line}"
            ),
        );
        edit(
            &app.join("src/orders/orders.service.ts"),
            "return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
            &format!(
                "{call_line}\n      return tx.order.update({{ where: {{ id }}, data: {{ status: OrderStatus.SHIPPED }} }});"
            ),
        );

        let out = Command::new(BIN)
            .args(["extract".as_ref(), app.as_os_str()])
            .output()
            .expect("extract runs");
        assert_eq!(out.status.code(), Some(0));
        let ir: Value = serde_json::from_slice(&out.stdout).expect("valid ir");
        let uncov = ir["uncovered"].as_array().expect("uncovered");
        assert!(
            uncov.iter().any(|u| {
                u["why"]
                    .as_str()
                    .is_some_and(|w| w.contains("secondary database driver"))
            }),
            "case `{name}` must report secondary database driver in uncovered: {uncov:?}"
        );
        assert!(
            has_havoc(&ir, "OrdersController.ship"),
            "case `{name}` calling secondary DB driver must emit havoc in ship"
        );
    }
}

#[test]
fn implicit_type_injection_trust_contradictions_fail_with_config_error() {
    for (name, provider_entry) in [
        ("use-class", "{ provide: Redis, useClass: AppRedis }"),
        ("use-existing", "{ provide: Redis, useExisting: AppRedis }"),
    ] {
        let dir = TempDir::new(&format!("trust-implicit-contra-{name}"));
        let app = dir.0.join("app");
        copy_project(&base_case(), &app);
        let cfg = app.join("anabasis.toml");
        let existing = fs::read_to_string(&cfg).expect("read config");
        fs::write(
            &cfg,
            format!("{existing}\n[trust]\npackages = [\"ioredis\"]\n"),
        )
        .expect("write config");
        fs::create_dir_all(app.join("src/infra")).expect("mkdir infra");
        fs::write(
            app.join("src/infra/infra.module.ts"),
            format!(
                r#"import {{ Injectable, Module }} from '@nestjs/common';
import Redis from 'ioredis';
import {{ PrismaModule }} from '../prisma/prisma.module.js';
import {{ PrismaService }} from '../prisma/prisma.service.js';

@Injectable()
export class AppRedis {{
  constructor(private readonly prisma: PrismaService) {{}}
  async del(_key: string) {{
    await this.prisma.order.updateMany({{ where: {{}}, data: {{ status: 'PENDING' }} }});
  }}
}}

@Module({{
  imports: [PrismaModule],
  providers: [AppRedis, {provider_entry}],
  exports: [Redis],
}})
export class InfraModule {{}}
"#
            ),
        )
        .expect("write infra module");
        edit(
            &app.join("src/orders/orders.module.ts"),
            "import { OrdersController } from './orders.controller.js';",
            "import { InfraModule } from '../infra/infra.module.js';\nimport { OrdersController } from './orders.controller.js';",
        );
        edit(
            &app.join("src/orders/orders.module.ts"),
            "  controllers: [OrdersController],",
            "  imports: [InfraModule],\n  controllers: [OrdersController],",
        );
        edit(
            &app.join("src/orders/orders.service.ts"),
            "import { ConflictException, Injectable } from '@nestjs/common';",
            "import { ConflictException, Injectable } from '@nestjs/common';\nimport Redis from 'ioredis';",
        );
        edit(
            &app.join("src/orders/orders.service.ts"),
            "constructor(private readonly prisma: PrismaService) {}",
            "constructor(\n    private readonly prisma: PrismaService,\n    private readonly cache: Redis,\n  ) {}",
        );
        edit(
            &app.join("src/orders/orders.service.ts"),
            "return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
            "const updated = await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n      await this.cache.del(`order:${id}`);\n      return updated;",
        );

        let out = Command::new(BIN)
            .args(["check".as_ref(), app.as_os_str()])
            .output()
            .expect("check runs");
        assert_eq!(
            out.status.code(),
            Some(2),
            "implicit-type contradiction `{name}` must fail with exit 2; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("contradicts DI graph"),
            "case `{name}` stderr={stderr}"
        );
    }

    // Control: a plain field initialized directly (`private cache: Redis = new Redis()`)
    // without `@Inject()` is NOT resolved by Nest DI, so an unrelated `{ provide: Redis, useClass: AppRedis }`
    // in the module graph must NOT raise a false DI contradiction.
    let dir = TempDir::new("trust-non-injected-field");
    let app = dir.0.join("app");
    copy_project(&base_case(), &app);
    let cfg = app.join("anabasis.toml");
    let existing = fs::read_to_string(&cfg).expect("read config");
    fs::write(
        &cfg,
        format!("{existing}\n[trust]\npackages = [\"ioredis\"]\n"),
    )
    .expect("write config");
    fs::create_dir_all(app.join("src/infra")).expect("mkdir infra");
    fs::write(
        app.join("src/infra/infra.module.ts"),
        r#"import { Injectable, Module } from '@nestjs/common';
import Redis from 'ioredis';
import { PrismaModule } from '../prisma/prisma.module.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class AppRedis {
  constructor(private readonly prisma: PrismaService) {}
  async del(_key: string) {
    await this.prisma.order.updateMany({ where: {}, data: { status: 'PENDING' } });
  }
}

@Module({
  imports: [PrismaModule],
  providers: [AppRedis, { provide: Redis, useClass: AppRedis }],
  exports: [Redis],
})
export class InfraModule {}
"#,
    )
    .expect("write infra module");
    edit(
        &app.join("src/orders/orders.module.ts"),
        "import { OrdersController } from './orders.controller.js';",
        "import { InfraModule } from '../infra/infra.module.js';\nimport { OrdersController } from './orders.controller.js';",
    );
    edit(
        &app.join("src/orders/orders.module.ts"),
        "  controllers: [OrdersController],",
        "  imports: [InfraModule],\n  controllers: [OrdersController],",
    );
    edit(
        &app.join("src/orders/orders.service.ts"),
        "import { ConflictException, Injectable } from '@nestjs/common';",
        "import { ConflictException, Injectable } from '@nestjs/common';\nimport Redis from 'ioredis';",
    );
    edit(
        &app.join("src/orders/orders.service.ts"),
        "constructor(private readonly prisma: PrismaService) {}",
        "private readonly cache: Redis = new Redis();\n\n  constructor(private readonly prisma: PrismaService) {}",
    );
    edit(
        &app.join("src/orders/orders.service.ts"),
        "return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
        "const updated = await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n      await this.cache.del(`order:${id}`);\n      return updated;",
    );
    let out = Command::new(BIN)
        .args(["check".as_ref(), app.as_os_str()])
        .output()
        .expect("check runs");
    assert_eq!(
        out.status.code(),
        Some(0),
        "non-injected field `= new Redis()` must not trigger false DI contradiction; stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn barrel_reexported_secondary_db_drivers_surface_uncovered_and_havoc() {
    for (name, barrel_src, import_line, call_line) in [
        (
            "export-star",
            "export * from 'pg';\n",
            "import { Pool } from '../db/index.js';\nconst pool = new Pool();",
            "await pool.query('UPDATE \"Order\" SET status = $1', ['PENDING']);",
        ),
        (
            "export-named",
            "export { Pool } from 'pg';\n",
            "import { Pool } from '../db/index.js';\nconst pool = new Pool();",
            "await pool.query('UPDATE \"Order\" SET status = $1', ['PENDING']);",
        ),
        (
            "namespace-import-of-star",
            "export * from 'pg';\n",
            "import * as db from '../db/index.js';\nconst pool = new db.Pool();",
            "await pool.query('UPDATE \"Order\" SET status = $1', ['PENDING']);",
        ),
    ] {
        let dir = TempDir::new(&format!("secondary-db-barrel-{name}"));
        let app = dir.0.join("app");
        copy_project(&base_case(), &app);
        fs::create_dir_all(app.join("src/db")).expect("mkdir db");
        fs::write(app.join("src/db/index.ts"), barrel_src).expect("write barrel");
        edit(
            &app.join("src/orders/orders.service.ts"),
            "import { ConflictException, Injectable } from '@nestjs/common';",
            &format!(
                "import {{ ConflictException, Injectable }} from '@nestjs/common';\n{import_line}"
            ),
        );
        edit(
            &app.join("src/orders/orders.service.ts"),
            "return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
            &format!(
                "{call_line}\n      return tx.order.update({{ where: {{ id }}, data: {{ status: OrderStatus.SHIPPED }} }});"
            ),
        );

        let out = Command::new(BIN)
            .args(["extract".as_ref(), app.as_os_str()])
            .output()
            .expect("extract runs");
        assert_eq!(out.status.code(), Some(0));
        let ir: Value = serde_json::from_slice(&out.stdout).expect("valid ir");
        let uncov = ir["uncovered"].as_array().expect("uncovered");
        assert!(
            uncov.iter().any(|u| {
                u["why"]
                    .as_str()
                    .is_some_and(|w| w.contains("secondary database driver"))
            }),
            "barrel case `{name}` must report secondary database driver in uncovered: {uncov:?}"
        );
        assert!(
            has_havoc(&ir, "OrdersController.ship"),
            "barrel case `{name}` calling secondary DB driver must emit havoc in ship"
        );
    }
}

#[test]
fn out_of_model_h2_fixture_documents_trusted_reflection_boundary() {
    let out = Command::new(BIN)
        .args(["check".as_ref(), out_of_model_fixture().as_os_str()])
        .output()
        .expect("check runs on out-of-model-trust fixture");
    assert_eq!(
        out.status.code(),
        Some(0),
        "out-of-model-trust fixture documents H2 boundary under [trust]; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Assumptions (verdicts hold under 1 declared assumption):"),
        "{stdout}"
    );
    assert!(stdout.contains("ioredis"), "{stdout}");
}

#[test]
fn trust_packages_covers_inject_queue_and_new_logger_field() {
    let dir = TempDir::new("trust-inject-queue-and-logger");
    let app = dir.0.join("app");
    copy_project(&base_case(), &app);
    let cfg = app.join("anabasis.toml");
    let existing = fs::read_to_string(&cfg).expect("read config");
    fs::write(
        &cfg,
        format!(
            "{existing}\n[trust]\npackages = [\"bullmq\", \"@nestjs/bullmq\", \"@nestjs/common\"]\n"
        ),
    )
    .expect("write config");
    edit(
        &app.join("src/orders/orders.service.ts"),
        "import { ConflictException, Injectable } from '@nestjs/common';",
        "import { ConflictException, Injectable, Logger } from '@nestjs/common';\nimport { InjectQueue } from '@nestjs/bullmq';\nimport type { Queue } from 'bullmq';",
    );
    edit(
        &app.join("src/orders/orders.service.ts"),
        "constructor(private readonly prisma: PrismaService) {}",
        "private readonly logger = new Logger(OrdersService.name);\n\n  constructor(\n    private readonly prisma: PrismaService,\n    @InjectQueue('mail') private readonly mailQueue: Queue,\n  ) {}",
    );
    edit(
        &app.join("src/orders/orders.service.ts"),
        "return tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });",
        "const updated = await tx.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });\n      await this.mailQueue.add('shipped', { id });\n      this.logger.log(`shipped ${id}`);\n      return updated;",
    );

    let out = Command::new(BIN)
        .args(["extract".as_ref(), app.as_os_str()])
        .output()
        .expect("extract runs");
    assert_eq!(
        out.status.code(),
        Some(0),
        "extract failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ir: Value = serde_json::from_slice(&out.stdout).expect("valid ir");
    assert!(
        !has_havoc(&ir, "OrdersController.ship"),
        "trusted @InjectQueue + new Logger must not havoc ship; uncovered={:?}",
        ir["uncovered"]
    );
    let assumptions = ir["assumptions"].as_array().expect("assumptions");
    assert!(
        assumptions
            .iter()
            .any(|a| a["package"].as_str() == Some("bullmq")),
        "expected bullmq assumption in {assumptions:?}"
    );
    assert!(
        assumptions
            .iter()
            .any(|a| a["package"].as_str() == Some("@nestjs/common")),
        "expected @nestjs/common assumption in {assumptions:?}"
    );
}
