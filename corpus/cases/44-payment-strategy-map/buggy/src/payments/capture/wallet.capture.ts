import { PaymentStatus } from '../../generated/prisma/enums.js';
import type { CaptureStrategy } from './capture-strategy.js';

/** The wallet balance was reserved at authorization: capturing only books it. */
export const walletCapture: CaptureStrategy = {
  async capture(tx, payment) {
    await tx.payment.update({
      where: { id: payment.id },
      data: { status: PaymentStatus.CAPTURED, capturedCents: payment.amountCents },
    });
  },
};
