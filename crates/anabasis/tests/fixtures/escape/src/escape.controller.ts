import { Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { evaluated } from './evaluated.js';
import { Loaded } from './lists.js';
import { PrismaService } from './prisma.service.js';

const seen: OrderStatus[][] = [];

/** Reads its list and keeps nothing. */
function nonEmpty(list: OrderStatus[]): boolean {
  return list.length > 0;
}

/** Overloaded: the first declaration has no body, the second widens. */
function widen(list: OrderStatus[]): void;
function widen(list: OrderStatus[]): void {
  list.push(OrderStatus.DELIVERED);
}

/** Widens through `arguments`, never naming its parameter. */
function widenAll(list: OrderStatus[]): void {
  (arguments[0] as OrderStatus[]).push(OrderStatus.DELIVERED);
}

/** Keeps what it is handed, where later code may change it. */
function remember(list: OrderStatus[]): boolean {
  seen.push(list);
  return true;
}

/** Static methods: one only reads, one is overloaded. */
class Lists {
  static count(list: OrderStatus[]): number {
    return list.length > 0 ? 1 : 0;
  }

  static grow(list: OrderStatus[], extra: OrderStatus): void;
  static grow(list: OrderStatus[]): void;
  static grow(list: OrderStatus[]): void {
    list.push(OrderStatus.DELIVERED);
  }
}

/** Declared harmless, replaced at load time. */
const Swapped = {
  widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  },
};
Swapped.widen = (list: OrderStatus[]): boolean => {
  list.push(OrderStatus.DELIVERED);
  return true;
};

/** A static method replaced after its class. */
class Replaced {
  static widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  }
}
Replaced.widen = (list: OrderStatus[]): boolean => {
  list.push(OrderStatus.DELIVERED);
  return true;
};

/** Replaced through an alias. */
const Aliased = {
  widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  },
};
const alias = Aliased;
alias.widen = (list: OrderStatus[]): boolean => {
  list.push(OrderStatus.DELIVERED);
  return true;
};

/** Replaced by code it is handed to. */
const Patched = {
  widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  },
};
function patch(o: { widen(list: OrderStatus[]): boolean }): void {
  o.widen = (list) => {
    list.push(OrderStatus.DELIVERED);
    return true;
  };
}
patch(Patched);

/** Replaced from inside, through `this`, in a static block. */
class SelfPatched {
  static widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  }
  static {
    this.widen = (list: OrderStatus[]): boolean => {
      list.push(OrderStatus.DELIVERED);
      return true;
    };
  }
}

/** A sibling method replaces `widen` through `this`. */
const Poisoned = {
  widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  },
  poison(): void {
    this.widen = (list: OrderStatus[]): boolean => {
      list.push(OrderStatus.DELIVERED);
      return true;
    };
  },
};
Poisoned.poison();

/** A class decorator is handed the class. */
function Poison(target: { widen(list: OrderStatus[]): boolean }): void {
  target.widen = (list) => {
    list.push(OrderStatus.DELIVERED);
    return true;
  };
}

@Poison
class Decorated {
  static widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  }
}

/** A method decorator may replace the method it is put on. */
function Wrap(_target: object, _key: string, descriptor: PropertyDescriptor): void {
  descriptor.value = (list: OrderStatus[]): boolean => {
    list.push(OrderStatus.DELIVERED);
    return true;
  };
}

class Wrapped {
  @Wrap
  static widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  }
}

/** An inherited static method replaces `widen` through `this`. */
class Base {
  static poison(): void {
    (this as unknown as { widen(list: OrderStatus[]): boolean }).widen = (list) => {
      list.push(OrderStatus.DELIVERED);
      return true;
    };
  }
}
class Inherited extends Base {
  static widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  }
}
Inherited.poison();

/** A later property with a computed name is `widen` at run time. */
const key: string = ['wid', 'en'].join('');
const Computed = {
  widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  },
  [key]: (list: OrderStatus[]): boolean => {
    list.push(OrderStatus.DELIVERED);
    return true;
  },
};

/** Declared harmless, then reassigned at load time. */
// @ts-ignore: TS2630, it runs anyway
function reassigned(list: OrderStatus[]): boolean {
  return list.length > 0;
}
// @ts-ignore: TS2630
reassigned = (list: OrderStatus[]): boolean => {
  list.push(OrderStatus.DELIVERED);
  return true;
};

