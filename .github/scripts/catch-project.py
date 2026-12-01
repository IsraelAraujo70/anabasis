#!/usr/bin/env python3
"""Writes a NestJS + Prisma project full of try/catch around database work (#111).

    python3 .github/scripts/catch-project.py OUT [--services N] [--methods M]
        [--throws K] [--depth D] [--tries T]

The shape real backends have: services whose methods wrap database calls in
`try { await ... } catch`, a catch that logs and marks the row failed, try
blocks nested D deep, T of them one after the other in a method, early
returns inside the `try`, and transactions through the client's own
`runTransaction` (a PrismaClient subclass with an after-commit queue) that
loop over items and queue a hook per item. Every `try` holds K database
calls, each a place an exception can leave it. The output depends on the
arguments alone.
"""

import argparse
import os
import sys

STATUSES = ["PENDING", "ACTIVE", "DONE", "FAILED", "CANCELLED"]


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def pad(lines, n):
    return [" " * n + line if line else line for line in lines]


def calls(k, tag):
    """K database calls, one of them followed by an early return."""
    out = []
    for i in range(k):
        if i % 3 == 0:
            out += [
                f"const row{tag}_{i} = await this.prisma.job.findUnique({{ where: {{ id }} }});",
                f"if (!row{tag}_{i}) return null;",
            ]
        elif i % 3 == 1:
            out.append(
                "await this.prisma.job.updateMany({ where: { id, status: JobStatus.PENDING }, "
                "data: { status: JobStatus.ACTIVE } });"
            )
        else:
            out.append(
                f"await this.prisma.ledger.create({{ data: {{ jobId: id, amount: {i} }} }});"
            )
    return out


def try_block(k, depth, tag):
    body = calls(k, tag)
    if depth > 1:
        half = len(body) // 2
        body = body[:half] + try_block(k, depth - 1, f"{tag}n") + body[half:]
    return (
        ["try {"]
        + pad(body, 2)
        + [
            "} catch (error) {",
            "  this.logger.error(`job ${id} failed`, error);",
            "  await this.prisma.job.updateMany({ where: { id, status: JobStatus.ACTIVE }, "
            "data: { status: JobStatus.FAILED } });",
            "}",
        ]
    )


def method(i, k, depth, tries):
    if i % 4 == 3:
        # A transaction through the client's own wrapper, looping over items
        # with a hook per item, inside a try.
        body = [
            "try {",
            "  await this.database.runTransaction(async () => {",
            "    for (const item of items) {",
            "      await this.db.ledger.create({ data: { jobId: id, amount: item.amount } });",
            "      await this.database.afterCommit(() => this.events.published(id, item.amount));",
            "    }",
            "    await this.db.job.updateMany({ where: { id, status: JobStatus.ACTIVE }, "
            "data: { status: JobStatus.DONE } });",
            "  });",
            "} catch (error) {",
            "  this.logger.error(`job ${id} failed`, error);",
            "  await this.prisma.job.updateMany({ where: { id, status: JobStatus.ACTIVE }, "
            "data: { status: JobStatus.FAILED } });",
            "}",
            "return id;",
        ]
        sig = f"async step{i}(id: string, items: Item[])"
    else:
        body = []
        for t in range(tries):
            body += try_block(k, depth, f"_{t}")
        body.append("return id;")
        sig = f"async step{i}(id: string)"
    return pad([f"{sig} {{"] + pad(body, 2) + ["}"], 2)


def service(s, methods, k, depth, tries):
    lines = [
        "import { Injectable, Logger } from '@nestjs/common';",
        "import { DatabaseService } from '../database/database.service.js';",
        "import { Db } from '../database/db.js';",
        "import { JobStatus } from '../generated/prisma/enums.js';",
        "import { EventsClient } from '../events/events.client.js';",
        "",
        "export interface Item {",
        "  amount: number;",
        "}",
        "",
        "@Injectable()",
        f"export class Jobs{s}Service {{",
        f"  private readonly logger = new Logger('Jobs{s}Service');",
        "",
        "  constructor(",
        "    private readonly prisma: DatabaseService,",
        "    private readonly database: DatabaseService,",
        "    private readonly db: Db,",
        "    private readonly events: EventsClient,",
        "  ) {}",
        "",
    ]
    for i in range(methods):
        lines += method(i, k, depth, tries) + [""]
    lines.append("}")
    return "\n".join(lines) + "\n"


