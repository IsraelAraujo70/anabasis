import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';

@Injectable()
export class PrismaService extends PrismaClient {
  /** `ReplicaClient` declares a `touch` too: which one a client runs is not known. */
  async touch(id: string): Promise<void> {
    await this.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }); // uncovered: only
  }
}
