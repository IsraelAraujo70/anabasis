#!/usr/bin/env python3
"""Writes a NestJS + Prisma project of queue consumers whose try blocks nest across calls (#115).

    python3 .github/scripts/consumer-project.py OUT [--consumers N] [--throws K]
        [--runner-tries R] [--scorer-tries S]

The shape real backends have: a generic consumer base class whose `consume`
holds an outer `try` around a read with an early return and an inner `try`
that either claims the event in a transaction through the client's own
`runTransaction` (returning early from the callback when the claim finds a
duplicate) or runs without one. Both call `process`, abstract in the base and
overridden in each subclass, which calls a large check runner: R `try`
blocks of K database calls with early returns, the middle ones calling a
scorer service that has S more `try` blocks of its own. The inner catch
defers or retries the event; both publish to a broker inside a
`try`/`catch` that returns from the catch, through a publisher whose
`publish` has a `try`/`finally`, and on failure dead-letter it, which has the
same `try`/`catch`. So a callee's `try` sits inside the caller's inner and
outer `try`, and catch bodies inline calls holding `try`/`catch`/`finally`
and `return`. The output depends on the arguments alone.
"""

import argparse
import os
import sys


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def pad(lines, n):
    return [" " * n + line if line else line for line in lines]


def calls(k, tag):
    """K database calls on the job, every third one a read and an early return."""
    out = []
    for i in range(k):
        if i % 3 == 0:
            out += [
                f"const row{tag}_{i} = await this.db.job.findUnique({{ where: {{ id: jobId }} }});",
                f"if (!row{tag}_{i} || row{tag}_{i}.status === JobStatus.CANCELLED) return;",
            ]
        elif i % 3 == 1:
            out.append(
                "await this.db.job.updateMany({ where: { id: jobId, status: JobStatus.PENDING }, "
                "data: { status: JobStatus.RUNNING } });"
            )
        else:
            out.append(f"await this.db.result.create({{ data: {{ jobId, score: {i} }} }});")
    return out


def guarded(body, what):
    return (
        ["try {"]
        + pad(body, 2)
        + [
            "} catch (error) {",
            f"  this.logger.warn(`{what} failed for ${{jobId}}: ${{String(error)}}`);",
            "  await this.db.job.updateMany({ where: { id: jobId, status: JobStatus.RUNNING }, "
            "data: { status: JobStatus.FAILED } });",
            "}",
        ]
    )


def runner(c, k, tries, scorer_tries):
    body = [
        "const job = await this.db.job.findUnique({ where: { id: jobId } });",
        "if (!job) return;",
    ]
    for t in range(tries):
        inner = calls(k, f"_{t}")
        if 0 < t < tries - 1 or tries == 1:
            half = len(inner) // 2
            inner = inner[:half] + [f"await this.scorer.score{t}(jobId);"] + inner[half:]
        body += guarded(inner, f"check {t}")
    body.append(
        "await this.db.job.updateMany({ where: { id: jobId, status: JobStatus.RUNNING }, "
        "data: { status: JobStatus.DONE } });"
    )
    methods = []
    for t in range(tries):
        if 0 < t < tries - 1 or tries == 1:
            sbody = []
            for s in range(scorer_tries):
                sbody += guarded(calls(k, f"_{t}s{s}"), f"score {t}.{s}")
            methods += pad([f"async score{t}(jobId: string): Promise<void> {{"] + pad(sbody, 2) + ["}", ""], 2)
    scorer = "\n".join(
        [
            "import { Injectable, Logger } from '@nestjs/common';",
            "import { Db } from '../database/db.js';",
            "import { JobStatus } from '../generated/prisma/enums.js';",
            "",
            "@Injectable()",
            f"export class Scorer{c} {{",
            f"  private readonly logger = new Logger('Scorer{c}');",
            "",
            "  constructor(private readonly db: Db) {}",
            "",
            *methods,
            "}",
        ]
    ) + "\n"
    run = "\n".join(
        [
            "import { Injectable, Logger } from '@nestjs/common';",
            "import { Db } from '../database/db.js';",
            "import { JobStatus } from '../generated/prisma/enums.js';",
            f"import {{ Scorer{c} }} from './scorer{c}.js';",
            "",
            "@Injectable()",
            f"export class CheckRunner{c} {{",
            f"  private readonly logger = new Logger('CheckRunner{c}');",
            "",
            "  constructor(",
            "    private readonly db: Db,",
            f"    private readonly scorer: Scorer{c},",
            "  ) {}",
            "",
            *pad(["async run(jobId: string): Promise<void> {"] + pad(body, 2) + ["}"], 2),
            "}",
        ]
    ) + "\n"
    return run, scorer


