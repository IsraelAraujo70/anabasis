import { PrismaClient } from './generated/prisma/client.js';
import { OrderStatus } from './generated/prisma/enums.js';

/** A second subclass of the client, with a method of the same name as the first's. */
export class ReplicaClient extends PrismaClient {
  async touch(id: string): Promise<void> {
    await this.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: only
  }
}
