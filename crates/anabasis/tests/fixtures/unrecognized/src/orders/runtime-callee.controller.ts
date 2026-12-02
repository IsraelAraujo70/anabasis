import { Body, Controller, Injectable, Param, Post } from '@nestjs/common';
import { pickCloser } from 'order-closers';
import { setPath } from 'object-paths';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';

/** Callees chosen at run time that are not one of a set the code names (#66). */

@Injectable()
export class PaidCloser {
  constructor(private readonly prisma: PrismaService) {}

  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.SHIPPED } }); // uncovered: only
  }
}

const shipping = {
  run(db: PrismaService, id: string) {
    return db.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.SHIPPED } });
  },
};

const cancelling = {
  run(db: PrismaService, id: string) {
    return db.order.updateMany({ where: { id, status: OrderStatus.PENDING }, data: { status: OrderStatus.CANCELLED } });
  },
};

/** Some code swaps an entry: the table is not what it says. */
const SWAPPED = { SHIP: shipping, CANCEL: cancelling };

export function swapForTests() {
  SWAPPED.SHIP = cancelling;
}

/** An entry handed to a package: it may change it. */
const HANDED = { SHIP: shipping, CANCEL: cancelling };
pickCloser(HANDED.SHIP); // uncovered: only

const steady = {
  run(db: PrismaService, id: string) {
    return db.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.SHIPPED } });
  },
};

/** The table only reads its entry, but another holder of it hands itself to a package. */
const STEADY = { HOLD: steady };
const holder = {
  inner: steady,
  run() {
    setPath(this, 'inner.run', null);
  },
};

export function rewire() {
  holder.run();
}

/** Module code that runs a write while it loads: a default in a destructuring of a literal (#66 review). */
const loadDb = new PrismaService();
function shipAtLoad(id: string) {
  return loadDb.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }); // uncovered: only
}
const { shippedAtLoad = shipAtLoad('a') } = {}; // uncovered: only

/** More targets than the budget follows. */
function nine(n: number) {
  switch (n) {
    case 1: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: OrderStatus.PAID } });
    case 2: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    case 3: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    case 4: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: OrderStatus.DELIVERED } });
    case 5: return (db: PrismaService, id: string) => db.order.update({ where: { id }, data: { status: OrderStatus.PENDING } });
    case 6: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: OrderStatus.PENDING }, data: { status: OrderStatus.PAID } });
    case 7: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: OrderStatus.PAID }, data: { status: OrderStatus.SHIPPED } });
    case 8: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: OrderStatus.SHIPPED }, data: { status: OrderStatus.DELIVERED } });
    default: return (db: PrismaService, id: string) => db.order.updateMany({ where: { id, status: OrderStatus.PENDING }, data: { status: OrderStatus.CANCELLED } });
  }
}

@Controller('runtime-callee')
export class RuntimeCalleeController {
  private readonly registry = new Map<string, PaidCloser>();

  constructor(
    private readonly prisma: PrismaService,
    private readonly paid: PaidCloser,
  ) {}

  /** The method is named by the request. */
  @Post(':id/by-name')
  byName(@Param('id') id: string, @Body() body: { method: 'close' }) {
    return this.paid[body.method](id); // uncovered: any
  }

  /** One side is a package's function, whose code is not here. */
  @Post(':id/package')
  package(@Param('id') id: string, @Body() body: { fast: boolean }) {
    const close = body.fast ? pickCloser : (db: PrismaService, target: string) => this.paid.close(target);
    return close(this.prisma, id); // uncovered: any
  }

  /** The left side of a fallback comes from a map filled at run time. */
  @Post(':id/registry')
  registered(@Param('id') id: string, @Body() body: { kind: string }) {
    return (this.registry.get(body.kind) ?? this.paid).close(id); // uncovered: any
  }

  @Post(':id/swapped')
  swapped(@Param('id') id: string, @Body() body: { kind: 'SHIP' | 'CANCEL' }) {
    return SWAPPED[body.kind].run(this.prisma, id); // uncovered: any
  }

  @Post(':id/handed')
  handed(@Param('id') id: string, @Body() body: { kind: 'SHIP' | 'CANCEL' }) {
    return HANDED[body.kind].run(this.prisma, id); // uncovered: any
  }

  @Post(':id/held')
  held(@Param('id') id: string, @Body() body: { kind: 'HOLD' }) {
    return STEADY[body.kind].run(this.prisma, id); // uncovered: any
  }

  @Post(':id/nine')
  ninth(@Param('id') id: string, @Body() body: { n: number }) {
    return nine(body.n)(this.prisma, id); // uncovered: any
  }
}
