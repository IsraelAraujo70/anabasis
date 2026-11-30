import { Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma.service.js';

export interface OrdersRepo {
  close(id: string): Promise<void>;
}

@Injectable()
export class PrismaOrdersRepo implements OrdersRepo {
  constructor(private readonly prisma: PrismaService) {}

  async close(id: string): Promise<void> {
    await this.prisma.order.update({ where: { id }, data: { status: 'CANCELLED' } });
  }
}
