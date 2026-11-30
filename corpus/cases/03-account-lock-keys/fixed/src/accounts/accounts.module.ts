import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { AccountsController } from './accounts.controller.js';
import { AccountsService } from './accounts.service.js';
import { UnlockCron } from './unlock.cron.js';

@Module({
  imports: [PrismaModule],
  controllers: [AccountsController],
  providers: [AccountsService, UnlockCron],
})
export class AccountsModule {}
