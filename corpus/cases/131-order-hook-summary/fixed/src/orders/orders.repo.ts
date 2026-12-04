import { Injectable } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import type { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class OrdersRepo {
  constructor(private readonly prisma: PrismaService) {}

  create(total: number) {
    return this.prisma.order.create({ data: { total } });
  }

  find(tx: Prisma.TransactionClient, id: string) {
    return tx.order.findUniqueOrThrow({ where: { id } });
  }

  async lock(tx: Prisma.TransactionClient, id: string) {
    await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
  }

  setStatus(tx: Prisma.TransactionClient, id: string, status: OrderStatus) {
    return tx.order.update({ where: { id }, data: { status } });
  }
}
