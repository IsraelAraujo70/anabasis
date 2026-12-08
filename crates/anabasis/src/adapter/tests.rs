//! Tests of the table-driven data-access layer and of framework dependency
//! injection (module scoping, custom tokens, container-vs-code construction).

use std::fs;
use std::path::{Path, PathBuf};

use oxc_allocator::Allocator;
use serde_json::{Value as Json, json};

use crate::adapter::table::TableAccess;
use crate::extract::extract;
use crate::project::Project;

const SCHEMA: &str = r#"datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  CANCELLED
  ARCHIVED
}

model Order {
  id     String      @id
  status OrderStatus @default(PENDING)
}
"#;

/// A project in a fresh directory.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str, files: &[(&str, &str)]) -> Dir {
        let root =
            std::env::temp_dir().join(format!("anabasis-adapters-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for (path, text) in [("prisma/schema.prisma", SCHEMA)].iter().chain(files) {
            let path = root.join(path);
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(path, text).expect("write");
        }
        Dir(root)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The process bodies of the IR, by process id, as JSON.
fn bodies(project: &Project<'_>) -> Json {
    let promises = crate::promises::read(project).expect("promises");
    let (ir, _) = extract(project, &promises).expect("extract");
    let mut out = serde_json::Map::new();
    for p in ir.processes {
        out.insert(p.id, serde_json::to_value(&p.body).expect("json"));
    }
    Json::Object(out)
}

fn write_to(body: &Json) -> Option<&str> {
    let [op] = body.as_array()?.as_slice() else {
        return None;
    };
    (op["op"] == "write").then(|| op["to"].as_str())?
}

/// One backend written against Prisma. [`DATASTORE_ORDERS`] is the same
/// backend, line for line, against `datastore`.
const PRISMA_ORDERS: &str = r#"import { Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '@prisma/client';

@Controller('orders')
export class OrdersController {
  constructor(private readonly db: PrismaClient) {}

  @Post()
  open() {
    return this.db.order.create({ data: {} });
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.db.$transaction(
      async (tx) => {
        const order = await tx.order.findUniqueOrThrow({ where: { id }, select: { status: true } });
        if (order.status !== 'PENDING') throw new Error('not pending');
        await tx.order.update({ where: { id, status: { equals: order.status } }, data: { status: 'CANCELLED' } });
      },
      { isolationLevel: 'Serializable' },
    );
  }

  @Post('archive')
  archive() {
    return this.db.order.updateMany({
      where: { OR: [{ status: 'CANCELLED' }, { status: { in: ['PENDING'] } }], NOT: { status: 'PENDING' } },
      data: { status: { set: 'ARCHIVED' } },
    });
  }

  @Post(':id/touch')
  touch(@Param('id') id: string) {
    return this.db.order.upsert({ where: { id }, create: { id, status: 'PENDING' }, update: { status: 'PENDING' } });
  }

  @Post(':id/raw')
  raw(@Param('id') id: string) {
    return this.db.$executeRaw`UPDATE "Order" SET status = 'ARCHIVED' WHERE id = ${id}`;
  }

  @Post(':id/purge')
  purge(@Param('id') id: string) {
    return this.db.order.delete({ where: { id } });
  }

  @Post(':id/peek')
  peek(@Param('id') id: string) {
    return this.db.$transaction(async (tx) => {
      const seen = await tx.order.findFirst({ where: { id }, select: { id: true } });
      if (seen.status === 'CANCELLED') throw new Error('gone');
      await tx.order.update({ where: { id }, data: { status: 'PENDING' } });
    });
  }

  @Post('sweep')
  async sweep() {
    const n = await this.db.order.count({ where: { status: 'PENDING' } });
    if (n > 0) {
      const done = await this.db.order.updateMany({ where: { status: { notIn: ['ARCHIVED'] } }, data: { status: 'CANCELLED' } });
      if (done.count === 0) throw new Error('raced');
      await this.db.order.create({ data: {} });
    }
  }
}
"#;

const DATASTORE_ORDERS: &str = r#"import { Controller, Param, Post } from '@nestjs/common';
import { DataStore } from 'datastore';

@Controller('orders')
export class OrdersController {
  constructor(private readonly db: DataStore) {}

  @Post()
  open() {
    return this.db.Order.insert({ values: {} });
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.db.atomically(
      async (tx) => {
        const order = await tx.Order.getOrFail({ filter: { id }, pick: { status: true } });
        if (order.status !== 'PENDING') throw new Error('not pending');
        await tx.Order.change({ filter: { id, status: { eq: order.status } }, values: { status: 'CANCELLED' } });
      },
      { level: 'strict' },
    );
  }

  @Post('archive')
  archive() {
    return this.db.Order.changeAll({
      filter: { any: [{ status: 'CANCELLED' }, { status: { oneOf: ['PENDING'] } }], none: { status: 'PENDING' } },
      values: { status: { to: 'ARCHIVED' } },
    });
  }

  @Post(':id/touch')
  touch(@Param('id') id: string) {
    return this.db.Order.save({ filter: { id }, ifMissing: { id, status: 'PENDING' }, ifFound: { status: 'PENDING' } });
  }

  @Post(':id/raw')
  raw(@Param('id') id: string) {
    return this.db.exec`UPDATE "Order" SET status = 'ARCHIVED' WHERE id = ${id}`;
  }

  @Post(':id/purge')
  purge(@Param('id') id: string) {
    return this.db.Order.remove({ filter: { id } });
  }

  @Post(':id/peek')
  peek(@Param('id') id: string) {
    return this.db.atomically(async (tx) => {
      const seen = await tx.Order.get({ filter: { id }, pick: { id: true } });
      if (seen.status === 'CANCELLED') throw new Error('gone');
      await tx.Order.change({ filter: { id }, values: { status: 'PENDING' } });
    });
  }

  @Post('sweep')
  async sweep() {
    const n = await this.db.Order.tally({ filter: { status: 'PENDING' } });
    if (n > 0) {
      const done = await this.db.Order.changeAll({ filter: { status: { noneOf: ['ARCHIVED'] } }, values: { status: 'CANCELLED' } });
      if (done.moved === 0) throw new Error('raced');
      await this.db.Order.insert({ values: {} });
    }
  }
}
"#;

/// The op kinds of a body, nested ones included, in order.
fn op_kinds(body: &Json, out: &mut Vec<String>) {
    match body {
        Json::Array(items) => items.iter().for_each(|i| op_kinds(i, out)),
        Json::Object(o) => {
            if let Some(op) = o.get("op").and_then(Json::as_str) {
                out.push(op.to_owned());
            }
            o.values().for_each(|v| op_kinds(v, out));
        }
        _ => {}
    }
}

/// Every process of `expected` is in `ir` too, and does nothing there.
fn assert_no_data_access(ir: &Json, expected: &Json) {
    let ids =
        |j: &Json| -> Vec<String> { j.as_object().expect("processes").keys().cloned().collect() };
    assert_eq!(ids(ir), ids(expected), "{ir:#}");
    for (id, body) in ir.as_object().expect("processes") {
        assert_eq!(*body, json!([]), "{id} in {ir:#}");
    }
}

#[test]
fn a_library_is_its_table_and_needs_no_code() {
    let table = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data-access/datastore.toml"),
    )
    .expect("the datastore table");
    let datastore: &'static TableAccess =
        Box::leak(Box::new(TableAccess::parse(&table).expect("a valid table")));

    let prisma_dir = Dir::new(
        "table-prisma",
        &[("src/orders.controller.ts", PRISMA_ORDERS)],
    );
    let store_dir = Dir::new(
        "table-datastore",
        &[("src/orders.controller.ts", DATASTORE_ORDERS)],
    );
    let allocator = Allocator::default();
    let mut prisma_project = Project::load(&allocator, prisma_dir.path()).expect("load");
    let mut store_project = Project::load(&allocator, store_dir.path()).expect("load");

    // Under Prisma's table, the datastore backend makes no data access:
    // every entry point is there, with nothing in it.
    let unknown = bodies(&store_project);

    // Under its own table, the IR is exactly the Prisma backend's, op for op
    // and position for position.
    store_project.data = datastore;
    let prisma = bodies(&prisma_project);
    let store = bodies(&store_project);
    assert_eq!(store, prisma);
    assert_no_data_access(&unknown, &prisma);

    // The other way round: under the datastore's table, the Prisma backend
    // makes none either. Nothing in the interpreter knows Prisma's names.
    prisma_project.data = datastore;
    assert_no_data_access(&bodies(&prisma_project), &prisma);

    // The IR both backends give has every kind of op the backend makes (the
    // count is an `aggregate` only under a promise that counts rows).
    let mut kinds = Vec::new();
    op_kinds(&prisma, &mut kinds);
    for kind in ["create", "transaction", "read", "write", "if", "havoc"] {
        assert!(kinds.iter().any(|k| k == kind), "no `{kind}` in {prisma:#}");
    }
    // The filter, the selection and the write's count each come from the
    // table: a name it got wrong would change these.
    let archive = &prisma["OrdersController.archive"][0];
    assert_eq!(
        archive["where"],
        json!({ "in": ["CANCELLED"] }),
        "{archive:#}"
    );
    let peek = &prisma["OrdersController.peek"][0]["body"];
    assert_eq!(peek[0]["cond"], "opaque", "{peek:#}");
    let sweep = &prisma["OrdersController.sweep"][0]["then"];
    assert_eq!(sweep[1]["op"], "if", "{sweep:#}");
    assert_ne!(sweep[1]["cond"], "opaque", "{sweep:#}");
    let tx = &prisma["OrdersController.cancel"][0];
    assert_eq!(tx["isolation"], "serializable", "{tx:#}");
    assert_eq!(tx["body"][0]["on_no_match"], "throw", "{tx:#}");
    assert_eq!(tx["body"][2]["where"]["same_as"], "order", "{tx:#}");
}

