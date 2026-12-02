import { ConflictException } from '@nestjs/common';
import { PaymentStatus } from '../../generated/prisma/enums.js';
import type { CaptureStrategy } from './capture-strategy.js';

/** A bank transfer is captured when the funds clear. */
export const transferCapture: CaptureStrategy = {
  async capture(tx, payment) {
    const moved = await tx.payment.updateMany({
      where: { id: payment.id, status: PaymentStatus.AUTHORIZED },
      data: { status: PaymentStatus.CAPTURED, capturedCents: payment.amountCents },
    });
    if (moved.count === 0) {
      throw new ConflictException(`payment ${payment.id} is no longer authorized`);
    }
  },
};