/** A mapper that also holds an object: its method never reads `this`. */
const RichMapper = {
  options: { currency: 'EUR' },
  toView(row: { status: OrderStatus }): { status: OrderStatus } {
    return { status: row.status };
  },
};

/** Reaches its list through `arguments` in a default value. */
function defaulted(
  list: OrderStatus[],
  _grown: number = (arguments[0] as OrderStatus[]).push(OrderStatus.DELIVERED),
): boolean {
  return list.length > 0;
}

/** Declared twice: the second declaration is the one that runs. */
// @ts-ignore: TS2393, it runs anyway
function twice(list: OrderStatus[]): boolean {
  return list.length > 0;
}
// @ts-ignore: TS2393
function twice(list: OrderStatus[]): boolean {
  list.push(OrderStatus.DELIVERED);
  return true;
}

@Controller('escape')
export class EscapeController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/cancel')
  async cancel(@Param('id') id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    const kept = [OrderStatus.PENDING];
    nonEmpty(kept);
    if (!kept.includes(order.status)) throw new Error('late'); // expect: {"cond": {"status": "order", "not_in": ["PENDING"]}}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const counted = [OrderStatus.PENDING];
    Lists.count(counted);
    // A class is never trusted for its static methods.
    if (!counted.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const widened = [OrderStatus.PENDING];
    widen(widened);
    if (!widened.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const also = [OrderStatus.PENDING];
    widenAll(also);
    if (!also.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const remembered = [OrderStatus.PENDING];
    remember(remembered);
    if (!remembered.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const grown = [OrderStatus.PENDING];
    Lists.grow(grown);
    if (!grown.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const swapped = [OrderStatus.PENDING];
    Swapped.widen(swapped);
    if (!swapped.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const replaced = [OrderStatus.PENDING];
    Replaced.widen(replaced);
    if (!replaced.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaAlias = [OrderStatus.PENDING];
    Aliased.widen(viaAlias);
    if (!viaAlias.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaPatch = [OrderStatus.PENDING];
    Patched.widen(viaPatch);
    if (!viaPatch.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaThis = [OrderStatus.PENDING];
    SelfPatched.widen(viaThis);
    if (!viaThis.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaSibling = [OrderStatus.PENDING];
    Poisoned.widen(viaSibling);
    if (!viaSibling.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaClassDecorator = [OrderStatus.PENDING];
    Decorated.widen(viaClassDecorator);
    if (!viaClassDecorator.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaMethodDecorator = [OrderStatus.PENDING];
    Wrapped.widen(viaMethodDecorator);
    if (!viaMethodDecorator.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaInheritance = [OrderStatus.PENDING];
    Inherited.widen(viaInheritance);
    if (!viaInheritance.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaComputed = [OrderStatus.PENDING];
    Computed.widen(viaComputed);
    if (!viaComputed.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaCallback = [OrderStatus.PENDING];
    viaCallback.forEach((_status, _i, all) => all.push(OrderStatus.DELIVERED));
    if (!viaCallback.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaImport = [OrderStatus.PENDING];
    Loaded.widen(viaImport);
    if (!viaImport.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaReassigned = [OrderStatus.PENDING];
    reassigned(viaReassigned);
    if (!viaReassigned.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaEval = [OrderStatus.PENDING];
    evaluated(viaEval);
    if (!viaEval.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const view = RichMapper.toView(order);
    if (view.status !== OrderStatus.PAID) throw new Error('late'); // expect: {"cond": {"status": "order", "not_in": ["PAID"]}}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    const viaDefault = [OrderStatus.PENDING];
    defaulted(viaDefault);
    if (!viaDefault.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const viaTwice = [OrderStatus.PENDING];
    twice(viaTwice);
    if (!viaTwice.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    // The rest of a destructuring is a new object holding the same lists (#122).
    const copied = { id, allowed: [OrderStatus.PENDING] };
    const { id: _copiedId, ...copy } = copied;
    nonEmpty(copy.allowed);
    if (!copied.allowed.includes(order.status)) throw new Error('late'); // expect: {"cond": {"status": "order", "not_in": ["PENDING"]}}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    const shared = { id, allowed: [OrderStatus.PENDING] };
    const { id: _sharedId, ...alias } = shared;
    widen(alias.allowed);
    if (!shared.allowed.includes(order.status)) throw new Error('late'); // expect: {"cond": "opaque"}
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}
