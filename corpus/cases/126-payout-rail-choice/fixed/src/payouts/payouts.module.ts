import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { BankRail } from '../rails/bank.rail.js';
import { InstantRail } from '../rails/instant.rail.js';
import { RailRegistry } from '../rails/rail-registry.js';
import { WalletRail } from '../rails/wallet.rail.js';
import { PayoutsController } from './payouts.controller.js';
import { PayoutsService } from './payouts.service.js';
import { RailWebhooksController } from './rail-webhooks.controller.js';

@Module({
  imports: [PrismaModule],
  controllers: [PayoutsController, RailWebhooksController],
  providers: [PayoutsService, RailRegistry, BankRail, WalletRail, InstantRail],
})
export class PayoutsModule {}
