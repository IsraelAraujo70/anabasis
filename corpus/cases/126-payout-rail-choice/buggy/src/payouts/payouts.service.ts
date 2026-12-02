import { ConflictException, Injectable, Logger } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import { PayoutRail, PayoutStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { BankRail } from '../rails/bank.rail.js';
import { InstantRail } from '../rails/instant.rail.js';
import type { PayoutRailHandler } from '../rails/payout-rail.js';
import { RailRegistry } from '../rails/rail-registry.js';
import { WalletRail } from '../rails/wallet.rail.js';

/** Above this amount the provider routes an instant transfer as a bank transfer. */
const INSTANT_LIMIT_CENTS = 500_000;

@Injectable()
export class PayoutsService {
  private readonly logger = new Logger(PayoutsService.name);

  constructor(
    private readonly prisma: PrismaService,
    private readonly rails: RailRegistry,
    private readonly bank: BankRail,
    private readonly wallet: WalletRail,
    private readonly instant: InstantRail,
  ) {}

  create(accountRef: string, amountCents: number, rail: PayoutRail) {
    return this.prisma.payout.create({ data: { accountRef, amountCents, rail } });
  }

  /** Hands a pending payout to its rail. */
  async send(id: string) {
    const moved = await this.prisma.payout.updateMany({
      where: { id, status: PayoutStatus.PENDING },
      data: { status: PayoutStatus.SENT },
    });
    if (moved.count === 0) {
      throw new ConflictException(`payout ${id} is not pending`);
    }
    return { id, status: PayoutStatus.SENT };
  }

  /** The customer withdraws a payout before it is sent. */
  async cancel(id: string) {
    const moved = await this.prisma.payout.updateMany({
      where: { id, status: PayoutStatus.PENDING },
      data: { status: PayoutStatus.CANCELLED },
    });
    if (moved.count === 0) {
      throw new ConflictException(`payout ${id} can no longer be cancelled`);
    }
    return { id, status: PayoutStatus.CANCELLED };
  }

  /** The rail reports the money arrived. */
  settle(id: string) {
    return this.inTransaction('settle', async (tx) => {
      const payout = await tx.payout.findUniqueOrThrow({ where: { id } });
      if (payout.status !== PayoutStatus.SENT) {
        throw new ConflictException(`payout ${id} is ${payout.status}, not in flight`);
      }
      await this.rails.forRail(payout.rail).settle(tx, payout.id);
      return { id, status: PayoutStatus.SETTLED };
    });
  }

  /** The nightly statement lists what arrived: large amounts went by bank. */
  settleFromStatement(id: string) {
    return this.inTransaction('statement', async (tx) => {
      const payout = await tx.payout.findUniqueOrThrow({ where: { id } });
      if (payout.status !== PayoutStatus.SENT || payout.rail === PayoutRail.WALLET) {
        throw new ConflictException(`payout ${id} is not an outgoing transfer in flight`);
      }
      const rail = payout.amountCents >= INSTANT_LIMIT_CENTS ? this.bank : this.instant;
      await rail.settle(tx, payout.id);
      return { id, status: PayoutStatus.SETTLED };
    });
  }

  /** The money came back. Instant transfers come back as bank transfers. */
  giveBack(id: string) {
    return this.inTransaction('give back', async (tx) => {
      const payout = await tx.payout.findUniqueOrThrow({ where: { id } });
      await (this.returnsRail(payout.rail) ?? this.bank).giveBack(tx, payout.id);
      return { id, status: PayoutStatus.RETURNED };
    });
  }

  /** The rail that takes returns itself, if the payout's rail does. */
  private returnsRail(rail: PayoutRail): PayoutRailHandler | undefined {
    switch (rail) {
      case PayoutRail.BANK:
        return this.bank;
      case PayoutRail.WALLET:
        return this.wallet;
      default:
        return undefined;
    }
  }

  private async inTransaction<T>(what: string, work: (tx: Prisma.TransactionClient) => Promise<T>): Promise<T> {
    try {
      return await this.prisma.$transaction(work);
    } catch (error) {
      this.logger.warn(`payout ${what} failed: ${String(error)}`);
      throw error;
    }
  }
}
