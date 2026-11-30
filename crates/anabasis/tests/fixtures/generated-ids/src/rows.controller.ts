import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('rows')
export class RowsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post('orders')
  createOrder(@Body() body: { ref: string }) {
    return this.prisma.order.create({ data: { ref: body.ref } });
  }

  @Post('payments/:id')
  createPayment(@Param('id') id: string) {
    return this.prisma.payment.create({ data: { id } });
  }

  @Post('tickets')
  createTicket(@Body() dto: Record<string, string>) {
    return this.prisma.ticket.create({ data: dto });
  }

  @Post('invoices/:code')
  upsertInvoice(@Param('code') code: string) {
    return this.prisma.invoice.upsert({
      where: { code },
      create: { code },
      update: {},
    });
  }

  @Post('batches')
  async clearBatches() {
    await this.prisma.batch.create({ data: {} });
    await this.prisma.batch.deleteMany({});
  }

  @Post('labels')
  createLabel() {
    return this.prisma.label.create({ data: {} });
  }

  @Post('counters')
  createCounter() {
    return this.prisma.counter.create({ data: {} });
  }
}
