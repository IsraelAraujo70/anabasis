import type { PaymentStatus } from '../generated/prisma/enums.js';

/** For each status, the statuses a payment may come from. */
export const PAYMENT_PREDECESSORS: Record<PaymentStatus, PaymentStatus[]> = {
  PENDING: [],
  AUTHORIZED: ['PENDING'],
  CAPTURED: ['AUTHORIZED'],
  VOIDED: ['AUTHORIZED'],
  FAILED: ['PENDING'],
};
