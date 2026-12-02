import { ConflictException, Injectable, Logger } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import { type PaymentMethod, PaymentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { CAPTURE_STRATEGIES } from './capture/index.js';

@Injectable()
export class PaymentsService {
  private readonly logger = new Logger(PaymentsService.name);

  constructor(private readonly prisma: PrismaService) {}

  create(orderRef: string, amountCents: number, method: PaymentMethod) {
    return this.prisma.payment.create({ data: { orderRef, amountCents, method } });
  }

  /** The provider holds the money: the payment is authorized, or it failed. */
  authorize(id: string, approved: boolean) {
    if (approved) {
      return this.leavePending(id, PaymentStatus.AUTHORIZED);
    }
    return this.leavePending(id, PaymentStatus.FAILED);
  }

  private async leavePending(id: string, to: PaymentStatus) {
    const moved = await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: to },
    });
    if (moved.count === 0) {
      throw new ConflictException(`payment ${id} is not pending`);
    }
    return { id, status: to };
  }

  /** The order shipped: take the money, the way the payment's method takes it. */
  capture(id: string) {
    return this.inTransaction('capture', async (tx) => {
      const payment = await tx.payment.findUniqueOrThrow({ where: { id } });
      if (payment.status !== PaymentStatus.AUTHORIZED) {
        throw new ConflictException(`payment ${id} is ${payment.status}, not authorized`);
      }
      const strategy = CAPTURE_STRATEGIES[payment.method];
      await strategy.capture(tx, payment);
      return { id, status: PaymentStatus.CAPTURED };
    });
  }

  /** The customer drops the order before it ships: release the hold. */
  async void(id: string) {
    const moved = await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.AUTHORIZED },
      data: { status: PaymentStatus.VOIDED },
    });
    if (moved.count === 0) {
      throw new ConflictException(`payment ${id} can no longer be voided`);
    }
    return { id, status: PaymentStatus.VOIDED };
  }

  private async inTransaction<T>(what: string, work: (tx: Prisma.TransactionClient) => Promise<T>): Promise<T> {
    try {
      return await this.prisma.$transaction(work);
    } catch (error) {
      this.logger.warn(`payment ${what} failed: ${String(error)}`);
      throw error;
    }
  }
}
