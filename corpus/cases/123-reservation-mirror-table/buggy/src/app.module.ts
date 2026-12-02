import { Module } from '@nestjs/common';
import { ReservationsModule } from './reservations/reservations.module.js';

@Module({
  imports: [ReservationsModule],
})
export class AppModule {}
