import type { Account, Payment } from './src/generated/prisma/client.js';
import { AccountStatus, PaymentStatus } from './src/generated/prisma/enums.js';
import { promise } from './anabasis.js';

// No payment is captured on a frozen account: freezing checks no payment is
// already captured, and capturing filters on an ACTIVE account.
promise<Payment & { account: Account }>('no-capture-on-frozen-account', (p) =>
  p.status !== PaymentStatus.CAPTURED || p.account.status !== AccountStatus.FROZEN,
);
