import { Body, Controller, Injectable, Optional, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

/** Shapes the first review round found the IR stopping where JS goes on. */

@Injectable()
export class Blocker {
  block() {
    throw new Error('blocked');
  }

  check() {
    throw new Error('blocked');
  }
}

@Injectable()
export class Allow {
  check() {}
}

function allow() {}

function runGuard(guard = allow) {
  guard();
}

function block() {
  throw new Error('blocked');
}

function blockA() {
  throw new Error('A');
}

function blockB() {
  throw new Error('B');
}

function pickGuard(flags: string[], strict: boolean) {
  for (let i = 0; i < flags.length; i++) {
    if (flags[i] === 'bypass') return allow;
  }
  return strict ? blockA : blockB;
}

const blocking = {
  toString() {
    throw new Error('blocked');
  },
};

const plain = {};

const evil = {
  go(db: PrismaService, id: string) {
    return db.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  },
};

const safe = {
  go(db: PrismaService, id: string) {
    return db.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  },
};

const proto = { EXPORT: evil, go() {} };

const PROTO_TABLE: Record<string, { go(db: PrismaService, id: string): unknown }> = {
  __proto__: proto as never,
  EMAIL: safe,
};

@Controller('review')
export class ReviewController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly blocker: Blocker,
    private readonly allowing: Allow,
    @Optional() private readonly override?: Blocker,
  ) {}

  @Post(':id/chain')
  async chain(@Param('id') id: string, @Body() body: { on: boolean }) {
    const get = body.on ? () => this.blocker : undefined;
    get?.().block();
    await this.start(id); // reached
  }

  @Post(':id/default')
  async withDefault(@Param('id') id: string, @Body() body: { on: boolean }) {
    const guard = body.on ? block : undefined;
    runGuard(guard);
    await this.start(id); // reached
  }

  @Post(':id/nested')
  async nested(@Param('id') id: string, @Body() body: { on: boolean }) {
    const holder = {
      s: body.on
        ? {
            run: () => {
              throw new Error('a');
            },
          }
        : {
            run: () => {
              throw new Error('b');
            },
          },
    };
    const alias = holder.s;
    alias.run = () => {};
    const fn = holder.s.run;
    fn();
    await this.start(id); // reached
  }

  @Post(':id/loop')
  async loop(@Param('id') id: string, @Body() body: { flags: string[]; strict: boolean }) {
    const guard = pickGuard(body.flags, body.strict);
    guard();
    await this.start(id); // reached
  }

  @Post(':id/proto-method')
  async protoMethod(@Param('id') id: string, @Body() body: { on: boolean }) {
    const obj = body.on ? blocking : plain;
    const fn =
      obj.toString ??
      (() => {
        throw new Error('no toString');
      });
    fn();
    await this.start(id); // reached
  }

  @Post(':id/proto-table')
  protoTable(@Param('id') id: string, @Body() body: { kind: string }) {
    return PROTO_TABLE[body.kind].go(this.prisma, id); // reached by evil.go
  }

  @Post(':id/optional')
  async optional(@Param('id') id: string) {
    (this.override || this.allowing).check();
    await this.start(id); // reached
  }

  private start(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  }
}
