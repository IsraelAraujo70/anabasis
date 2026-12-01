#!/usr/bin/env python3
"""Writes a large synthetic NestJS + Prisma project for the performance job (#92).

    python3 .github/scripts/synthetic-project.py OUT [--entities N] [--opaque K] [--steps M]

Every entity is a generic record with a lifecycle (draft, open, active, done,
cancelled) and an amount, a service with the usual writes on it (guarded
status changes, a read-then-write transaction, increments and decrements
bounded by the amount), a controller that exposes them, two user promises
and its terminal statuses in `anabasis.toml`. One entity in four cancels with
a plain read and an unguarded write, a planted stale transition, so the
report also carries violations and counterexamples, as a real project's
would. With --opaque K it also writes K routes that only call stored
procedures, M calls each: the extractor cannot follow them, so each is a
process of M havocs on every entity, the shape a large real project has
(hundreds of processes of havocs in every entity's model, #106). The output
depends on the arguments alone.
"""

import argparse
import os
import sys

NOUNS = [
    "Order", "Payment", "Booking", "Shipment", "Invoice", "Ticket", "Job",
    "Subscription", "Refund", "Transfer", "Reservation", "Voucher", "Claim",
    "Delivery", "Payout", "Return",
]


def names(n):
    out = []
    for i in range(n):
        noun = NOUNS[i % len(NOUNS)]
        round_ = i // len(NOUNS)
        out.append(noun if round_ == 0 else f"{noun}{round_ + 1}")
    return out


def lower(name):
    return name[0].lower() + name[1:]


def kebab(name):
    out = ""
    for c in name:
        if c.isupper() and out:
            out += "-"
        out += c.lower()
    return out


def schema(entities):
    out = [
        "generator client {",
        '  provider = "prisma-client"',
        '  output   = "../src/generated/prisma"',
        "}",
        "",
        "datasource db {",
        '  provider = "postgresql"',
        "}",
        "",
        "model Owner {",
        "  id String @id @default(uuid())",
    ]
    out += [f"  {lower(e)}s {e}[]" for e in entities]
    out.append("}")
    for e in entities:
        out += [
            "",
            f"enum {e}Status {{",
            "  DRAFT",
            "  OPEN",
            "  ACTIVE",
            "  DONE",
            "  CANCELLED",
            "}",
            "",
            f"model {e} {{",
            "  id        String   @id @default(uuid())",
            "  ownerId   String",
            "  owner     Owner    @relation(fields: [ownerId], references: [id])",
            "  amount    Int      @default(0)",
            f"  status    {e}Status @default(DRAFT)",
            "  createdAt DateTime @default(now())",
            "  updatedAt DateTime @updatedAt",
            "}",
        ]
    return "\n".join(out) + "\n"


def service(e, buggy):
    v = lower(e)
    s = f"{e}Status"
    if buggy:
        cancel = f"""  /** Planted bug: the status may change between the read and the write. */
  async cancel(id: string) {{
    const row = await this.prisma.{v}.findUniqueOrThrow({{ where: {{ id }} }});
    if (row.status !== {s}.DRAFT && row.status !== {s}.OPEN) {{
      throw new ConflictException(`{v} ${{id}} is ${{row.status}}`);
    }}
    return this.prisma.{v}.update({{ where: {{ id }}, data: {{ status: {s}.CANCELLED }} }});
  }}"""
    else:
        cancel = f"""  async cancel(id: string) {{
    const cancelled = await this.prisma.{v}.updateMany({{
      where: {{ id, status: {{ in: [{s}.DRAFT, {s}.OPEN] }} }},
      data: {{ status: {s}.CANCELLED }},
    }});
    if (cancelled.count === 0) {{
      throw new ConflictException('only a draft or open {v} can be cancelled');
    }}
    return cancelled;
  }}"""
    return f"""import {{ BadRequestException, ConflictException, Injectable }} from '@nestjs/common';
import {{ {s} }} from '../generated/prisma/enums.js';
import {{ PrismaService }} from '../prisma/prisma.service.js';

@Injectable()
export class {e}Service {{
  constructor(private readonly prisma: PrismaService) {{}}

  create(ownerId: string) {{
    return this.prisma.{v}.create({{ data: {{ ownerId }} }});
  }}

  async open(id: string) {{
    const opened = await this.prisma.{v}.updateMany({{
      where: {{ id, status: {s}.DRAFT }},
      data: {{ status: {s}.OPEN }},
    }});
    if (opened.count === 0) {{
      throw new ConflictException('the {v} is not a draft');
    }}
    return opened;
  }}

  activate(id: string) {{
    return this.prisma.$transaction(async (tx) => {{
      const row = await tx.{v}.findUniqueOrThrow({{ where: {{ id }} }});
      if (row.status !== {s}.OPEN) {{
        throw new ConflictException(`{v} ${{id}} is ${{row.status}}`);
      }}
      const activated = await tx.{v}.updateMany({{
        where: {{ id, status: {s}.OPEN }},
        data: {{ status: {s}.ACTIVE }},
      }});
      if (activated.count === 0) {{
        throw new ConflictException('the {v} changed');
      }}
      return activated;
    }});
  }}

  async add(id: string, amount: number) {{
    if (amount <= 0) {{
      throw new BadRequestException('add a positive amount');
    }}
    const added = await this.prisma.{v}.updateMany({{
      where: {{ id, status: {s}.ACTIVE }},
      data: {{ amount: {{ increment: amount }} }},
    }});
    if (added.count === 0) {{
      throw new ConflictException('the {v} is not active');
    }}
    return added;
  }}

  async take(id: string, amount: number) {{
    if (amount <= 0) {{
      throw new BadRequestException('take a positive amount');
    }}
    const taken = await this.prisma.{v}.updateMany({{
      where: {{ id, status: {s}.ACTIVE, amount: {{ gte: amount }} }},
      data: {{ amount: {{ decrement: amount }} }},
    }});
    if (taken.count === 0) {{
      throw new ConflictException('not enough left');
    }}
    return taken;
  }}

  finish(id: string) {{
    return this.prisma.$transaction(async (tx) => {{
      const row = await tx.{v}.findUniqueOrThrow({{ where: {{ id }} }});
      if (row.status !== {s}.ACTIVE) {{
        throw new ConflictException(`{v} ${{id}} is ${{row.status}}`);
      }}
      if (row.amount !== 0) {{
        throw new ConflictException(`take the ${{row.amount}} left first`);
      }}
      const done = await tx.{v}.updateMany({{
        where: {{ id, status: {s}.ACTIVE, amount: 0 }},
        data: {{ status: {s}.DONE }},
      }});
      if (done.count === 0) {{
        throw new ConflictException('the amount changed');
      }}
      return done;
    }});
  }}

{cancel}
}}
"""


