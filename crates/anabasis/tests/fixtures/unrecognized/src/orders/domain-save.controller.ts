import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus, type Priority } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';

interface OrderView {
  id: string;
  status: OrderStatus;
  priority: Priority;
  customer: { id: string; name: string } | null;
}

function toView(row: OrderView): OrderView {
  return { id: row.id, status: row.status, priority: row.priority, customer: row.customer };
}

/** A domain object written back through a rest spread (#122). */
@Controller('domain-save')
export class DomainSaveController {
  constructor(private readonly prisma: PrismaService) {}

  private async load(id: string): Promise<OrderView> {
    return toView(await this.prisma.order.findUniqueOrThrow({ where: { id }, include: { customer: true } }));
  }

  /** The relation is taken out: the rest is scalar fields. */
  @Post(':id/scalars')
  async scalars(@Param('id') id: string) {
    const order = await this.load(id);
    const { id: _id, customer, ...rest } = { ...order, status: OrderStatus.SHIPPED };
    await this.prisma.order.update({ where: { id }, data: { ...rest } }); // expect: {"op": "write", "to": "SHIPPED"}
  }

  /** The relation stays in the spread: a nested write into Customer, and back into Order. */
  @Post(':id/relation-kept')
  async relationKept(@Param('id') id: string) {
    const order = await this.load(id);
    const { id: _id, ...rest } = { ...order, status: OrderStatus.SHIPPED };
    await this.prisma.order.update({ where: { id }, data: { ...rest } }); // uncovered: any
  }

  /**
   * A source the extractor cannot see into, without one relation of the
   * customer but with the other: a nested write into Tenant, and from there
   * through its customers into their orders.
   */
  @Post('customers/:id/opaque-kept')
  async opaqueKept(@Param('id') id: string, @Body() body: Record<string, unknown>) {
    const { orders, ...rest } = body;
    await this.prisma.customer.update({ where: { id }, data: { ...rest } }); // uncovered: any
  }

  /** The same source without the relation writes PAID and nothing related. */
  @Post(':id/opaque-scalars')
  async opaqueScalars(@Param('id') id: string, @Body() body: Record<string, unknown>) {
    const { customer, status, ...rest } = body;
    await this.prisma.order.update({ where: { id }, data: { ...rest, status: OrderStatus.PAID } }); // expect: {"op": "write", "to": "PAID"}
  }
}
