import { Body, Controller, Param, Post } from '@nestjs/common';
import { v5, v7 as uuidv7 } from 'uuid';
import { PrismaService } from './prisma.service.js';

function newId(): string {
  return uuidv7();
}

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

  @Post('vouchers')
  createVoucher() {
    return this.prisma.voucher.create({ data: { id: uuidv7() } });
  }

  @Post('coupons')
  createCoupon() {
    return this.prisma.coupon.create({ data: { id: newId() } });
  }

  @Post('stamps')
  async createStamp() {
    const id = uuidv7();
    return this.prisma.stamp.create({ data: { id } });
  }

  @Post('tokens/:name')
  createToken(@Param('name') name: string) {
    return this.prisma.token.create({ data: { id: v5(name, v5.URL) } });
  }

  @Post('charges')
  createCharge() {
    return this.prisma.charge.create({ data: {} });
  }

  @Post('charges/:id/sent')
  sentCharge(@Param('id') id: string, @Body() body: { ref: string }) {
    return this.prisma.charge.update({ where: { id }, data: { status: 'CLOSED', providerRef: body.ref } });
  }

  @Post('refunds')
  createRefund(@Body() body: { ref: string }) {
    return this.prisma.refund.create({ data: { providerRef: body.ref } });
  }

  @Post('transfers')
  async createTransfer(@Body() body: { ref: string }) {
    await this.prisma.transfer.create({ data: {} });
    await this.prisma.$executeRaw`UPDATE "Transfer" SET "providerRef" = ${body.ref}`;
  }

  @Post('receipts')
  createReceipt() {
    return this.prisma.receipt.create({ data: {} });
  }

  @Post('receipts/:id/sent')
  sentReceipt(@Param('id') id: string, @Body() body: { ref: string }) {
    return this.prisma.receipt.update({ where: { id }, data: { providerRef: body.ref } });
  }

  @Post('receipts/settled')
  settledReceipt(@Body() body: { ref: string }) {
    return this.prisma.receipt.updateMany({ where: { providerRef: body.ref }, data: { status: 'CLOSED' } });
  }

  @Post('settlements')
  createSettlement() {
    return this.prisma.settlement.create({ data: {} });
  }

  @Post('settlements/:id/settled')
  settled(@Param('id') id: string, @Body() body: { ref: string }) {
    return this.prisma.settlement.update({ where: { providerRef: body.ref }, data: { status: 'CLOSED' } });
  }

  @Post('payouts')
  createPayout() {
    return this.prisma.payout.create({ data: {} });
  }

  @Post('payouts/:id/sent')
  sentPayout(@Param('id') id: string, @Body() body: { ref: string }) {
    return this.prisma.payout.update({ where: { id }, data: { providerRef: body.ref } });
  }

  @Post('payouts/:id/paid')
  paidPayout(@Param('id') id: string, @Body() body: { ref: string }) {
    return this.prisma.payout.update({ where: { id, providerRef: body.ref }, data: { status: 'CLOSED' } });
  }

  @Post('refills')
  createRefill(@Body() body: { orderRef: string; amount: number }) {
    return this.prisma.refill.create({ data: { orderRef: body.orderRef, amount: body.amount } });
  }

  @Post('refills/sent')
  sentRefill(@Body() body: { orderRef: string; amount: number; ref: string }) {
    return this.prisma.refill.update({
      where: { orderRef_amount: { orderRef: body.orderRef, amount: body.amount } },
      data: { providerRef: body.ref },
    });
  }

  @Post('refills/paid')
  paidRefill(@Body() body: { orderRef: string; amount: number; ref: string }) {
    return this.prisma.refill.update({
      where: { providerRef: body.ref, orderRef_amount: { orderRef: body.orderRef, amount: body.amount } },
      data: { status: 'CLOSED' },
    });
  }
}
