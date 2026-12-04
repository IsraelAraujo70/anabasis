import { Injectable } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import type { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

type Client = Prisma.TransactionClient;

export interface CreateOrderLineInput {
  sku: string;
  quantity: number;
}

@Injectable()
export class OrdersRepo {
  constructor(private readonly prisma: PrismaService) {}

  create(customerId: string, totalCents: number, lines: CreateOrderLineInput[]) {
    return this.prisma.order.create({
      data: {
        customerId,
        totalCents,
        lines: { create: lines },
      },
      include: { lines: true },
    });
  }

  appendLines(orderId: string, lines: CreateOrderLineInput[]) {
    return this.prisma.orderLine.createMany({
      data: lines.map((line) => ({ ...line, orderId })),
    });
  }

  findById(id: string, db: Client = this.prisma) {
    return db.order.findUniqueOrThrow({ where: { id }, include: { lines: true } });
  }

  setStatus(id: string, status: OrderStatus, note?: string, db: Client = this.prisma) {
    return db.order.update({ where: { id }, data: { status, note } });
  }
}
