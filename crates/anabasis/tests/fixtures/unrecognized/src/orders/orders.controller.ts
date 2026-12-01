import { archiveOrder } from '@acme/archiver';
import { Body, Controller, Inject, Param, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';
import type { OrdersRepo } from './orders.repo.js';

interface UpdateOrderBody {
  note?: string;
  status?: OrderStatus;
}

@Controller('orders')
export class OrdersController {
  constructor(
    private readonly prisma: PrismaService,
    @Inject('ORDERS_REPO') private readonly repo: OrdersRepo,
  ) {}

  /** `data` comes straight from the body: it may carry any status. */
  @Post(':id')
  update(@Param('id') id: string, @Body() body: UpdateOrderBody) {
    return this.prisma.order.update({ where: { id }, data: body }); // uncovered: any
  }

  /** The status is whatever the request says. */
  @Post(':id/status')
  setStatus(@Param('id') id: string, @Body() body: UpdateOrderBody) {
    return this.prisma.order.update({ where: { id }, data: { status: body.status } }); // uncovered: any
  }

  /** A spread after the status may override it. */
  @Post(':id/merge')
  merge(@Param('id') id: string, @Body() body: UpdateOrderBody) {
    return this.prisma.order.updateMany({ where: { id }, data: { status: OrderStatus.PAID, ...body } }); // uncovered: any
  }

  /** One of two statuses, picked at run time. */
  @Post(':id/toggle')
  toggle(@Param('id') id: string, @Body() body: { on: boolean }) {
    return this.prisma.order.update({ where: { id }, data: { status: body.on ? OrderStatus.PAID : OrderStatus.PENDING } }); // uncovered: any
  }

  /** The transaction client goes to a package the extractor cannot read. */
  @Post(':id/archive')
  archive(@Param('id') id: string) {
    return this.prisma.$transaction(async (tx) => {
      await archiveOrder(tx, id); // uncovered: any
    });
  }

  /** Writes fan out through a callback handed to a library. */
  @Post('pay')
  async payAll(@Body() ids: string[]) {
    await Promise.all(ids.map((id) => this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } }))); // uncovered: any
  }

  /** SQL built at run time. */
  @Post('import')
  import(@Body() body: { sql: string }) {
    return this.prisma.$executeRawUnsafe(body.sql); // uncovered: any
  }

  /** Raw SQL that inserts orders. */
  @Post('seed')
  seed() {
    return this.prisma.$executeRaw`INSERT INTO "Order" (id, status) VALUES (gen_random_uuid(), 'PAID')`; // uncovered: any
  }

  /** A catch that swallows the error around a write: taken before the write or after it (#99). */
  @Post(':id/retry')
  async retry(@Param('id') id: string) {
    try {
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PENDING } }); // expect: {"op": "write", "to": "PENDING"}
    } catch { // expect: {"op": "if", "cond": "opaque"}
      return { retried: false };
    }
    return { retried: true };
  }

  /** Loops other than `for ... of` are not modeled. */
  @Post('drain')
  async drain() {
    let next = await this.prisma.order.findFirst({ where: { status: OrderStatus.PAID } });
    while (next) { // uncovered: any
      await this.prisma.order.update({ where: { id: next.id }, data: { status: OrderStatus.SHIPPED } });
      next = await this.prisma.order.findFirst({ where: { status: OrderStatus.PAID } });
    }
  }

  /** Deleting rows is not modeled. */
  @Post(':id/delete')
  remove(@Param('id') id: string) {
    return this.prisma.order.delete({ where: { id } }); // uncovered: any
  }

  /** Many rows at once, from the body. */
  @Post('bulk')
  bulk(@Body() rows: { id: string }[]) {
    return this.prisma.order.createMany({ data: rows }); // uncovered: any
  }

  /** A nested write into orders through their customer. */
  @Post('customers/:id/cancel-all')
  cancelAll(@Param('id') id: string) {
    return this.prisma.customer.update({ // uncovered: any
      where: { id },
      data: { orders: { updateMany: { where: {}, data: { status: OrderStatus.CANCELLED } } } },
    });
  }

  /** The client, not the transaction client, inside a transaction. */
  @Post(':id/pay-outside')
  payOutside(@Param('id') id: string) {
    return this.prisma.$transaction(async () => {
      await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } }); // uncovered: any
    });
  }

  /** An injected interface: which implementation runs is up to the container. */
  @Post(':id/close')
  close(@Param('id') id: string) {
    return this.repo.close(id); // uncovered: any
  }

  /** A recursive helper that writes. */
  @Post(':id/escalate')
  escalate(@Param('id') id: string) {
    return this.bump(id, 3);
  }

  /** Queries through a client extension run without its hooks in the model. */
  @Post(':id/audited')
  audited(@Param('id') id: string) {
    const audited = this.prisma.$extends({}); // uncovered: only
    return audited.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  private async bump(id: string, times: number): Promise<void> {
    await this.prisma.order.update({ where: { id }, data: { status: OrderStatus.PAID } });
    if (times > 0) await this.bump(id, times - 1); // uncovered: any
  }
}
