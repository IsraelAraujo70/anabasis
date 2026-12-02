import { ConflictException } from '@nestjs/common';
import { PaymentStatus } from '../../generated/prisma/enums.js';
import type { CaptureStrategy } from './capture-strategy.js';

/** The wallet balance was reserved at authorization: capturing only books it. */
export const walletCapture: CaptureStrategy = {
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
