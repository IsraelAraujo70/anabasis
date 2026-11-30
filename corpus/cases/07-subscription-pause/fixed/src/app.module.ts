import { Module } from '@nestjs/common';
import { ScheduleModule } from '@nestjs/schedule';
import { SubscriptionsModule } from './subscriptions/subscriptions.module.js';

@Module({
  imports: [ScheduleModule.forRoot(), SubscriptionsModule],
})
export class AppModule {}
