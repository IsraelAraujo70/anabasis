import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

/** Moves an order on by writing the field it is called on. */
function retarget(this: { aimed: OrderStatus }) {
  this.aimed = OrderStatus.DELIVERED;
}

/** Code the extractor cannot read, which may change what it is handed. */
declare function advance(body: object): void;
declare class Mutator {
  constructor(body: object);
}

/** A body whose property is a getter: two reads may differ. */
export class PolledBody {
  raw!: OrderStatus;
  get polled(): OrderStatus {
    return this.raw;
  }
}

/**
 * An input narrowed by a `case` or a `===` (#123) is known only inside the
 * branch where the test holds. Each handler names its own input property:
 * a property written anywhere is never trusted, whichever object it is on.
 */
@Controller('narrowing')
export class NarrowingController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/wanted')
  async wanted(@Param('id') id: string, @Body() body: { wanted: OrderStatus }) {
    switch (body.wanted) {
      case OrderStatus.PAID:
        await this.prisma.order.update({ where: { id }, data: { status: body.wanted } }); // expect: {"op": "write", "to": "PAID"}
        break;
      default:
        await this.prisma.order.update({ where: { id }, data: { status: body.wanted } }); // uncovered: any
    }
    await this.prisma.order.update({ where: { id }, data: { status: body.wanted } }); // uncovered: any
  }

  @Post(':id/target')
  async target(@Param('id') id: string, @Body() body: { target: OrderStatus }) {
    if (body.target !== OrderStatus.SHIPPED) {
      await this.prisma.order.update({ where: { id }, data: { status: body.target } }); // uncovered: any
    } else {
      await this.prisma.order.update({ where: { id }, data: { status: body.target } }); // expect: {"op": "write", "to": "SHIPPED"}
    }
  }

  /** Loose equality is no narrowing. */
  @Post(':id/aim')
  async aim(@Param('id') id: string, @Body() body: { aim: OrderStatus }) {
    if (body.aim == OrderStatus.PAID) {
      await this.prisma.order.update({ where: { id }, data: { status: body.aim } }); // uncovered: any
    }
  }

  /** The branch changes the input it was narrowed on. */
  @Post(':id/goal')
  async goal(@Param('id') id: string, @Body() body: { goal: OrderStatus }) {
    if (body.goal === OrderStatus.PAID) {
      body.goal = OrderStatus.CANCELLED;
      await this.prisma.order.update({ where: { id }, data: { status: body.goal } }); // uncovered: any
    }
  }

  /** A copy with a default is narrowed; the input it came from is not. */
  @Post(':id/defaulted')
  async defaulted(@Param('id') id: string, @Body() body: { defaulted?: OrderStatus }) {
    const { defaulted = OrderStatus.PAID } = body;
    if (defaulted === OrderStatus.PAID) {
      await this.prisma.order.update({ where: { id }, data: { status: defaulted } }); // expect: {"op": "write", "to": "PAID"}
      await this.prisma.order.update({ where: { id }, data: { status: body.defaulted } }); // uncovered: any
    }
  }

  /** A row found by the input is not the input: it may be missing. */
  @Post(':ref/legacy')
  async legacy(@Param('ref') ref: string) {
    const found = await this.prisma.order.findUnique({ where: { id: ref } });
    if (ref === 'legacy') {
      if (found?.id === undefined) {
        await this.prisma.order.updateMany({ where: { status: OrderStatus.CANCELLED }, data: { status: OrderStatus.PENDING } }); // expect: {"op": "write", "to": "PENDING"}
      }
    }
  }

  /** A property written through `this` is not trusted. */
  @Post(':id/aimed')
  async aimed(@Param('id') id: string, @Body() body: { aimed: OrderStatus }) {
    if (body.aimed === OrderStatus.PAID) {
      retarget.call(body);
      await this.prisma.order.update({ where: { id }, data: { status: body.aimed } }); // uncovered: any
    }
  }

  /** A loop body runs again after code that may change the input. */
  @Post('staged')
  async staged(@Body() body: { ids: string[]; stage: OrderStatus }) {
    if (body.stage === OrderStatus.PAID) {
      for (const id of body.ids) {
        await this.prisma.order.update({ where: { id }, data: { status: body.stage } }); // uncovered: any
        advance(body);
      }
    }
  }

  /** A callback handed to a call runs before the write. */
  @Post(':id/via-closure')
  async viaClosure(@Param('id') id: string, @Body() body: { viaClosure: OrderStatus }) {
    if (body.viaClosure === OrderStatus.PAID) {
      [1].forEach(() => advance(body));
      await this.prisma.order.update({ where: { id }, data: { status: body.viaClosure } }); // uncovered: any
    }
  }

  /** A method of the input itself. */
  @Post(':id/via-method')
  async viaMethod(@Param('id') id: string, @Body() body: { viaMethod: OrderStatus; normalize(): void }) {
    if (body.viaMethod === OrderStatus.PAID) {
      body.normalize();
      await this.prisma.order.update({ where: { id }, data: { status: body.viaMethod } }); // uncovered: any
    }
  }

  /** The input handed on in a spread, and to a constructor. */
  @Post(':id/via-spread')
  async viaSpread(@Param('id') id: string, @Body() body: { viaSpread: OrderStatus }) {
    if (body.viaSpread === OrderStatus.PAID) {
      advance(...[body]);
      new Mutator(body);
      await this.prisma.order.update({ where: { id }, data: { status: body.viaSpread } }); // uncovered: any
    }
  }

  /** A loop the extractor does not model, before the write. */
  @Post(':id/via-loop')
  async viaLoop(@Param('id') id: string, @Body() body: { viaLoop: OrderStatus }) {
    if (body.viaLoop === OrderStatus.PAID) {
      for (let i = 0; i < 1; i++) {
        advance(body);
      }
      await this.prisma.order.update({ where: { id }, data: { status: body.viaLoop } }); // uncovered: any
    }
  }

  /** A property some getter defines is never narrowed, even in the first statement. */
  @Post(':id/polled')
  async polled(@Param('id') id: string, @Body() body: PolledBody) {
    if (body.polled === OrderStatus.PAID) {
      await this.prisma.order.update({ where: { id }, data: { status: body.polled } }); // uncovered: any
    }
  }

  /** In the first call's arguments, before anything runs, the input is narrowed. */
  @Post(':id/first-call')
  async firstCall(@Param('id') id: string, @Body() body: { firstCall: OrderStatus }) {
    switch (body.firstCall) {
      case OrderStatus.SHIPPED:
        await this.prisma.order.update({ where: { id }, data: { status: body.firstCall } }); // expect: {"op": "write", "to": "SHIPPED"}
        await this.prisma.order.update({ where: { id }, data: { status: body.firstCall } }); // uncovered: any
        break;
    }
  }
}
