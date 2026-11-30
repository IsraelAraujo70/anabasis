import { Body, ConflictException, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { StockService } from './stock.service.js';

@Controller('stock')
export class StockController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly stock: StockService,
  ) {}

  @Post()
  create(@Body() body: { label: string }) {
    return this.prisma.stock.create({ data: { label: body.label } });
  }

  @Post(':id/take')
  async take(@Param('id') id: string, @Body() body: { units: number }) {
    if (body.units <= 0 || !(await this.stock.enough(id, body.units))) {
      throw new ConflictException('not enough');
    }
    await this.prisma.stock.update({ where: { id }, data: { units: { decrement: body.units } } });
  }

  @Post(':id/put')
  async put(@Param('id') id: string, @Body() body: { units: number }) {
    if (body.units <= 0) {
      throw new ConflictException('put a positive number');
    }
    await this.prisma.stock.update({ where: { id }, data: { units: { increment: body.units } } });
  }
}
