import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { isValidDocumentInput, normalizeDocument } from '../common/document.util.js';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

function attachContext(holder: Record<string, unknown>, key: string, db: PrismaService) {
  holder[key] = db;
}

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  async create(customerDocument: string) {
    const scratch: Record<string, unknown> = {};
    attachContext(scratch, 'db', this.prisma);

    if (!isValidDocumentInput(customerDocument)) {
      throw new BadRequestException('invalid document');
    }
    const clean = normalizeDocument(customerDocument);
    return this.prisma.order.create({ data: { customerDocument: clean } });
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
