import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class ProductsService {
  constructor(private readonly prisma: PrismaService) {}

  create(sku: string, stock: number) {
    if (stock < 0) {
      throw new BadRequestException('stock cannot be negative');
    }
    return this.prisma.product.create({ data: { sku, stock } });
  }

  restock(id: string, quantity: number) {
    if (quantity <= 0) {
      throw new BadRequestException('restock a positive quantity');
    }
    return this.prisma.product.update({ where: { id }, data: { stock: { increment: quantity } } });
  }

  /** Takes units out of stock for an order, if there are enough. */
  async reserve(id: string, quantity: number) {
    if (quantity <= 0) {
      throw new BadRequestException('reserve a positive quantity');
    }
    const product = await this.prisma.product.findUniqueOrThrow({ where: { id } });
    if (product.stock < quantity) {
      throw new ConflictException(`only ${product.stock} left`);
    }
    // The test and the decrement are one statement: a concurrent reservation
    // waits for this row's lock, and Postgres tests the filter again on the
    // row it then finds.
    const taken = await this.prisma.product.updateMany({
      where: { id, stock: { gte: quantity } },
      data: { stock: { decrement: quantity } },
    });
    if (taken.count === 0) {
      throw new ConflictException(`fewer than ${quantity} left`);
    }
    return taken;
  }
}
