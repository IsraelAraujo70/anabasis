import { Module } from '@nestjs/common';
import { ScheduleModule } from '@nestjs/schedule';
import { AccountsModule } from './accounts/accounts.module.js';
import { RiskModule } from './risk/risk.module.js';

@Module({
  imports: [ScheduleModule.forRoot(), AccountsModule, RiskModule],
})
export class AppModule {}
