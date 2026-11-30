import { Body, Controller, Param, Post } from '@nestjs/common';
import { Prisma } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';

/** Code the extractor follows only as far as "anything may happen". */
@Controller('dynamic')
export class DynamicController {
  constructor(private readonly prisma: PrismaService) {}

  /** The model is picked at run time. */
  @Post(':model/:id')
  touch(@Param('model') model: 'order', @Param('id') id: string) {
    return this.prisma[model].update({ where: { id }, data: { status: OrderStatus.PAID } }); // uncovered: any
  }

  /** The handler is picked by a key only known at run time. */
  @Post(':kind/:id/handle')
  handle(@Param('kind') kind: 'pay' | 'ship', @Param('id') id: string) {
    const handlers = {
      pay: (target: string) => this.prisma.order.update({ where: { id: target }, data: { status: OrderStatus.PAID } }),
      ship: (target: string) => this.prisma.order.update({ where: { id: target }, data: { status: OrderStatus.SHIPPED } }),
    };
    return handlers[kind](id); // uncovered: any
  }

  /** A SQL fragment spliced in: the statement is not the template's text. */
  @Post('raw')
  raw(@Body() body: { sql: string }) {
    return this.prisma.$executeRaw`${Prisma.raw(body.sql)}`; // uncovered: any
  }

  /** Two writes to the same order in no fixed order. */
  @Post(':id/race')
  async race(@Param('id') id: string) {
    await Promise.all([this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } }), this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } })]); // uncovered: any
  }
}
