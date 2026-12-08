import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { OrderNoteModel } from './order-note.model.js';
import { OrderNotesRepository } from './order-notes.repository.js';

@Injectable()
export class OrdersService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly notes: OrderNotesRepository,
  ) {}

  async create(customerId: string, totalCents: number) {
    const order = await this.prisma.order.create({ data: { customerId, totalCents } });
    await this.notes.save(new OrderNoteModel({ orderId: order.id, message: 'created' }));
    return order;
  }

  async pay(id: string) {
    const { count } = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: { status: OrderStatus.PAID },
    });
    if (count === 0) {
      throw new ConflictException(`order ${id} is not pending`);
    }
  }

  async ship(id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException(`order ${id} is ${order.status}; only paid orders ship`);
    }
    return this.prisma.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
  }

  async cancel(id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.status !== OrderStatus.PENDING && order.status !== OrderStatus.PAID) {
      throw new ConflictException(`order ${id} is ${order.status}; it can no longer be cancelled`);
    }
    return this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }
}