def controller(e):
    v = lower(e)
    k = kebab(e)
    return f"""import {{ Body, Controller, Param, Post }} from '@nestjs/common';
import {{ {e}Service }} from './{k}.service.js';

interface CreateBody {{
  ownerId: string;
}}

interface AmountBody {{
  amount: number;
}}

@Controller('{k}s')
export class {e}Controller {{
  constructor(private readonly {v}s: {e}Service) {{}}

  @Post()
  create(@Body() body: CreateBody) {{
    return this.{v}s.create(body.ownerId);
  }}

  @Post(':id/open')
  open(@Param('id') id: string) {{
    return this.{v}s.open(id);
  }}

  @Post(':id/activate')
  activate(@Param('id') id: string) {{
    return this.{v}s.activate(id);
  }}

  @Post(':id/add')
  add(@Param('id') id: string, @Body() body: AmountBody) {{
    return this.{v}s.add(id, body.amount);
  }}

  @Post(':id/take')
  take(@Param('id') id: string, @Body() body: AmountBody) {{
    return this.{v}s.take(id, body.amount);
  }}

  @Post(':id/finish')
  finish(@Param('id') id: string) {{
    return this.{v}s.finish(id);
  }}

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {{
    return this.{v}s.cancel(id);
  }}
}}
"""


def module(e):
    k = kebab(e)
    return f"""import {{ Module }} from '@nestjs/common';
import {{ PrismaModule }} from '../prisma/prisma.module.js';
import {{ {e}Controller }} from './{k}.controller.js';
import {{ {e}Service }} from './{k}.service.js';

@Module({{
  imports: [PrismaModule],
  controllers: [{e}Controller],
  providers: [{e}Service],
}})
export class {e}Module {{}}
"""


PRISMA_SERVICE = """import { Injectable, type OnModuleDestroy } from '@nestjs/common';
import { PrismaPg } from '@prisma/adapter-pg';
import { PrismaClient } from '../generated/prisma/client.js';

@Injectable()
export class PrismaService extends PrismaClient implements OnModuleDestroy {
  constructor() {
    super({ adapter: new PrismaPg({ connectionString: process.env.DATABASE_URL }) });
  }

  async onModuleDestroy(): Promise<void> {
    await this.$disconnect();
  }
}
"""

PRISMA_MODULE = """import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Module({
  providers: [PrismaService],
  exports: [PrismaService],
})
export class PrismaModule {}
"""

MAIN = """import 'reflect-metadata';
import { NestFactory } from '@nestjs/core';
import { AppModule } from './app.module.js';

const app = await NestFactory.create(AppModule);
await app.listen(process.env.PORT ?? 3000);
"""


