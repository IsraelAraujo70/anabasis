import { Injectable } from '@nestjs/common';
import { PrismaClient } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';

@Injectable()
export class PrismaService extends PrismaClient {
  /** Set by whoever builds the client: what it holds is not known. */
  relayTarget?: { cancel(id: string): Promise<void> };

  /** Hands the order to a dependency of the client. */
  async relay(id: string): Promise<void> {
    await this.relayTarget?.cancel(id); // uncovered: any
  }

  /** `ReplicaClient` declares a `touch` too: which one a client runs is not known. */
  async touch(id: string): Promise<void> {
    await this.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } }); // uncovered: only
  }
}
