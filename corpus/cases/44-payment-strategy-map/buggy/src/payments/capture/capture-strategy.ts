import type { Payment, Prisma } from '../../generated/prisma/client.js';

/** How the money of an authorized payment is taken, per payment method. */
export interface CaptureStrategy {
  capture(tx: Prisma.TransactionClient, payment: Payment): Promise<void>;
}