def consumer(c):
    return f"""import {{ Controller }} from '@nestjs/common';
import {{ EventPattern, Payload }} from '@nestjs/microservices';
import {{ DatabaseService }} from '../database/database.service.js';
import {{ Db }} from '../database/db.js';
import {{ type JobEvent, QueueConsumer }} from '../messaging/queue.consumer.js';
import {{ Publisher }} from '../messaging/publisher.js';
import {{ CheckRunner{c} }} from './check-runner{c}.js';

@Controller()
export class Checks{c}Consumer extends QueueConsumer {{
  constructor(
    prisma: DatabaseService,
    database: DatabaseService,
    db: Db,
    publisher: Publisher,
    private readonly runner: CheckRunner{c},
  ) {{
    super(prisma, database, db, publisher);
  }}

  @EventPattern('checks{c}.requested')
  async onRequested(@Payload() event: JobEvent): Promise<void> {{
    await this.consume(event);
  }}

  protected async process(event: JobEvent): Promise<void> {{
    await this.runner.run(event.jobId);
  }}
}}
"""


def module(c):
    return f"""import {{ Module }} from '@nestjs/common';
import {{ DatabaseModule }} from '../database/database.module.js';
import {{ Publisher }} from '../messaging/publisher.js';
import {{ CheckRunner{c} }} from './check-runner{c}.js';
import {{ Checks{c}Consumer }} from './checks{c}.consumer.js';
import {{ Scorer{c} }} from './scorer{c}.js';

@Module({{
  imports: [DatabaseModule],
  controllers: [Checks{c}Consumer],
  providers: [CheckRunner{c}, Scorer{c}, Publisher],
}})
export class Checks{c}Module {{}}
"""


