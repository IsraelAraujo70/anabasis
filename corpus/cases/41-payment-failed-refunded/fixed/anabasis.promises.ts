import type { Payment, Refund } from './src/generated/prisma/client.js';
import { PaymentStatus } from './src/generated/prisma/enums.js';
import { eventually, promise, rows } from './anabasis.js';

// A declined payment's held credit goes back with it: no moment, as the
// database stores it, has a failed payment without its refund.
promise<Payment>(
  'failed-payment-is-refunded',
  (p) => p.status !== PaymentStatus.FAILED || rows<Refund>((r) => r.paymentId === p.id).count() >= 1,
);

// Weaker, over time: a failed payment without its refund gets one later.
// A run may die halfway; what runs after it (a cron that keeps firing, say)
// may repair the row.
eventually<Payment>(
  'failed-payment-gets-refunded',
  (p) => p.status !== PaymentStatus.FAILED || rows<Refund>((r) => r.paymentId === p.id).count() >= 1,
);
