import type { LedgerEntry } from './src/generated/prisma/client.js';
import { EntryType } from './src/generated/prisma/enums.js';
import { promise } from './anabasis.js';

promise<LedgerEntry>('fee-booked-at-most-once', (e) => e.type !== EntryType.DEBIT || e.feesBooked <= 1);
promise<LedgerEntry>('only-debits-carry-fees', (e) => e.type === EntryType.DEBIT || e.feesBooked === 0);
