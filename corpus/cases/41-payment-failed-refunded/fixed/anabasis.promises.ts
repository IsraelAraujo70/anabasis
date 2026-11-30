import type { Payment, Refund } from './src/generated/prisma/client.js';
import { PaymentStatus } from './src/generated/prisma/enums.js';
import { eventually, exists, quiescent } from './anabasis.js';

// A declined payment's held credit always goes back. A run is allowed to be
// between the two writes; once no run is in progress, the refund is there.
quiescent<Payment>(
  'failed-payment-is-refunded',
  (p) => p.status !== PaymentStatus.FAILED || exists<Refund>((r) => r.paymentId === p.id),
);

// The same promise read over time: a payment that fails gets its refund,
// provided every run that started keeps going until it ends or dies.
eventually<Payment>(
  'failed-payment-gets-refunded',
  (p) => p.status === PaymentStatus.FAILED,
  (p) => exists<Refund>((r) => r.paymentId === p.id),
);