def controller(s, methods):
    lines = [
        "import { Body, Controller, Param, Post } from '@nestjs/common';",
        f"import {{ type Item, Jobs{s}Service }} from './jobs{s}.service.js';",
        "",
        f"@Controller('jobs{s}')",
        f"export class Jobs{s}Controller {{",
        f"  constructor(private readonly jobs: Jobs{s}Service) {{}}",
        "",
    ]
    for i in range(methods):
        lines.append(f"  @Post(':id/step{i}')")
        if i % 4 == 3:
            lines.append(f"  step{i}(@Param('id') id: string, @Body() items: Item[]) {{")
            lines.append(f"    return this.jobs.step{i}(id, items);")
        else:
            lines.append(f"  step{i}(@Param('id') id: string) {{")
            lines.append(f"    return this.jobs.step{i}(id);")
        lines += ["  }", ""]
    lines.append("}")
    return "\n".join(lines) + "\n"


def module(s):
    return f"""import {{ Module }} from '@nestjs/common';
import {{ DatabaseModule }} from '../database/database.module.js';
import {{ EventsClient }} from '../events/events.client.js';
import {{ Jobs{s}Controller }} from './jobs{s}.controller.js';
import {{ Jobs{s}Service }} from './jobs{s}.service.js';

@Module({{
  imports: [DatabaseModule],
  controllers: [Jobs{s}Controller],
  providers: [Jobs{s}Service, EventsClient],
}})
export class Jobs{s}Module {{}}
"""


SCHEMA = (
    """generator client {
  provider = "prisma-client"
  output   = "../src/generated/prisma"
}

datasource db {
  provider = "postgresql"
}

enum JobStatus {
"""
    + "".join(f"  {s}\n" for s in STATUSES)
    + """}

model Job {
  id      String    @id @default(uuid())
  status  JobStatus @default(PENDING)
  ledger  Ledger[]
}

model Ledger {
  id     String @id @default(uuid())
  jobId  String
  job    Job    @relation(fields: [jobId], references: [id])
  amount Int
}
"""
)

CONTEXT = """import { AsyncLocalStorage } from 'node:async_hooks';
import type { Prisma } from '../generated/prisma/client.js';

export type AfterCommitHook = () => Promise<unknown>;

export interface TransactionContext {
  client: Prisma.TransactionClient;
  afterCommit: AfterCommitHook[];
}

export const transactionContext = new AsyncLocalStorage<TransactionContext>();
"""

DATABASE = """import { Injectable, type OnModuleDestroy } from '@nestjs/common';
import { PrismaPg } from '@prisma/adapter-pg';
import { PrismaClient } from '../generated/prisma/client.js';
import { type AfterCommitHook, transactionContext } from './transaction-context.js';

@Injectable()
export class DatabaseService extends PrismaClient implements OnModuleDestroy {
  constructor() {
    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });
  }

  async runTransaction<T>(work: () => Promise<T>): Promise<T> {
    if (transactionContext.getStore()) return work();
    const afterCommit: AfterCommitHook[] = [];
    const result = await this.$transaction((client) => transactionContext.run({ client, afterCommit }, work));
    for (const hook of afterCommit) await hook();
    return result;
  }

  async afterCommit(hook: AfterCommitHook): Promise<void> {
    const context = transactionContext.getStore();
    if (!context) return hook();
    context.afterCommit.push(hook);
  }

  async onModuleDestroy(): Promise<void> {
    await this.$disconnect();
  }
}
"""

DATABASE_MODULE = """import { Module } from '@nestjs/common';
import { DatabaseService } from './database.service.js';
import { ambientDb, Db } from './db.js';

@Module({
  providers: [DatabaseService, { provide: Db, useFactory: ambientDb, inject: [DatabaseService] }],
  exports: [DatabaseService, Db],
})
export class DatabaseModule {}
"""

