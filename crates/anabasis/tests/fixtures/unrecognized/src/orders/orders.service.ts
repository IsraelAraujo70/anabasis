import { Injectable } from '@nestjs/common';
import { OnEvent } from '@nestjs/event-emitter';
import type { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  setStatus(id: string, status: OrderStatus) {
    return this.prisma.order.update({ where: { id }, data: { status } }); // expect: {"op": "write", "to": "PAID"}
  }

  /** Not an entry point v1 reads, though a route reaches the same write. */
  @OnEvent('order.force_cancel')
  async onForceCancel(id: string) { // uncovered: only
    await this.setStatus(id, 'CANCELLED');
  }
}
