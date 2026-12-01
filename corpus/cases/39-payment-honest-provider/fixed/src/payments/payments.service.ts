import { BadRequestException, Injectable } from '@nestjs/common';
import { PaymentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { GatewayClient } from './gateway.client.js';

@Injectable()
export class PaymentsService {
  constructor(
    private readonly prisma: PrismaService,
    private readonly gateway: GatewayClient,
  ) {}

  /**
   * Takes the store credit first and charges the card for the rest. The
   * client picks the payment's id, so a retried checkout cannot pay twice.
   */
  async checkout(paymentId: string, orderRef: string, amount: number, storeCredit: number) {
    if (storeCredit < 0 || storeCredit > amount) {
      throw new BadRequestException('the store credit must be between 0 and the amount');
    }
    await this.prisma.payment.create({ data: { id: paymentId, orderRef, amount, storeCredit } });
    const outcome = await this.gateway.charge(paymentId, amount - storeCredit);
    if (outcome === 'PAID') {
      await this.settle(paymentId);
    } else if (outcome === 'FAILED') {
      await this.fail(paymentId);
    }
    // No answer: the gateway may still have charged the card. The payment
    // stays PENDING until its webhook says what it did.
    return { id: paymentId, outcome };
  }

  /** The gateway charged the card. */
  async settle(id: string) {
    await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.PAID },
    });
  }

  /** The gateway declined the card: the store credit goes back to the customer. */
  async fail(id: string) {
    const payment = await this.prisma.payment.findUniqueOrThrow({ where: { id } });
    // Only a payment still waiting can fail, so a FAILED that arrives twice
    // returns the credit once.
    await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.FAILED, creditReturned: payment.storeCredit },
    });
  }
}