BASE = """import { Logger } from '@nestjs/common';
import type { DatabaseService } from '../database/database.service.js';
import type { Db } from '../database/db.js';
import { EventStatus } from '../generated/prisma/enums.js';
import type { Publisher } from './publisher.js';

export interface JobEvent {
  id: string;
  jobId: string;
  attempt: number;
}

/** Thrown by a handler that wants the event again later. */
export class DeferError extends Error {}

/**
 * What every queue consumer shares: the event is claimed once (in a
 * transaction when the consumer wants exactly-once processing), handed to
 * `process`, and on failure deferred, retried or dead-lettered.
 */
export abstract class QueueConsumer {
  protected readonly logger = new Logger(this.constructor.name);
  protected readonly exactlyOnce: boolean = true;

  constructor(
    protected readonly prisma: DatabaseService,
    protected readonly database: DatabaseService,
    protected readonly db: Db,
    protected readonly publisher: Publisher,
  ) {}

  protected abstract process(event: JobEvent): Promise<void>;

  protected async consume(event: JobEvent): Promise<void> {
    try {
      const seen = await this.prisma.event.findUnique({ where: { id: event.id } });
      if (seen?.status === EventStatus.PROCESSED) return;
      try {
        if (this.exactlyOnce) {
          await this.database.runTransaction(async () => {
            const claim = await this.db.event.createMany({
              data: [{ id: event.id, status: EventStatus.CLAIMED }],
              skipDuplicates: true,
            });
            if (claim.count === 0) return;
            await this.process(event);
            await this.db.event.update({ where: { id: event.id }, data: { status: EventStatus.PROCESSED } });
          });
        } else {
          await this.process(event);
          await this.prisma.event.update({ where: { id: event.id }, data: { status: EventStatus.PROCESSED } });
          await this.prisma.eventLog.create({ data: { eventId: event.id, note: 'processed' } });
        }
      } catch (error) {
        if (error instanceof DeferError) {
          await this.handleDeferral(event, error);
          return;
        }
        this.logger.warn(`event ${event.id} failed: ${String(error)}`);
        await this.handleRetry(event, error);
      }
    } catch (error) {
      this.logger.error(`event ${event.id} lost: ${String(error)}`);
    }
  }

  protected async handleDeferral(event: JobEvent, error: unknown): Promise<void> {
    await this.prisma.event.update({ where: { id: event.id }, data: { status: EventStatus.DEFERRED } });
    try {
      await this.publisher.publish('deferred', event);
    } catch (publishError) {
      this.logger.error(`defer of ${event.id} failed: ${String(publishError)} after ${String(error)}`);
      await this.handleDlq(event, publishError);
      return;
    }
    await this.prisma.eventLog.create({ data: { eventId: event.id, note: 'deferred' } });
  }

  protected async handleRetry(event: JobEvent, error: unknown): Promise<void> {
    if (event.attempt >= 5) {
      await this.handleDlq(event, error);
      return;
    }
    await this.prisma.event.update({ where: { id: event.id }, data: { status: EventStatus.RETRYING } });
    try {
      await this.publisher.publish('retry', { ...event, attempt: event.attempt + 1 });
    } catch (publishError) {
      this.logger.error(`retry of ${event.id} failed: ${String(publishError)}`);
      await this.handleDlq(event, publishError);
      return;
    }
    await this.prisma.eventLog.create({ data: { eventId: event.id, note: 'retrying' } });
  }

  protected async handleDlq(event: JobEvent, error: unknown): Promise<void> {
    try {
      await this.publisher.publish('dead-letter', event);
    } catch (publishError) {
      this.logger.error(`dead-letter of ${event.id} failed: ${String(publishError)} after ${String(error)}`);
      await this.prisma.event.update({ where: { id: event.id }, data: { status: EventStatus.FAILED } });
      return;
    }
    await this.prisma.event.update({ where: { id: event.id }, data: { status: EventStatus.DEAD } });
  }
}
"""

PUBLISHER = """import { Injectable } from '@nestjs/common';

@Injectable()
export class Publisher {
  private inflight = 0;

  async publish(topic: string, payload: unknown): Promise<void> {
    this.inflight += 1;
    try {
      await fetch(`https://broker.example/topics/${topic}`, { method: 'POST', body: JSON.stringify(payload) });
    } finally {
      this.inflight -= 1;
    }
  }
}
"""

SCHEMA = """generator client {
  provider = "prisma-client"
  output   = "../src/generated/prisma"
}

datasource db {
  provider = "postgresql"
}

enum JobStatus {
  PENDING
  RUNNING
  DONE
  FAILED
  CANCELLED
}

enum EventStatus {
  CLAIMED
  PROCESSED
  DEFERRED
  RETRYING
  DEAD
  FAILED
}

model Job {
  id      String    @id @default(uuid())
  status  JobStatus @default(PENDING)
  results Result[]
}

model Result {
  id    String @id @default(uuid())
  jobId String
  job   Job    @relation(fields: [jobId], references: [id])
  score Int
}

model Event {
  id     String      @id
  status EventStatus @default(CLAIMED)
  logs   EventLog[]
}

model EventLog {
  id      String @id @default(uuid())
  eventId String
  event   Event  @relation(fields: [eventId], references: [id])
  note    String
}
"""

CONTEXT = """import { AsyncLocalStorage } from 'node:async_hooks';
import type { Prisma } from '../generated/prisma/client.js';

export const transactionContext = new AsyncLocalStorage<Prisma.TransactionClient>();
"""

