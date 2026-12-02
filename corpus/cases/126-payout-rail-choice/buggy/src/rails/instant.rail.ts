import { ConflictException, Injectable } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import { PayoutStatus } from '../generated/prisma/enums.js';
import type { PayoutRailHandler } from './payout-rail.js';

/** Instant transfers settle within seconds, so the caller has just read the payout. */
@Injectable()
export class InstantRail implements PayoutRailHandler {
  async settle(tx: Prisma.TransactionClient, payoutId: string): Promise<void> {
    await tx.payout.update({
      where: { id: payoutId },
      data: { status: PayoutStatus.SETTLED },
    });
  }

  /** Instant transfers come back as bank transfers: the bank rail takes them. */
  async giveBack(_tx: Prisma.TransactionClient, payoutId: string): Promise<void> {
    throw new ConflictException(`payout ${payoutId} came back as a bank transfer; return it through the bank rail`);
  }
}
