import { ConflictException, Injectable } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import { PayoutStatus } from '../generated/prisma/enums.js';
import type { PayoutRailHandler } from './payout-rail.js';

@Injectable()
export class WalletRail implements PayoutRailHandler {
  async settle(tx: Prisma.TransactionClient, payoutId: string): Promise<void> {
    const moved = await tx.payout.updateMany({
      where: { id: payoutId, status: PayoutStatus.SENT },
      data: { status: PayoutStatus.SETTLED },
    });
    if (moved.count === 0) {
      throw new ConflictException(`payout ${payoutId} is no longer in flight`);
    }
  }

  async giveBack(tx: Prisma.TransactionClient, payoutId: string): Promise<void> {
    const moved = await tx.payout.updateMany({
      where: { id: payoutId, status: PayoutStatus.SENT },
      data: { status: PayoutStatus.RETURNED },
    });
    if (moved.count === 0) {
      throw new ConflictException(`payout ${payoutId} is no longer in flight`);
    }
  }
}
