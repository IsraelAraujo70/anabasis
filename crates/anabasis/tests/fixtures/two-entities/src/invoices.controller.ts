import { Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('invoices')
export class InvoicesController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  create() {
    return this.prisma.invoice.create({ data: {} });
  }

  @Post(':id/send')
  send(@Param('id') id: string) {
    return this.prisma.invoice.updateMany({
      where: { id, status: 'DRAFT' },
      data: { status: 'SENT' },
    });
  }

  @Post(':id/void')
  void(@Param('id') id: string) {
    return this.prisma.invoice.updateMany({
      where: { id, status: { in: ['DRAFT', 'SENT'] } },
      data: { status: 'VOID' },
    });
  }
}
