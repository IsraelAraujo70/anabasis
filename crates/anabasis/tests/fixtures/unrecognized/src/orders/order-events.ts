import { Injectable } from '@nestjs/common';
import { OnEvent } from '@nestjs/event-emitter';
import { PrismaService } from '../prisma.service.js';

/** An entry point v1 does not recognize: nothing reaches its write. */
@Injectable()
export class OrderEvents {
  constructor(private readonly prisma: PrismaService) {}

  @OnEvent('order.refunded')
  async onRefund(event: { orderId: string }) { // uncovered: only
    await this.prisma.order.update({ where: { id: event.orderId }, data: { status: 'CANCELLED' } }); // uncovered: only
  }
}
