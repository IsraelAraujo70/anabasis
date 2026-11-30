import { Module } from '@nestjs/common';
import { ScheduleModule } from '@nestjs/schedule';
import { TicketsModule } from './tickets/tickets.module.js';

@Module({
  imports: [ScheduleModule.forRoot(), TicketsModule],
})
export class AppModule {}