const REPOS: &str = r#"import { PrismaClient } from '@prisma/client';

export abstract class Repo {
  abstract close(id: string): Promise<void>;
}

export class CancellingRepo extends Repo {
  constructor(private readonly db: PrismaClient) {
    super();
  }

  async close(id: string) {
    await this.db.order.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'CANCELLED' } });
  }
}

export class ArchivingRepo extends Repo {
  constructor(private readonly db: PrismaClient) {
    super();
  }

  async close(id: string) {
    await this.db.order.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'ARCHIVED' } });
  }
}

export class Sweeper {
  constructor(private readonly repo: Repo) {}

  async run(id: string) {
    await this.repo.close(id);
  }
}
"#;

fn cron_repos() -> String {
    REPOS
        .replace("async run", "@Cron('* * * * *')\n  async run")
        .replace(
            "import { PrismaClient } from '@prisma/client';",
            "import { PrismaClient } from '@prisma/client';\nimport { Cron } from '@nestjs/schedule';",
        )
}

const TWO_PROVIDERS: &str = r#"import { Module } from '@nestjs/common';
import { ArchivingRepo, CancellingRepo, Repo, Sweeper } from './repos.js';

@Module({
  providers: [
    Sweeper,
    { provide: Repo, useClass: CancellingRepo },
    { provide: Repo, useClass: ArchivingRepo },
  ],
})
export class SweepModule {}
"#;

#[test]
fn a_set_of_providers_from_the_container_runs_as_alternatives() {
    let repos = cron_repos();
    let dir = Dir::new(
        "framework",
        &[("src/repos.ts", &repos), ("src/modules.ts", TWO_PROVIDERS)],
    );
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir.path()).expect("load");
    let ir = bodies(&project);
    let body = &ir["Sweeper.run"];
    let [alternative] = body.as_array().expect("ops").as_slice() else {
        panic!("one choice expected: {body:#}");
    };
    assert_eq!(alternative["op"], "if", "{body:#}");
    assert_eq!(alternative["cond"], "opaque", "{body:#}");
    assert_eq!(
        write_to(&alternative["then"]),
        Some("CANCELLED"),
        "{body:#}"
    );
    assert_eq!(write_to(&alternative["else"]), Some("ARCHIVED"), "{body:#}");
    // Each alternative is the implementation's own statement, under the
    // call through the abstract class.
    assert_eq!(
        alternative["then"][0]["via"],
        json!(["src/repos.ts:33:11"]),
        "{body:#}"
    );

    // A container that cannot say (no module holds Sweeper) leaves the
    // abstract class to its type: a dependency the extractor cannot resolve.
    let dir = Dir::new("framework-unsure", &[("src/repos.ts", &repos)]);
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir.path()).expect("load");
    let ir = bodies(&project);
    let ops = ir["Sweeper.run"].as_array().expect("ops");
    assert!(
        !ops.is_empty() && ops.iter().all(|op| op["op"] == "havoc"),
        "{ir:#}"
    );
}

const MODULES: &str = r#"import { Module } from '@nestjs/common';
import { ArchivingRepo, CancellingRepo, Repo, Sweeper } from './repos.js';

@Module({
  providers: [Sweeper, { provide: Repo, useClass: CancellingRepo }],
})
export class SweepModule {}

@Module({
  providers: [{ provide: Repo, useClass: ArchivingRepo }],
  exports: [Repo],
})
export class ArchiveModule {}
"#;

#[test]
fn nestjs_gives_a_class_the_providers_of_its_own_module() {
    let dir = Dir::new(
        "nest-modules",
        &[("src/repos.ts", &cron_repos()), ("src/modules.ts", MODULES)],
    );
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir.path()).expect("load");
    let ir = bodies(&project);
    // Sweeper is in SweepModule, which binds Repo to CancellingRepo; the
    // binding in ArchiveModule, which SweepModule does not import, is not
    // its own.
    assert_eq!(write_to(&ir["Sweeper.run"]), Some("CANCELLED"), "{ir:#}");
}

/// `Repo` and its two implementations, without a consumer.
fn repos_only() -> String {
    REPOS[..REPOS.find("export class Sweeper").expect("Sweeper")].to_owned()
}

/// A project with the repositories and `src/app.ts`, and the IR of
/// `Sweeper.run` (a cron) under NestJS.
fn sweeper_run(name: &str, app: &str) -> Json {
    process_with(name, app, &[], "Sweeper.run")
}

/// The IR of `process` in a project with the repositories, `src/app.ts` and
/// `more` files.
fn process_with(name: &str, app: &str, more: &[(&str, &str)], process: &str) -> Json {
    let repos = repos_only();
    let mut files = vec![("src/repos.ts", repos.as_str()), ("src/app.ts", app)];
    files.extend_from_slice(more);
    let dir = Dir::new(name, &files);
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir.path()).expect("load");
    let ir = bodies(&project);
    ir[process].clone()
}

fn only_havoc(body: &Json) -> bool {
    body.as_array()
        .is_some_and(|ops| !ops.is_empty() && ops.iter().all(|op| op["op"] == "havoc"))
}

const APP_HEAD: &str = r#"import { Inject, Module, Global } from '@nestjs/common';
import { APP_GUARD } from '@nestjs/core';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export class Sweeper {
  constructor(private readonly repo: Repo) {}

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}
"#;

#[test]
fn a_field_the_code_fills_is_not_injected_by_its_type() {
    let app = r#"import { Inject, Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export class Sweeper {
  private repo: Repo;

  constructor(@Inject('ARCHIVE') repo: Repo) {
    this.repo = repo;
  }

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}