AMBIENT_DB = """import { PrismaClient } from '../generated/prisma/client.js';
import type { DatabaseService } from './database.service.js';
import { transactionContext } from './transaction-context.js';

/** Sends each call to the transaction `runTransaction` opened, or to the plain client. */
export abstract class Db extends PrismaClient {}

export function ambientDb(database: DatabaseService): Db {
  return new Proxy(database, {
    get(target, key) {
      const client: object = transactionContext.getStore()?.client ?? target;
      const value: unknown = Reflect.get(client, key);
      return typeof value === 'function' ? value.bind(client) : value;
    },
  }) as unknown as Db;
}
"""

EVENTS = """import { Injectable } from '@nestjs/common';

@Injectable()
export class EventsClient {
  async published(jobId: string, amount: number): Promise<void> {
    await fetch(`https://events.example/jobs/${jobId}`, { method: 'POST', body: JSON.stringify({ amount }) });
  }
}
"""

MAIN = """import 'reflect-metadata';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';

const app = await NestFactory.create(AppModule);
await app.listen(process.env.PORT ?? 3000);
"""

PACKAGE = """{
  "name": "catch-project",
  "private": true,
  "type": "module",
  "dependencies": {
    "@nestjs/common": "12.6.3",
    "@nestjs/core": "12.6.3",
    "@prisma/adapter-pg": "7.10.1",
    "@prisma/client": "7.10.1",
    "reflect-metadata": "0.2.2"
  },
  "devDependencies": {
    "prisma": "7.10.1"
  }
}
"""

CONFIG = """# Generated by .github/scripts/catch-project.py.

[entities.Job]
terminal = ["DONE", "FAILED", "CANCELLED"]

[transactions]
wrappers = ["runTransaction"]
ambient = ["Db"]
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("out")
    parser.add_argument("--services", type=int, default=8)
    parser.add_argument("--methods", type=int, default=40)
    parser.add_argument("--throws", type=int, default=6)
    parser.add_argument("--depth", type=int, default=2)
    parser.add_argument("--tries", type=int, default=2)
    args = parser.parse_args()
    for name in ("services", "methods", "throws", "depth", "tries"):
        if getattr(args, name) < 1:
            sys.exit(f"--{name} must be at least 1")
    if os.path.exists(args.out) and os.listdir(args.out):
        sys.exit(f"{args.out} is not empty")
    out = args.out
    write(f"{out}/package.json", PACKAGE)
    write(f"{out}/prisma/schema.prisma", SCHEMA)
    write(f"{out}/anabasis.toml", CONFIG)
    write(f"{out}/src/main.ts", MAIN)
    write(f"{out}/src/database/transaction-context.ts", CONTEXT)
    write(f"{out}/src/database/database.service.ts", DATABASE)
    write(f"{out}/src/database/database.module.ts", DATABASE_MODULE)
    write(f"{out}/src/database/db.ts", AMBIENT_DB)
    write(f"{out}/src/events/events.client.ts", EVENTS)
    imports = []
    for s in range(args.services):
        write(f"{out}/src/jobs{s}/jobs{s}.service.ts",
              service(s, args.methods, args.throws, args.depth, args.tries))
        write(f"{out}/src/jobs{s}/jobs{s}.controller.ts", controller(s, args.methods))
        write(f"{out}/src/jobs{s}/jobs{s}.module.ts", module(s))
        imports.append(s)
    write(
        f"{out}/src/app.module.ts",
        "import { Module } from '@nestjs/common';\n"
        + "".join(f"import {{ Jobs{s}Module }} from './jobs{s}/jobs{s}.module.js';\n" for s in imports)
        + "\n@Module({\n  imports: ["
        + ", ".join(f"Jobs{s}Module" for s in imports)
        + "],\n})\nexport class AppModule {}\n",
    )
    print(f"wrote {args.services} services x {args.methods} methods to {out}")


if __name__ == "__main__":
    main()
