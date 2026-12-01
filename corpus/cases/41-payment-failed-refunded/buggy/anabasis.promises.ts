import type { Payment, Refund } from './src/generated/prisma/client.js';
import { PaymentStatus } from './src/generated/prisma/enums.js';
import { promise, rows } from './anabasis.js';

// A declined payment's held credit goes back with it: no committed state has
// a failed payment without its refund. A run may die between any two
// statements, so this is also what "a failed payment ends up refunded"
// can be checked as (docs/model.md, "Promises about what happens later").
promise<Payment>(
  'failed-payment-is-refunded',
  (p) => p.status !== PaymentStatus.FAILED || rows<Refund>((r) => r.paymentId === p.id).count() >= 1,
);