@Module({
  providers: [Sweeper, { provide: Repo, useClass: CancellingRepo }, { provide: 'ARCHIVE', useClass: ArchivingRepo }],
})
export class AppModule {}
"#;
    let body = sweeper_run("field", app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_class_no_module_holds_gets_nothing_from_the_graph() {
    let app = format!(
        "{APP_HEAD}\n@Module({{ providers: [{{ provide: Repo, useClass: CancellingRepo }}] }})\nexport class AppModule {{}}\n"
    );
    let body = sweeper_run("homeless", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn an_import_the_graph_cannot_read_leaves_it_incomplete() {
    let app = format!(
        "{APP_HEAD}
function makeRepoModule() {{
  return {{ module: class {{}}, providers: [{{ provide: Repo, useClass: ArchivingRepo }}] }};
}}
const RepoModule = makeRepoModule();

@Global()
@Module({{ providers: [{{ provide: Repo, useClass: CancellingRepo }}], exports: [Repo] }})
export class SharedModule {{}}

@Module({{ imports: [RepoModule], providers: [Sweeper] }})
export class AppModule {{}}
"
    );
    let body = sweeper_run("const-import", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn an_alias_is_not_resolved_where_it_is_used() {
    let app = r#"import { Inject, Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export class Sweeper {
  constructor(@Inject('REPO') private readonly repo: Repo) {}

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}

@Module({
  providers: [{ provide: 'CACHE', useClass: ArchivingRepo }, { provide: 'REPO', useExisting: 'CACHE' }],
  exports: ['REPO'],
})
export class InfraModule {}

@Module({ imports: [InfraModule], providers: [Sweeper, { provide: 'CACHE', useClass: CancellingRepo }] })
export class AppModule {}
"#;
    let body = sweeper_run("alias", app);
    // `useExisting: 'CACHE'` resolves in `InfraModule` (ArchivingRepo), never
    // in `AppModule` where `Sweeper` consumes `'REPO'` (CancellingRepo).
    assert_eq!(write_to(&body), Some("ARCHIVED"), "{body:#}");
}

#[test]
fn an_instance_a_factory_builds_is_not_injected_by_the_graph() {
    let app = format!(
        "{APP_HEAD}
@Module({{
  providers: [
    {{ provide: Repo, useClass: CancellingRepo }},
    {{ provide: 'ARCHIVE', useClass: ArchivingRepo }},
    {{ provide: Sweeper, useFactory: (r: Repo) => new Sweeper(r), inject: ['ARCHIVE'] }},
  ],
}})
export class AppModule {{}}
"
    );
    let body = sweeper_run("factory", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_package_token_keeps_the_graph_readable() {
    let app = format!(
        "{APP_HEAD}
class Guard {{}}

@Module({{ providers: [Sweeper, {{ provide: Repo, useClass: CancellingRepo }}, {{ provide: APP_GUARD, useClass: Guard }}] }})
export class AppModule {{}}
"
    );
    let body = sweeper_run("package-token", &app);
    assert_eq!(write_to(&body), Some("CANCELLED"), "{body:#}");
}

#[test]
fn a_module_imported_through_a_barrel_is_resolved() {
    let orders = r#"import { Module } from '@nestjs/common';
import { ArchivingRepo, Repo } from '../repos.js';

@Module({ providers: [{ provide: Repo, useClass: ArchivingRepo }], exports: [Repo] })
export class OrdersModule {}
"#;
    let app = format!(
        "{APP_HEAD}
import {{ OrdersModule }} from './orders/index.js';

@Global()
@Module({{ providers: [{{ provide: Repo, useClass: CancellingRepo }}], exports: [Repo] }})
export class SharedModule {{}}

@Module({{ imports: [OrdersModule], providers: [Sweeper] }})
export class AppModule {{}}
"
    );
    let body = process_with(
        "barrel",
        &app,
        &[
            ("src/orders/orders.module.ts", orders),
            (
                "src/orders/index.ts",
                "export * from './orders.module.js';\n",
            ),
        ],
        "Sweeper.run",
    );
    let json = body.to_string();
    assert!(!json.contains("\"havoc\""), "{body:#}");
    assert!(json.contains("\"ARCHIVED\""), "{body:#}");
    assert!(json.contains("\"CANCELLED\""), "{body:#}");
}

#[test]
fn a_parent_constructor_parameter_is_what_super_passes() {
    let app = r#"import { Inject, Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export abstract class Base {
  constructor(@Inject('REPO') protected readonly repo: Repo) {}
}

export class Sweeper extends Base {
  constructor(@Inject('ARCHIVE') archive: Repo) {
    super(archive);
  }

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}

@Module({
  providers: [Sweeper, { provide: 'REPO', useClass: CancellingRepo }, { provide: 'ARCHIVE', useClass: ArchivingRepo }],
})
export class AppModule {}
"#;
    let body = sweeper_run("super-param", app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn inherited_dependencies_reach_the_database_through_the_subclass_module() {
    let app = r#"import { Inject, Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { later } from 'some-scheduler';
import { CancellingRepo, Repo } from './repos.js';

export class Quiet {
  async close(id: string) {}
}

export class Base {
  constructor(@Inject('REPO') protected readonly repo: Repo) {}

  async close(id: string) {
    await this.repo.close(id);
  }
}

export class Sub extends Base {}

export class Runner {
  constructor(private readonly sub: Sub) {}

  @Cron('* * * * *')
  async run(id: string) {
    later(() => this.sub.close(id));
  }
}

@Module({ providers: [Runner, Sub, { provide: 'REPO', useClass: CancellingRepo }] })
export class AppModule {}
"#;
    let body = process_with("inherited", app, &[], "Runner.run");
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_decorator_of_the_project_keeps_the_type_from_naming_the_token() {
    let app = r#"import { Inject, Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export const InjectArchive = () => Inject('ARCHIVE');

export class Sweeper {
  constructor(@InjectArchive() private readonly repo: Repo) {}

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}

@Module({
  providers: [Sweeper, { provide: Repo, useClass: CancellingRepo }, { provide: 'ARCHIVE', useClass: ArchivingRepo }],
})
export class AppModule {}
"#;
    let body = sweeper_run("own-decorator", app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_field_with_an_empty_inject_is_injected_by_its_type() {
    let app = r#"import { Inject, Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { CancellingRepo, Repo } from './repos.js';

export class Sweeper {
  @Inject() private readonly repo: Repo;

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}

@Module({ providers: [Sweeper, { provide: Repo, useClass: CancellingRepo }] })
export class AppModule {}
"#;
    let body = sweeper_run("empty-inject", app);
    assert_eq!(write_to(&body), Some("CANCELLED"), "{body:#}");
}

#[test]
fn a_class_a_factory_also_builds_gets_nothing_from_the_graph() {
    let app = format!(
        "{APP_HEAD}
import {{ PrismaClient }} from '@prisma/client';

@Module({{ providers: [Sweeper, {{ provide: Repo, useClass: CancellingRepo }}] }})
export class SweepModule {{}}

@Module({{
  providers: [
    {{
      provide: 'ARCHIVE_SWEEPER',
      useFactory: (db: PrismaClient) => new Sweeper(new ArchivingRepo(db)),
      inject: [PrismaClient],
    }},
  ],
}})
export class ArchiveModule {{}}
"
    );
    let body = sweeper_run("factory-builds", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn an_export_written_as_a_provider_exports_its_token() {
    let app = format!(
        "{APP_HEAD}
@Module({{
  providers: [{{ provide: Repo, useClass: ArchivingRepo }}],
  exports: [{{ provide: Repo, useClass: ArchivingRepo }}],
}})
export class InfraModule {{}}

@Global()
@Module({{ providers: [{{ provide: Repo, useClass: CancellingRepo }}], exports: [Repo] }})
export class SharedModule {{}}

@Module({{ imports: [InfraModule, SharedModule], providers: [Sweeper] }})
export class AppModule {{}}
"
    );
    let body = sweeper_run("export-object", &app);
    let text = body.to_string();
    assert!(text.contains("\"ARCHIVED\""), "{body:#}");
}

#[test]
fn a_project_module_handed_to_a_package_call_leaves_the_graph_incomplete() {
    let app = format!(
        "{APP_HEAD}
import {{ ConditionalModule }} from '@nestjs/config';

@Module({{ providers: [{{ provide: Repo, useClass: ArchivingRepo }}], exports: [Repo] }})
export class OrdersModule {{}}

@Global()
@Module({{ providers: [{{ provide: Repo, useClass: CancellingRepo }}], exports: [Repo] }})
export class SharedModule {{}}

@Module({{
  imports: [SharedModule, ConditionalModule.registerWhen(OrdersModule, 'ORDERS_ENABLED')],
  providers: [Sweeper],
}})
export class AppModule {{}}
"
    );
    let body = sweeper_run("conditional-module", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn an_inherited_handler_is_checked_with_every_subclass_dependencies() {
    let app = r#"import { Module } from '@nestjs/common';
import { OnEvent } from '@nestjs/event-emitter';
import { CancellingRepo, Repo } from './repos.js';

export class Quiet extends Repo {
  async close(id: string) {}
}

export class Base {
  constructor(protected readonly repo: Repo) {}

  @OnEvent('order.expired')
  async expire(id: string) {
    await this.repo.close(id);
  }
}

export class Sub extends Base {}

@Module({ providers: [Base, { provide: Repo, useClass: Quiet }] })
export class QuietModule {}

@Module({ providers: [Sub, { provide: Repo, useClass: CancellingRepo }] })
export class AppModule {}
"#;
    let repos = repos_only();
    let dir = Dir::new(
        "inherited-handler",
        &[("src/repos.ts", repos.as_str()), ("src/app.ts", app)],
    );
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir.path()).expect("load");
    let promises = crate::promises::read(&project).expect("promises");
    let (ir, _) = extract(&project, &promises).expect("extract");
    assert!(
        ir.uncovered.iter().any(|u| u.why.contains("Base.expire")),
        "{:#?}",
        ir.uncovered
    );
}

/// The `uncovered` reasons of a project with the repositories and `src/app.ts`.
fn uncovered_of(name: &str, app: &str) -> Vec<String> {
    let repos = repos_only();
    let dir = Dir::new(
        name,
        &[("src/repos.ts", repos.as_str()), ("src/app.ts", app)],
    );
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir.path()).expect("load");
    let promises = crate::promises::read(&project).expect("promises");
    let (ir, _) = extract(&project, &promises).expect("extract");
    ir.uncovered.into_iter().map(|u| u.why).collect()
}

/// `Base` holds a `Repo`: quiet in its own module, writing in `Sub`'s.
const TWO_HOMES: &str = r#"
@Module({ providers: [Base, { provide: Repo, useClass: Quiet }] })
export class QuietModule {}

@Module({ providers: [Sub, { provide: Repo, useClass: CancellingRepo }] })
export class AppModule {}
"#;

const QUIET_HEAD: &str = r#"import { Module } from '@nestjs/common';
import { OnEvent } from '@nestjs/event-emitter';
import { CancellingRepo, Repo } from './repos.js';

export class Quiet extends Repo {
  async close(id: string) {}
}
"#;

#[test]
fn super_reaches_the_parent_with_the_subclass_dependencies() {
    let app = format!(
        "{QUIET_HEAD}
export class Base {{
  constructor(protected readonly repo: Repo) {{}}

  async cancel(id: string) {{
    await this.repo.close(id);
  }}
}}

export class Sub extends Base {{
  @OnEvent('order.expired')
  async expire(id: string) {{
    await super.cancel(id);
  }}
}}
{TWO_HOMES}"
    );
    let why = uncovered_of("super-subclass", &app);
    assert!(why.iter().any(|w| w.contains("Sub.expire")), "{why:#?}");
}

#[test]
fn what_a_method_reaches_is_not_shared_between_classes_of_this() {
    let app = format!(
        "{QUIET_HEAD}
export class Base {{
  constructor(protected readonly repo: Repo) {{}}

  @OnEvent('order.expired')
  async expire(id: string) {{
    await this.helper(id);
  }}

  async helper(id: string) {{
    await this.repo.close(id);
  }}
}}

export class Sub extends Base {{}}
{TWO_HOMES}"
    );
    let why = uncovered_of("cache-this", &app);
    assert!(why.iter().any(|w| w.contains("Base.expire")), "{why:#?}");
}

/// `Sweeper` injected through `decorator`, imported from `from`.
fn sweeper_with_decorator(decorator_import: &str) -> String {
    format!(
        r#"import {{ Module }} from '@nestjs/common';
import {{ Cron }} from '@nestjs/schedule';
import {{ ArchivingRepo, CancellingRepo, Repo }} from './repos.js';
{decorator_import}

export class Sweeper {{
  constructor(@InjectArchive() private readonly repo: Repo) {{}}

  @Cron('* * * * *')
  async run(id: string) {{
    await this.repo.close(id);
  }}
}}

@Module({{
  providers: [Sweeper, {{ provide: Repo, useClass: CancellingRepo }}, {{ provide: 'ARCHIVE', useClass: ArchivingRepo }}],
}})
export class AppModule {{}}
"#
    )
}

#[test]
fn a_project_decorator_from_another_file_keeps_the_type_from_naming_the_token() {
    let app = sweeper_with_decorator("import { InjectArchive } from './tokens.js';");
    let tokens = "import { Inject } from '@nestjs/common';\nexport const InjectArchive = () => Inject('ARCHIVE');\n";
    let body = process_with(
        "decorator-file",
        &app,
        &[("src/tokens.ts", tokens)],
        "Sweeper.run",
    );
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_package_decorator_other_than_inject_keeps_the_type_from_naming_the_token() {
    let app = sweeper_with_decorator("import { InjectArchive } from 'archive-kit';");
    let body = sweeper_run("decorator-package", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_module_decorator_through_an_alias_leaves_the_graph_incomplete() {
    let app = r#"import { Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { Module as M } from './common.js';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export class Sweeper {
  constructor(private readonly repo: Repo) {}

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}

@Module({ providers: [Sweeper, { provide: Repo, useClass: CancellingRepo }] })
export class AppModule {}

@M({ providers: [Sweeper, { provide: Repo, useClass: ArchivingRepo }] })
export class WorkerModule {}
"#;
    let body = process_with(
        "module-alias",
        app,
        &[(
            "src/common.ts",
            "export { Module } from '@nestjs/common';\n",
        )],
        "Sweeper.run",
    );
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn an_instance_a_constant_holds_for_a_value_provider_is_built_by_code() {
    let app = format!(
        "{APP_HEAD}
import {{ PrismaClient }} from '@prisma/client';

export const legacy = new Sweeper(new ArchivingRepo(new PrismaClient()));

@Module({{
  providers: [Sweeper, {{ provide: Repo, useClass: CancellingRepo }}, {{ provide: 'LEGACY', useValue: legacy }}],
}})
export class AppModule {{}}
"
    );
    let body = sweeper_run("constant-instance", &app);
    assert!(only_havoc(&body), "{body:#}");
}

/// Copies a project, without installed or generated code.
fn copy_project(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).expect("read dir") {
        let entry = entry.expect("entry");
        let name = entry.file_name();
        if matches!(name.to_str(), Some("node_modules" | "generated")) {
            continue;
        }
        let path = entry.path();
        let target = to.join(&name);
        if path.is_dir() {
            fs::create_dir_all(&target).expect("mkdir");
            copy_project(&path, &target);
        } else {
            fs::copy(&path, &target).expect("copy");
        }
    }
}

#[test]
fn a_configured_ambient_client_stays_ambient_whatever_the_module_binds() {
    let case =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../corpus/cases/25-order-ambient-tx/fixed");
    let root =
        std::env::temp_dir().join(format!("anabasis-adapters-{}-ambient", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("mkdir");
    copy_project(&case, &root);
    let dir = Dir(root);
    let module = dir.path().join("src/prisma/prisma.module.ts");
    let text = fs::read_to_string(&module).expect("module");
    let bound = text.replace(
        "{ provide: Db, useFactory: ambientDb, inject: [PrismaService] }",
        "{ provide: Db, useClass: PrismaService }",
    );
    assert_ne!(text, bound, "the case's module changed: update this test");

    let ir = |dir: &Path| {
        let allocator = Allocator::default();
        let project = Project::load(&allocator, dir).expect("load");
        serde_json::to_string(&bodies(&project)).expect("json")
    };
    let factory = ir(dir.path());
    fs::write(&module, bound).expect("write");
    assert_eq!(ir(dir.path()), factory);
}

#[test]
fn a_use_class_the_extractor_cannot_resolve_leaves_the_graph_incomplete() {
    let app = format!(
        "{APP_HEAD}
export class DrySweeper extends Sweeper {{}}

@Module({{
  providers: [
    {{ provide: 'SWEEPER', useClass: process.env.DRY ? DrySweeper : Sweeper }},
    {{ provide: Repo, useClass: ArchivingRepo }},
  ],
}})
export class AppModule {{}}

@Module({{ providers: [Sweeper, {{ provide: Repo, useClass: CancellingRepo }}] }})
export class ToolsModule {{}}
"
    );
    let body = sweeper_run("use-class-expr", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_controller_the_extractor_cannot_resolve_leaves_the_graph_incomplete() {
    let app = r#"import { Controller, Module, Param, Post } from '@nestjs/common';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

@Controller('sweep')
export class Sweeper {
  constructor(private readonly repo: Repo) {}

  @Post(':id')
  async run(@Param('id') id: string) {
    await this.repo.close(id);
  }
}

export class AdminSweeper extends Sweeper {}

@Module({
  controllers: [process.env.ADMIN ? AdminSweeper : Sweeper],
  providers: [{ provide: Repo, useClass: ArchivingRepo }],
})
export class AppModule {}

@Module({ controllers: [Sweeper], providers: [{ provide: Repo, useClass: CancellingRepo }] })
export class ToolsModule {}
"#;
    let body = sweeper_run("controller-expr", app);
    assert!(only_havoc(&body), "{body:#}");
}

/// A copy of a corpus twin with `edit` applied to one of its files.
fn corpus_copy(name: &str, case: &str, file: &str, edit: impl Fn(&str) -> String) -> Dir {
    let from = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(case);
    let root =
        std::env::temp_dir().join(format!("anabasis-adapters-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("mkdir");
    copy_project(&from, &root);
    let path = root.join(file);
    let text = fs::read_to_string(&path).expect("file");
    let edited = edit(&text);
    assert_ne!(text, edited, "{case}/{file} changed: update this test");
    fs::write(&path, edited).expect("write");
    Dir(root)
}

#[test]
fn an_inherited_handler_that_is_a_counted_call_is_reported() {
    let dir = corpus_copy(
        "counted-handler",
        "38-job-paid-call/fixed",
        "src/jobs/geocoder.client.ts",
        |t| {
            t.replacen("import { Injectable } from '@nestjs/common';", "import { Injectable } from '@nestjs/common';\nimport { OnEvent } from '@nestjs/event-emitter';", 1)
                .replacen("  async geocode(", "  @OnEvent('geocode.requested')\n  async geocode(", 1)
        },
    );
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir.path()).expect("load");
    let promises = crate::promises::read(&project).expect("promises");
    let (ir, _) = extract(&project, &promises).expect("extract");
    assert!(
        ir.uncovered
            .iter()
            .any(|u| u.why.contains("GeocoderClient.geocode")),
        "{:#?}",
        ir.uncovered
    );
}

/// `Sweeper` in `SweepModule` with `Repo` cancelling, and `extra` in another module.
fn sweep_and(extra: &str) -> String {
    format!(
        "{APP_HEAD}
@Module({{ providers: [Sweeper, {{ provide: Repo, useClass: CancellingRepo }}] }})
export class SweepModule {{}}
{extra}"
    )
}

#[test]
fn a_factory_that_calls_anything_leaves_the_graph_incomplete() {
    let app = sweep_and(
        "
export class SweeperFactory {
  static archiving(db: PrismaClient) {
    return new Sweeper(new ArchivingRepo(db));
  }
}

@Module({ providers: [{ provide: 'ARCHIVE_SWEEPER', useFactory: (db: PrismaClient) => SweeperFactory.archiving(db), inject: [PrismaClient] }] })
export class ArchiveModule {}
",
    )
    .replace("import { Cron }", "import { PrismaClient } from '@prisma/client';\nimport { Cron }");
    let body = sweeper_run("factory-calls", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_constant_alias_of_a_class_is_that_class_as_a_token() {
    let app = format!(
        "{APP_HEAD}
export const REPO = Repo;

@Module({{ providers: [{{ provide: Repo, useClass: CancellingRepo }}], exports: [Repo] }})
export class InfraModule {{}}

@Module({{ imports: [InfraModule], providers: [Sweeper, {{ provide: REPO, useClass: ArchivingRepo }}] }})
export class AppModule {{}}
"
    );
    let body = sweeper_run("class-alias", &app);
    assert_eq!(write_to(&body), Some("ARCHIVED"), "{body:#}");
}

#[test]
fn a_class_handed_to_a_package_module_may_be_built_there() {
    let app = sweep_and(
        "
import { CacheModule } from '@nestjs/cache-manager';

@Global()
@Module({ providers: [{ provide: Repo, useClass: ArchivingRepo }], exports: [Repo] })
export class SharedModule {}

@Module({ imports: [CacheModule.registerAsync({ useClass: Sweeper })] })
export class CacheSetupModule {}
",
    );
    let body = sweeper_run("package-builds", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_class_a_decorator_names_is_built_by_the_framework() {
    let app = sweep_and(
        "
import { Controller, Get, UseGuards } from '@nestjs/common';

@Controller('x')
@UseGuards(Sweeper)
export class XController {
  @Get()
  get() {
    return 1;
  }
}

@Module({ controllers: [XController], providers: [{ provide: Repo, useClass: ArchivingRepo }] })
export class XModule {}
",
    );
    let body = sweeper_run("guard", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_class_a_module_method_hands_on_is_built_by_the_framework() {
    let app = sweep_and(
        "
@Module({ providers: [{ provide: Repo, useClass: ArchivingRepo }] })
export class XModule {
  configure(consumer: { apply(x: unknown): { forRoutes(r: string): void } }) {
    consumer.apply(Sweeper).forRoutes('*');
  }
}
",
    );
    let body = sweeper_run("middleware", &app);
    assert!(only_havoc(&body), "{body:#}");
}

/// Round eleven: every one of these used to give `CANCELLED` alone.
fn assert_unsure(name: &str, extra: &str, more: &[(&str, &str)]) {
    let app = sweep_and(extra);
    let body = process_with(name, &app, more, "Sweeper.run");
    assert!(only_havoc(&body), "{name}: {body:#}");
}

#[test]
fn a_use_class_through_a_constant_leaves_the_class_unsure() {
    assert_unsure(
        "use-class-const",
        "
export class DrySweeper extends Sweeper {}
const SWEEPER_CLASS = process.env.DRY ? DrySweeper : Sweeper;

@Module({ providers: [{ provide: 'SWEEPER', useClass: SWEEPER_CLASS }, { provide: Repo, useClass: ArchivingRepo }] })
export class AppModule {}
",
        &[],
    );
}

#[test]
fn a_controller_through_a_constant_leaves_the_class_unsure() {
    assert_unsure(
        "controller-const",
        "
const SWEEP_CONTROLLER = Sweeper;

@Module({ controllers: [SWEEP_CONTROLLER], providers: [{ provide: Repo, useClass: ArchivingRepo }] })
export class AppModule {}
",
        &[],
    );
}

#[test]
fn a_module_decorator_wrapped_in_a_function_leaves_the_graph_incomplete() {
    assert_unsure(
        "wrapped-module",
        "
export const ArchiveApp = () => Module({ providers: [Sweeper, { provide: Repo, useClass: ArchivingRepo }] });

@ArchiveApp()
export class AppModule {}
",
        &[],
    );
}

#[test]
fn a_dynamic_root_module_at_bootstrap_leaves_the_graph_incomplete() {
    let main = "import { NestFactory } from '@nestjs/core';
import { SweepModule, Sweeper } from './app.js';
import { ArchivingRepo, Repo } from './repos.js';

await NestFactory.createApplicationContext({ module: SweepModule, providers: [Sweeper, { provide: Repo, useClass: ArchivingRepo }] });
";
    assert_unsure("dynamic-root", "", &[("src/main.ts", main)]);
}

#[test]
fn a_class_reaching_a_decorator_through_a_function_is_built_by_the_framework() {
    assert_unsure(
        "composed-guard",
        "
import { Controller, Get, UseGuards, applyDecorators } from '@nestjs/common';

export function Swept() {
  return applyDecorators(UseGuards(Sweeper));
}

@Controller('x')
@Swept()
export class XController {
  @Get()
  get() {
    return 1;
  }
}

@Module({ controllers: [XController], providers: [{ provide: Repo, useClass: ArchivingRepo }] })
export class XModule {}
",
        &[],
    );
}

#[test]
fn middleware_through_a_constant_is_built_by_the_framework() {
    assert_unsure(
        "middleware-const",
        "
const MIDDLEWARE = [Sweeper];

@Module({ providers: [{ provide: Repo, useClass: ArchivingRepo }] })
export class XModule {
  configure(consumer: { apply(...x: unknown[]): { forRoutes(r: string): void } }) {
    consumer.apply(...MIDDLEWARE).forRoutes('*');
  }
}
",
        &[],
    );
}

#[test]
fn package_module_options_through_a_constant_build_the_class() {
    assert_unsure(
        "package-options-const",
        "
import { CacheModule } from '@nestjs/cache-manager';

const cacheOptions = { useClass: Sweeper };

@Global()
@Module({ providers: [{ provide: Repo, useClass: ArchivingRepo }], exports: [Repo] })
export class SharedModule {}

@Module({ imports: [CacheModule.registerAsync(cacheOptions)] })
export class CacheSetupModule {}
",
        &[],
    );
}

/// Round twelve: `XModule` binds `Repo` to `ArchivingRepo` and uses `Sweeper`
/// as a guard named through `name`.
fn guard_through(import: &str, name: &str) -> String {
    format!(
        "
import {{ Controller, Get, UseGuards }} from '@nestjs/common';
{import}

@Controller('x')
@UseGuards({name})
export class XController {{
  @Get()
  get() {{
    return 1;
  }}
}}

@Module({{ controllers: [XController], providers: [{{ provide: Repo, useClass: ArchivingRepo }}] }})
export class XModule {{}}
"
    )
}

#[test]
fn a_class_named_through_a_namespace_import_leaves_the_graph_incomplete() {
    let x = guard_through("import * as sweep from './app.js';", "sweep.Sweeper");
    let x = format!(
        "import {{ Module }} from '@nestjs/common';\nimport {{ ArchivingRepo, Repo }} from './repos.js';\n{x}"
    );
    assert_unsure("namespace-guard", "", &[("src/x.ts", &x)]);
}

#[test]
fn a_class_named_through_a_barrel_leaves_the_graph_incomplete() {
    let x = guard_through("import { Sweeper } from './index.js';", "Sweeper");
    let x = format!(
        "import {{ Module }} from '@nestjs/common';\nimport {{ ArchivingRepo, Repo }} from './repos.js';\n{x}"
    );
    assert_unsure(
        "barrel-guard",
        "",
        &[
            ("src/x.ts", &x),
            ("src/index.ts", "export * from './app.js';\n"),
        ],
    );
}

#[test]
fn a_provider_with_several_use_keys_is_not_read() {
    assert_unsure(
        "several-uses",
        "
import { PrismaClient } from '@prisma/client';

@Module({
  providers: [
    {
      provide: 'ARCHIVE_SWEEPER',
      useValue: undefined,
      useFactory: (db: PrismaClient) => new Sweeper(new ArchivingRepo(db)),
      inject: [PrismaClient],
    },
  ],
})
export class ArchiveModule {}
",
        &[],
    );
}

#[test]
fn a_dynamic_root_with_a_computed_provider_key_leaves_the_graph_incomplete() {
    let main = "import { NestFactory } from '@nestjs/core';
import { SweepModule } from './app.js';
import { ArchivingRepo, Repo } from './repos.js';

const PROVIDE = 'provide';
await NestFactory.createApplicationContext({ module: SweepModule, providers: [{ [PROVIDE]: Repo, useClass: ArchivingRepo }] });
";
    assert_unsure("computed-root", "", &[("src/main.ts", main)]);
}

#[test]
fn a_module_on_an_anonymous_class_leaves_the_graph_incomplete() {
    let worker = "import { Module } from '@nestjs/common';
import { Sweeper } from './app.js';
import { ArchivingRepo, Repo } from './repos.js';

@Module({ providers: [Sweeper, { provide: Repo, useClass: ArchivingRepo }] })
export default class {}
";
    assert_unsure("anonymous-module", "", &[("src/worker.module.ts", worker)]);
}

#[test]
fn a_root_module_handed_to_a_project_function_leaves_the_graph_incomplete() {
    let main = "import { NestFactory } from '@nestjs/core';
import { SweepModule } from './app.js';
import { ArchivingRepo, Repo } from './repos.js';

function withProviders(module: unknown, providers: unknown[]) {
  return { module, providers };
}
const binding: Record<string, unknown> = {};
binding.provide = Repo;
binding.useClass = ArchivingRepo;
await NestFactory.createApplicationContext(withProviders(SweepModule, [binding]) as never);
";
    assert_unsure("root-helper", "", &[("src/main.ts", main)]);
}

#[test]
fn a_constant_token_of_unknown_value_is_not_a_token() {
    let app = r#"import { Inject, Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export const REPO = Symbol.for('orders.repo');
export const ORDERS_REPO = Symbol.for('orders.repo');

export class Sweeper {
  constructor(@Inject(REPO) private readonly repo: Repo) {}

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}

@Module({ providers: [{ provide: REPO, useClass: CancellingRepo }], exports: [REPO] })
export class FakeModule {}

@Module({ imports: [FakeModule], providers: [Sweeper, { provide: ORDERS_REPO, useClass: ArchivingRepo }] })
export class SweepModule {}
"#;
    let body = sweeper_run("symbol-for", app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_factory_that_is_a_static_member_leaves_the_graph_incomplete() {
    let app = format!(
        "{APP_HEAD}
import {{ PrismaClient }} from '@prisma/client';

export class Factories {{
  static make() {{
    return new Sweeper(new ArchivingRepo(new PrismaClient()));
  }}
}}

@Module({{ providers: [Sweeper, {{ provide: Repo, useClass: CancellingRepo }}, {{ provide: 'ARCHIVER', useFactory: Factories.make }}] }})
export class AppModule {{}}
"
    );
    let body = sweeper_run("static-factory", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn an_injection_decorator_applied_by_hand_leaves_the_graph_incomplete() {
    let app = r#"import { Inject, Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export function Archiving(): ClassDecorator {
  return (target) => {
    Inject('ARCH')(target, undefined as never, 0);
  };
}

@Archiving()
export class Sweeper {
  constructor(private readonly repo: Repo) {}

  @Cron('* * * * *')
  async run(id: string) {
    await this.repo.close(id);
  }
}

@Module({ providers: [Sweeper, { provide: Repo, useClass: CancellingRepo }, { provide: 'ARCH', useClass: ArchivingRepo }] })
export class AppModule {}
"#;
    let body = sweeper_run("inject-by-hand", app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn module_metadata_written_by_reflection_leaves_the_graph_incomplete() {
    let app = format!(
        "{APP_HEAD}
export function ExportsRepo(): ClassDecorator {{
  return (t) => Reflect.defineMetadata('exports', [Repo], t);
}}

@ExportsRepo()
@Module({{ providers: [{{ provide: Repo, useClass: ArchivingRepo }}] }})
export class ArchModule {{}}

@Module({{ providers: [{{ provide: Repo, useClass: CancellingRepo }}], exports: [Repo] }})
export class CancelModule {{}}

@Module({{ imports: [ArchModule, CancelModule], providers: [Sweeper] }})
export class SweepModule {{}}
"
    );
    let body = sweeper_run("reflect-exports", &app);
    assert!(only_havoc(&body), "{body:#}");
}

/// Round fifteen: `Sweeper` is written by `sweeper` (in place of the usual
/// one), in a module binding `Repo` to `CancellingRepo` and `'ARCHIVE'` to
/// `ArchivingRepo`; the real container injects `ArchivingRepo`.
fn sweeper_variant(name: &str, head: &str, sweeper: &str) {
    let app = format!(
        "import {{ Global, Inject, Injectable, Module, SetMetadata }} from '@nestjs/common';
import {{ Cron }} from '@nestjs/schedule';
import {{ ArchivingRepo, CancellingRepo, Repo }} from './repos.js';
{head}
{sweeper}

@Module({{ providers: [Sweeper, ArchivingRepo, {{ provide: Repo, useClass: CancellingRepo }}, {{ provide: 'ARCHIVE', useClass: ArchivingRepo }}] }})
export class AppModule {{}}
"
    );
    let body = sweeper_run(name, &app);
    assert!(only_havoc(&body), "{name}: {body:#}");
}

const RUN: &str =
    "  @Cron('* * * * *')\n  async run(id: string) {\n    await this.repo.close(id);\n  }\n";

#[test]
fn an_injected_field_the_code_reassigns_keeps_its_declared_type() {
    sweeper_variant(
        "reassigned",
        "",
        &format!(
            "export class Sweeper {{
  constructor(private repo: Repo, private readonly archiving: ArchivingRepo) {{}}

  onModuleInit() {{
    if (process.env.ARCHIVE) this.repo = this.archiving;
  }}

{RUN}}}"
        ),
    );
}

#[test]
fn a_metadata_writer_through_an_alias_leaves_the_graph_incomplete() {
    sweeper_variant(
        "set-metadata-alias",
        "const Meta = SetMetadata;",
        &format!(
            "@Injectable()
@Meta('self:paramtypes', [{{ index: 0, param: 'ARCHIVE' }}])
export class Sweeper {{
  constructor(private readonly repo: Repo) {{}}

{RUN}}}"
        ),
    );
}

#[test]
fn reflection_through_an_alias_leaves_the_graph_incomplete() {
    sweeper_variant(
        "reflect-alias",
        "const R = Reflect;",
        &format!(
            "export class Sweeper {{
  static {{
    R.defineMetadata('self:paramtypes', [{{ index: 0, param: 'ARCHIVE' }}], this);
  }}

  constructor(private readonly repo: Repo) {{}}

{RUN}}}"
        ),
    );
}

#[test]
fn reflection_through_a_computed_member_leaves_the_graph_incomplete() {
    sweeper_variant(
        "reflect-computed",
        "",
        &format!(
            "export class Sweeper {{
  static {{
    Reflect['defineMetadata']('self:paramtypes', [{{ index: 0, param: 'ARCHIVE' }}], this);
  }}

  constructor(private readonly repo: Repo) {{}}

{RUN}}}"
        ),
    );
}

#[test]
fn a_compiler_metadata_helper_leaves_the_graph_incomplete() {
    sweeper_variant(
        "tslib-metadata",
        "import { __metadata } from 'tslib';\nconst Archive: ClassDecorator = (t) => {\n  __metadata('design:paramtypes', [ArchivingRepo])(t);\n};",
        &format!(
            "@Injectable()
@Archive
export class Sweeper {{
  constructor(private readonly repo: Repo) {{}}

{RUN}}}"
        ),
    );
}

#[test]
fn a_class_decorator_of_the_project_makes_the_class_built() {
    sweeper_variant(
        "replacing-decorator",
        "function Archived<T extends new (...a: never[]) => object>(target: T): T {\n  return target;\n}",
        &format!(
            "@Archived
@Injectable()
export class Sweeper {{
  constructor(private readonly repo: Repo) {{}}

{RUN}}}"
        ),
    );
}

#[test]
fn a_global_decorator_through_an_alias_leaves_the_graph_incomplete() {
    let app = format!(
        "{APP_HEAD}
const Everywhere = Global;

@Everywhere()
@Module({{ providers: [{{ provide: Repo, useClass: ArchivingRepo }}], exports: [Repo] }})
export class ArchiveModule {{}}

@Global()
@Module({{ providers: [{{ provide: Repo, useClass: CancellingRepo }}], exports: [Repo] }})
export class CancelModule {{}}

@Module({{ providers: [Sweeper] }})
export class SweepModule {{}}
"
    );
    let body = sweeper_run("global-alias", &app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_field_the_code_builds_with_new_keeps_its_declared_type() {
    let app = r#"import { Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export class Closer {
  constructor(private readonly repo: Repo) {}

  close(id: string) {
    return this.repo.close(id);
  }
}

export class Sweeper {
  private readonly archiver: Closer;

  constructor(archiving: ArchivingRepo) {
    this.archiver = new Closer(archiving);
  }

  @Cron('* * * * *')
  async run(id: string) {
    await this.archiver.close(id);
  }
}

@Module({ providers: [Sweeper, Closer, ArchivingRepo, { provide: Repo, useClass: CancellingRepo }] })
export class AppModule {}
"#;
    let body = sweeper_run("new-built-field", app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn an_injection_a_parent_declares_is_inherited() {
    sweeper_variant(
        "inherited-inject",
        "export abstract class BaseSweeper {\n  constructor(@Inject('ARCHIVE') protected readonly archive: Repo) {}\n}",
        &format!(
            "export class Sweeper extends BaseSweeper {{
  constructor(private readonly repo: Repo, archive: ArchivingRepo) {{
    super(archive);
  }}

{RUN}}}"
        ),
    );
}

#[test]
fn a_property_injection_a_parent_declares_is_inherited() {
    sweeper_variant(
        "inherited-property",
        "export abstract class BaseSweeper {\n  @Inject('ARCHIVE') protected readonly repo!: Repo;\n}",
        &format!(
            "export class Sweeper extends BaseSweeper {{
  constructor(protected readonly repo: Repo) {{
    super();
  }}

{RUN}}}"
        ),
    );
}

#[test]
fn an_instance_the_code_builds_through_a_subclass_keeps_declared_types() {
    let app = r#"import { Module } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

export class OrderCloser {
  constructor(protected readonly repo: Repo) {}

  async close(id: string) {
    await this.repo.close(id);
  }
}

export class LoggingCloser extends OrderCloser {}

export class Sweeper {
  private readonly closer: OrderCloser;

  constructor(archiving: ArchivingRepo) {
    this.closer = new LoggingCloser(archiving);
  }

  @Cron('* * * * *')
  async run(id: string) {
    await this.closer.close(id);
  }
}

@Module({ providers: [Sweeper, OrderCloser, ArchivingRepo, { provide: Repo, useClass: CancellingRepo }] })
export class AppModule {}
"#;
    let body = sweeper_run("subclass-built", app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn a_string_token_a_package_module_may_bind_is_unknown() {
    let app = r#"import { Global, Inject, Module } from '@nestjs/common';
import { ClientsModule, Transport } from '@nestjs/microservices';
import { Cron } from '@nestjs/schedule';
import { CancellingRepo, Repo } from './repos.js';

export const ORDERS = 'ORDERS';

export class Sweeper {
  constructor(@Inject(ORDERS) private readonly orders: Repo) {}

  @Cron('* * * * *')
  async run(id: string) {
    await this.orders.close(id);
  }
}

@Global()
@Module({ providers: [{ provide: ORDERS, useClass: CancellingRepo }], exports: [ORDERS] })
export class LocalOrdersModule {}

@Module({ imports: [ClientsModule.register([{ name: ORDERS, transport: Transport.TCP }])], providers: [Sweeper] })
export class SweepModule {}
"#;
    let body = sweeper_run("package-string-token", app);
    assert!(only_havoc(&body), "{body:#}");
}

#[test]
fn table_controls_back_relation_exclusion_and_bulk_nested_writes() {
    let schema = r#"datasource db {
  provider = "postgresql"
}

enum OrderStatus {
  PENDING
  PAID
}

model Order {
  id     String      @id
  status OrderStatus @default(PENDING)
  lines  OrderLine[]
}

model OrderLine {
  id      String @id
  orderId String
  order   Order  @relation(fields: [orderId], references: [id])
}
"#;
    let ctrl = r#"import { Body, Controller, Post } from '@nestjs/common';
import { DataStore } from 'datastore';

@Controller('orders')
export class OrdersController {
  constructor(private readonly db: DataStore) {}

  @Post('nested')
  nested(@Body() body: { lines: any }) {
    return this.db.Order.insert({ values: { lines: { make: body.lines } } });
  }

  @Post('bulk')
  bulk(@Body() body: { patch: any }) {
    return this.db.OrderLine.changeAll({ filter: {}, values: body.patch });
  }
}
"#;
    let base_table = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/data-access/datastore.toml"),
    )
    .expect("datastore table");
    let tight_table = base_table
        .replace(
            "payloads = [{ key = \"make\" }]",
            "excludes_back_relation = true\npayloads = [{ key = \"make\", create_only = true }]",
        )
        .replace(
            "changeAll = { effect = \"update\" }",
            "changeAll = { effect = \"update\", nested_writes = false }",
        );

    let default_store: &'static TableAccess =
        Box::leak(Box::new(TableAccess::parse(&base_table).expect("default")));
    let tight_store: &'static TableAccess =
        Box::leak(Box::new(TableAccess::parse(&tight_table).expect("tight")));

    let dir = Dir::new(
        "table-nested-flags",
        &[
            ("prisma/schema.prisma", schema),
            ("src/orders.controller.ts", ctrl),
        ],
    );
    let allocator = Allocator::default();
    let mut project = Project::load(&allocator, dir.path()).expect("load");

    // Defaults fail closed: both `nested` and `bulk` emit havoc on Order.
    project.data = default_store;
    let def_ir = bodies(&project);
    let has_havoc = |ops: &Json| {
        ops.as_array()
            .is_some_and(|a| a.iter().any(|op| op["op"] == "havoc"))
    };
    assert!(
        has_havoc(&def_ir["OrdersController.nested"]),
        "default table without excludes_back_relation must fail closed: {def_ir:#}"
    );
    assert!(
        has_havoc(&def_ir["OrdersController.bulk"]),
        "default table without nested_writes = false must fail closed: {def_ir:#}"
    );

    // With table flags enabled, neither emits spurious havoc on Order.
    project.data = tight_store;
    let tight_ir = bodies(&project);
    assert!(
        !has_havoc(&tight_ir["OrdersController.nested"]),
        "table with excludes_back_relation must omit OrderLine.order: {tight_ir:#}"
    );
    assert!(
        !has_havoc(&tight_ir["OrdersController.bulk"]),
        "table with nested_writes = false must skip nested writes on bulk update: {tight_ir:#}"
    );
}

#[test]
fn configured_entry_decorator_resolves_nestjs_di_and_fails_closed_when_unregistered() {
    let lib = r#"export function WebhookHandler(_event?: string): MethodDecorator {
  return () => {};
}
"#;
    let app = r#"import { Inject, Injectable, Module } from '@nestjs/common';
import { WebhookHandler } from './webhook-lib.js';
import { ArchivingRepo, CancellingRepo, Repo } from './repos.js';

@Injectable()
export class OrderWebhookHandler {
  constructor(@Inject('REPO') private readonly repo: Repo) {}

  @WebhookHandler('order.cancelled')
  async onCancelled(id: string) {
    await this.repo.close(id);
  }
}

@Module({
  providers: [
    OrderWebhookHandler,
    { provide: 'REPO', useClass: CancellingRepo },
    { provide: 'OTHER', useClass: ArchivingRepo },
  ],
})
export class AppModule {}
"#;
    let config = "[entry_points]\ndecorators = [\"WebhookHandler\"]\n";
    let repos = repos_only();

    let dir = Dir::new(
        "custom-decorator-di",
        &[
            ("anabasis.toml", config),
            ("src/repos.ts", &repos),
            ("src/webhook-lib.ts", lib),
            ("src/app.ts", app),
        ],
    );
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir.path()).expect("load");
    let promises = crate::promises::read(&project).expect("promises");
    let (ir, _) = extract(&project, &promises).expect("extract");
    let proc = ir
        .processes
        .iter()
        .find(|p| p.id == "OrderWebhookHandler.onCancelled")
        .expect("configured decorator extracted");
    assert_eq!(
        proc.trigger,
        crate::ir::Trigger::Message {
            transport: Some("WebhookHandler".into()),
            channel: "order.cancelled".into(),
        }
    );
    assert!(
        !ir.uncovered.iter().any(|u| u.at.file == "src/app.ts"),
        "configured handler must not be uncovered: {:#?}",
        ir.uncovered
    );
    let body = serde_json::to_value(&proc.body).expect("json");
    assert_eq!(write_to(&body), Some("CANCELLED"), "{body:#}");

    // When the handler class is not registered in any @Module, DI cannot resolve
    // its abstract Repo token and must fail closed to havoc.
    let unregistered = app.replace("    OrderWebhookHandler,\n", "");
    let dir_unreg = Dir::new(
        "custom-decorator-di-unregistered",
        &[
            ("anabasis.toml", config),
            ("src/repos.ts", &repos),
            ("src/webhook-lib.ts", lib),
            ("src/app.ts", &unregistered),
        ],
    );
    let allocator = Allocator::default();
    let project = Project::load(&allocator, dir_unreg.path()).expect("load");
    let body = bodies(&project)["OrderWebhookHandler.onCancelled"].clone();
    assert!(only_havoc(&body), "{body:#}");
}