DATABASE = """import { Injectable, type OnModuleDestroy } from '@nestjs/common';
import { PrismaPg } from '@prisma/adapter-pg';
import { PrismaClient } from '../generated/prisma/client.js';
import { transactionContext } from './transaction-context.js';

@Injectable()
export class DatabaseService extends PrismaClient implements OnModuleDestroy {
  constructor() {
    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });
  }

  async runTransaction<T>(work: () => Promise<T>): Promise<T> {
    if (transactionContext.getStore()) return work();
    return this.$transaction((client) => transactionContext.run(client, work));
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
      const client: object = transactionContext.getStore() ?? target;
      const value: unknown = Reflect.get(client, key);
      return typeof value === 'function' ? value.bind(client) : value;
    },
  }) as unknown as Db;
}
"""

MAIN = """import 'reflect-metadata';
import { NestFactory } from '@nestjs/core';
import { type MicroserviceOptions, Transport } from '@nestjs/microservices';
import { AppModule } from './app.module.js';

const app = await NestFactory.create(AppModule);
app.connectMicroservice<MicroserviceOptions>({
  transport: Transport.KAFKA,
  options: {
    client: { brokers: [process.env.KAFKA_BROKER ?? 'localhost:9092'] },
    consumer: { groupId: 'checks' },
  },
});
await app.startAllMicroservices();
await app.listen(process.env.PORT ?? 3000);
"""

PACKAGE = """{
  "name": "consumer-project",
  "private": true,
  "type": "module",
  "dependencies": {
    "@nestjs/common": "12.6.3",
    "@nestjs/core": "12.6.3",
    "@nestjs/microservices": "12.6.3",
    "@prisma/adapter-pg": "7.10.1",
    "@prisma/client": "7.10.1",
    "reflect-metadata": "0.2.2"
  },
  "devDependencies": {
    "prisma": "7.10.1"
  }
}
"""

CONFIG = """# Generated by .github/scripts/consumer-project.py.

[entities.Job]
terminal = ["DONE", "FAILED", "CANCELLED"]

[entities.Event]
terminal = ["PROCESSED", "DEAD", "FAILED"]

[transactions]
wrappers = ["runTransaction"]
ambient = ["Db"]
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("out")
    parser.add_argument("--consumers", type=int, default=4)
    parser.add_argument("--throws", type=int, default=6)
    parser.add_argument("--runner-tries", type=int, default=3)
    parser.add_argument("--scorer-tries", type=int, default=3)
    args = parser.parse_args()
    for name in ("consumers", "throws", "runner_tries", "scorer_tries"):
        if getattr(args, name) < 1:
            sys.exit(f"--{name.replace('_', '-')} must be at least 1")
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
    write(f"{out}/src/messaging/queue.consumer.ts", BASE)
    write(f"{out}/src/messaging/publisher.ts", PUBLISHER)
    for c in range(args.consumers):
        run, scorer = runner(c, args.throws, args.runner_tries, args.scorer_tries)
        write(f"{out}/src/checks{c}/check-runner{c}.ts", run)
        write(f"{out}/src/checks{c}/scorer{c}.ts", scorer)
        write(f"{out}/src/checks{c}/checks{c}.consumer.ts", consumer(c))
        write(f"{out}/src/checks{c}/checks{c}.module.ts", module(c))
    write(
        f"{out}/src/app.module.ts",
        "import { Module } from '@nestjs/common';\n"
        + "".join(
            f"import {{ Checks{c}Module }} from './checks{c}/checks{c}.module.js';\n"
            for c in range(args.consumers)
        )
        + "\n@Module({\n  imports: ["
        + ", ".join(f"Checks{c}Module" for c in range(args.consumers))
        + "],\n})\nexport class AppModule {}\n",
    )
    print(f"wrote {args.consumers} consumers to {out}")


if __name__ == "__main__":
    main()
