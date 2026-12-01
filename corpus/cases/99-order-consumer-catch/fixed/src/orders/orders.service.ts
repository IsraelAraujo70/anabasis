import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { isRecordNotFound } from '../prisma/prisma-errors.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  place(total: number) {
    return this.prisma.order.create({ data: { total } });
  }

  pay(id: string) {
    return this.move(id, [OrderStatus.PENDING], OrderStatus.PAID);
  }

  /** Takes an order off hold so the shipping consumer can try it again. */
  release(id: string) {
    return this.move(id, [OrderStatus.ON_HOLD], OrderStatus.PAID);
  }

  cancel(id: string) {
    return this.move(id, [OrderStatus.PENDING, OrderStatus.PAID, OrderStatus.ON_HOLD], OrderStatus.CANCELLED);
  }

  private async move(id: string, from: OrderStatus[], to: OrderStatus) {
    try {
      return await this.prisma.order.update({ where: { id, status: { in: from } }, data: { status: to } });
    } catch (error) {
      if (isRecordNotFound(error)) {
        throw new ConflictException(`order ${id} is not ${from.join(' or ')}`);
      }
      throw error;
    }
  }
}
