import { ConflictException, Injectable } from '@nestjs/common';
import type { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { ORDER_PREDECESSORS } from './order-transitions.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  create(customerId: string, totalCents: number) {
    return this.prisma.order.create({ data: { customerId, totalCents } });
  }

  /**
   * Moves an order to `to` when the table allows it from the status it has
   * now. Webhooks and the customer both come through here.
   */
  async advance(id: string, to: OrderStatus) {
    const current = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (!ORDER_PREDECESSORS[to].includes(current.status)) {
      throw new ConflictException(`order ${id} is ${current.status}; it cannot become ${to}`);
    }
    const moved = await this.prisma.order.updateMany({
      where: { id, status: current.status },
      data: { status: to },
    });
    if (moved.count === 0) {
      throw new ConflictException(`order ${id} changed while it was being moved to ${to}`);
    }
    return { id, from: current.status, to };
  }
}
