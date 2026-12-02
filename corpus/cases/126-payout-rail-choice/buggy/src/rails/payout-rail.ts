import type { Prisma } from '../generated/prisma/client.js';

/** What every rail does with a payout already sent through it. */
export interface PayoutRailHandler {
  /** The rail confirms the money arrived: the payout is settled. */
  settle(tx: Prisma.TransactionClient, payoutId: string): Promise<void>;
  /** The money came back: the payout is returned. */
  giveBack(tx: Prisma.TransactionClient, payoutId: string): Promise<void>;
}