def app_module(entities, legacy):
    imports = [f"import {{ {e}Module }} from './{kebab(e)}/{kebab(e)}.module.js';" for e in entities]
    modules = [f"{e}Module" for e in entities]
    if legacy:
        imports.append("import { LegacyModule } from './legacy/legacy.module.js';")
        modules.append("LegacyModule")
    return (
        "import { Module } from '@nestjs/common';\n"
        + "\n".join(imports)
        + "\n\n@Module({\n  imports: [\n"
        + "".join(f"    {m},\n" for m in modules)
        + "  ],\n})\nexport class AppModule {}\n"
    )


def promises(entities):
    types = ", ".join(entities)
    statuses = ", ".join(f"{e}Status" for e in entities)
    out = [
        f"import type {{ {types} }} from './src/generated/prisma/client.js';",
        f"import {{ {statuses} }} from './src/generated/prisma/enums.js';",
        "import { promise } from './anabasis.js';",
        "",
    ]
    for i, e in enumerate(entities):
        k = kebab(e)
        out.append(f"promise<{e}>('{k}-amount-never-negative', (r) => r.amount >= 0);")
        out.append(
            f"promise<{e}>('{k}-done-is-empty', (r) => r.status !== {e}Status.DONE || r.amount === 0);"
        )
        if i % 8 == 0:
            out.append(
                f"promise<{e}>('{k}-one-active-per-owner', (a, b) => a.ownerId !== b.ownerId || a.status !== {e}Status.ACTIVE || b.status !== {e}Status.ACTIVE);"
            )
    return "\n".join(out) + "\n"


def config(entities):
    out = ["# Generated by .github/scripts/synthetic-project.py.", ""]
    for e in entities:
        out += [f"[entities.{e}]", 'terminal = ["DONE", "CANCELLED"]', ""]
    return "\n".join(out)


def opaque(k, m):
    """A controller of K routes, each calling M stored procedures by raw SQL."""
    routes = []
    for i in range(k):
        calls = "".join(
            f"    if (process.env.LEGACY_{i}_{j}) {{\n"
            f"      await this.prisma.$executeRaw`CALL legacy_batch_{i}_{j}()`;\n"
            f"    }}\n"
            f"    if (process.env.LEGACY_STRICT_{i}_{j}) {{\n"
            f"      throw new ConflictException('batch {i} stopped at step {j}');\n"
            f"    }}\n"
            for j in range(m)
        )
        routes.append(
            f"  @Post('batch-{i}')\n  async batch{i}() {{\n{calls}  }}\n"
        )
    return f"""import {{ ConflictException, Controller, Post }} from '@nestjs/common';
import {{ PrismaService }} from '../prisma/prisma.service.js';

@Controller('legacy')
export class LegacyController {{
  constructor(private readonly prisma: PrismaService) {{}}

{chr(10).join(routes)}}}
"""


LEGACY_MODULE = """import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { LegacyController } from './legacy.controller.js';

@Module({
  imports: [PrismaModule],
  controllers: [LegacyController],
})
export class LegacyModule {}
"""


PACKAGE = """{
  "name": "synthetic-project",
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


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("out")
    parser.add_argument("--entities", type=int, default=32)
    parser.add_argument("--opaque", type=int, default=0)
    parser.add_argument("--steps", type=int, default=1)
    args = parser.parse_args()
    if args.entities < 1:
        sys.exit("--entities must be at least 1")
    if args.opaque < 0 or args.steps < 1:
        sys.exit("--opaque must be at least 0 and --steps at least 1")
    if os.path.exists(args.out) and os.listdir(args.out):
        sys.exit(f"{args.out} is not empty")
    entities = names(args.entities)
    out = args.out
    write(f"{out}/package.json", PACKAGE)
    write(f"{out}/prisma/schema.prisma", schema(entities))
    write(f"{out}/anabasis.toml", config(entities))
    write(f"{out}/anabasis.promises.ts", promises(entities))
    write(f"{out}/src/main.ts", MAIN)
    write(f"{out}/src/app.module.ts", app_module(entities, args.opaque > 0))
    write(f"{out}/src/prisma/prisma.service.ts", PRISMA_SERVICE)
    write(f"{out}/src/prisma/prisma.module.ts", PRISMA_MODULE)
    for i, e in enumerate(entities):
        k = kebab(e)
        write(f"{out}/src/{k}/{k}.service.ts", service(e, buggy=i % 4 == 3))
        write(f"{out}/src/{k}/{k}.controller.ts", controller(e))
        write(f"{out}/src/{k}/{k}.module.ts", module(e))
    if args.opaque > 0:
        write(f"{out}/src/legacy/legacy.controller.ts", opaque(args.opaque, args.steps))
        write(f"{out}/src/legacy/legacy.module.ts", LEGACY_MODULE)
    processes = 7 * len(entities) + args.opaque
    print(f"wrote {len(entities)} entities, {processes} processes to {out}")


if __name__ == "__main__":
    main()
