import { Injectable } from '@nestjs/common';
import { PayoutRail } from '../generated/prisma/enums.js';
import { BankRail } from './bank.rail.js';
import { InstantRail } from './instant.rail.js';
import type { PayoutRailHandler } from './payout-rail.js';
import { WalletRail } from './wallet.rail.js';

@Injectable()
export class RailRegistry {
  constructor(
    private readonly bank: BankRail,
    private readonly wallet: WalletRail,
    private readonly instant: InstantRail,
  ) {}

  /** The rail a payout was sent through. */
  forRail(rail: PayoutRail): PayoutRailHandler {
    switch (rail) {
      case PayoutRail.BANK:
        return this.bank;
      case PayoutRail.WALLET:
        return this.wallet;
      case PayoutRail.INSTANT:
        return this.instant;
    }
    throw new Error(`no handler for payout rail ${rail}`);
  }
}
