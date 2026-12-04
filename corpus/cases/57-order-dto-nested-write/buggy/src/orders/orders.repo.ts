import { Injectable } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import type { OrderItemDraft } from './order-item-draft.js';
import type { ConfirmOrderItemsDto, CreateOrderDto } from './orders.dto.js';

@Injectable()
export class OrdersRepo {
  constructor(private readonly prisma: PrismaService) {}

  create(dto: CreateOrderDto) {
    return this.prisma.order.create({
      data: {
        customerId: dto.customerId,
        totalCents: dto.totalCents,
        items: {
          create: dto.items.map((item) => ({ ...item }) as Prisma.OrderItemCreateWithoutOrderInput),
        },
      },
      include: { items: true },
    });
  }

  createQuick(customerId: string, totalCents: number, draft: OrderItemDraft) {
    return this.prisma.order.create({
      data: {
        customerId,
        totalCents,
        items: {
          create: { ...draft },
        },
      },
      include: { items: true },
    });
  }

  confirmWithItems(id: string, dto: ConfirmOrderItemsDto) {
    return this.prisma.order.update({
      where: { id, status: OrderStatus.PENDING },
      data: {
        status: OrderStatus.PAID,
        items: {
          update: dto.items.map((item) => ({
            where: { id: item.id },
            data: { ...item.patch } as Prisma.OrderItemUpdateWithoutOrderInput,
          })),
        },
      },
    });
  }

  ship(id: string) {
    return this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  cancel(id: string) {
    return this.prisma.order.updateMany({
      where: { id, status: { in: [OrderStatus.PENDING, OrderStatus.PAID] } },
      data: { status: OrderStatus.CANCELLED },
    });
  }

  createInventory(sku: string) {
    return this.prisma.inventory.create({
      data: { sku, available: 0 },
    });
  }

  restock(id: string) {
    return this.prisma.inventory.updateMany({
      where: { id },
      data: { available: { increment: 1 } },
    });
  }

  reserve(id: string) {
    return this.prisma.inventory.updateMany({
      where: { id, available: { gte: 1 } },
      data: { available: { decrement: 1 } },
    });
  }
}
