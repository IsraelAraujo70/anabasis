import { Module } from '@nestjs/common';
import { ScheduleModule } from '@nestjs/schedule';
import { BookingsModule } from './bookings/bookings.module.js';

@Module({
  imports: [ScheduleModule.forRoot(), BookingsModule],
})
export class AppModule {}
