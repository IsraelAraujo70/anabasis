import { ConflictException, Inject, Injectable } from '@nestjs/common';
import type Redis from 'ioredis';
import { runTransaction } from '../common/transaction.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { CACHE_CLIENT } from './cache.module.js';

@Injectable()
export class OrdersService {
  // Out-of-model (H2): stashing a trusted external client in a Map and
  // monkey-patching its methods via Object.keys / Object.values is explicitly
  // outside the soundness contract for honest idiomatic TypeScript.
  private readonly stash = new Map<string, unknown>();

  constructor(
    private readonly prisma: PrismaService,
    @Inject(CACHE_CLIENT) private readonly cache: Redis,
  ) {}

  create(customerId: string, totalCents: number) {
    return this.prisma.order.create({ data: { customerId, totalCents } });
  }

  ship(id: string) {
    return runTransaction(this.prisma, async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PENDING) {
        throw new ConflictException(`order ${id} is ${order.status}`);
      }
      const updated = await tx.order.update({
        where: { id },
        data: { status: OrderStatus.SHIPPED },
      });
      await this.cache.get(`order:${id}`);
      return updated;
    });
  }

  cancel(id: string) {
    return runTransaction(this.prisma, async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Order" WHERE id = ${id} FOR UPDATE`;
      const order = await tx.order.findUniqueOrThrow({ where: { id } });
      if (order.status !== OrderStatus.PENDING) {
        throw new ConflictException(`order ${id} is ${order.status}`);
      }
      // Out-of-model (H2): reflection / dynamic-key access on a trusted
      // external client via Object.values / Map.
      this.stash.set('c', this.cache);
      for (const entry of Object.values(this.cache)) {
        void entry;
      }
      return tx.order.update({
        where: { id },
        data: { status: OrderStatus.CANCELLED },
      });
    });
  }
}
