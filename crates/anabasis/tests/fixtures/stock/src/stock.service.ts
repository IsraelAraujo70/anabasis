import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class StockService {
  constructor(private readonly prisma: PrismaService) {}

  /** Whether `units` can be taken out of stock `id` now. */
  async enough(id: string, units: number) {
    const stock = await this.prisma.stock.findUniqueOrThrow({ where: { id } });
    return stock.units >= units;
  }
}
