import type { Wallet } from './src/generated/prisma/client.js';
import { WalletStatus } from './src/generated/prisma/enums.js';
import { promise } from './anabasis.js';

promise<Wallet>('balance-never-negative', (w) => w.balance >= 0);
promise<Wallet>('closed-wallet-is-empty', (w) => w.status !== WalletStatus.CLOSED || w.balance === 0);
