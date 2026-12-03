import { Body, Controller, Injectable, Param, Post } from '@nestjs/common';
import { scheduleLater } from 'external-queue';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class PaidCloser {
  constructor(private readonly prisma: PrismaService) {}

  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

function makeCloser(closer: PaidCloser, id: string) {
  return () => closer.close(id);
}

function nineCallbacks(n: number) {
  switch (n) {
    case 1: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: 'PAID' } });
    case 2: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: 'SHIPPED' } });
    case 3: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: 'CANCELLED' } });
    case 4: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: 'PENDING' } });
    case 5: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'PAID' } });
    case 6: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
    case 7: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'CANCELLED' } });
    case 8: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'CANCELLED' } });
    default: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: 'SHIPPED' }, data: { status: 'CANCELLED' } });
  }
}

@Controller('callbacks-havoc')
export class CallbacksHavocController {
  private storedHandler?: (id: string) => Promise<unknown>;

  constructor(
    private readonly prisma: PrismaService,
    private readonly paid: PaidCloser,
  ) {}

  /** Keeps `PaidCloser.close` visited so unreached-sites never masks silent drops. */
  @Post(':id/direct')
  direct(@Param('id') id: string) {
    return this.paid.close(id);
  }

  /** Callback coming from outside as an entry-point parameter. */
  @Post(':id/from-outside')
  fromOutside(@Param('id') id: string, cb: (jobId: string) => Promise<unknown>) {
    return cb(id); // uncovered: any
  }

  /** Returned closure capturing a service escapes to an external package. */
  @Post(':id/escapes-external')
  escapesExternal(@Param('id') id: string) {
    const cb = makeCloser(this.paid, id);
    return scheduleLater(cb); // uncovered: any
  }

  /** Mutated array of callbacks iterated with `for ... of`. */
  @Post(':id/mutated-array')
  async mutatedArray(@Param('id') id: string) {
    const handlers = [(j: string) => this.paid.close(j)];
    handlers.push((j: string) => this.paid.close(j)); // uncovered: any
    for (const h of handlers) {
      await h(id); // uncovered: any
    }
  }

  /** Options object whose callback method reads `this` escapes. */
  @Post(':id/opts-reads-this')
  optsReadsThis(@Param('id') id: string) {
    return this.runOpts(id, {
      target: this.paid,
      onRun(j: string) {
        return this.target.close(j);
      },
    });
  }

  /** Reassigned callback field on a class instance. */
  @Post(':id/stored-field')
  async storedField(@Param('id') id: string) {
    this.storedHandler = (j: string) => this.paid.close(j);
    await this.storedHandler(id); // uncovered: any
  }

  /** Unknown/escaped spread holding callbacks passed to a helper. */
  @Post(':id/escaped-spread')
  async escapedSpread(@Param('id') id: string) {
    const args: [string, (j: string) => Promise<unknown>] = [id, (j: string) => this.paid.close(j)];
    args.push((j: string) => this.paid.close(j)); // uncovered: any
    return this.runOne(...args);
  }

  /** More than 8 callbacks merged into a single argument exceeds budget. */
  @Post(':id/over-budget')
  overBudget(@Param('id') id: string, @Body() body: { n: number }) {
    return this.runDbCallback(id, nineCallbacks(body.n));
  }

  private runOpts(
    id: string,
    opts: { target: PaidCloser; onRun(j: string): Promise<unknown> },
  ) {
    return opts.onRun(id); // uncovered: any
  }

  private runOne(id: string, cb: (j: string) => Promise<unknown>) {
    return cb(id); // uncovered: any
  }

  private runDbCallback(id: string, cb: (db: PrismaService, j: string) => Promise<unknown>) {
    return cb(this.prisma, id); // uncovered: any
  }
}
