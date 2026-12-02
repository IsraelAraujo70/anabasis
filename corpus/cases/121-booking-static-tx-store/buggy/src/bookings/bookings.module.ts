import { Module } from '@nestjs/common';
import { DatabaseModule } from '../database/database.module.js';
import { BookingsController } from './bookings.controller.js';
import { BookingsRepo } from './bookings.repo.js';
import { BookingsService } from './bookings.service.js';
import { NotifierClient } from './notifier.client.js';

@Module({
  imports: [DatabaseModule],
  controllers: [BookingsController],
  providers: [BookingsRepo, BookingsService, NotifierClient],
})
export class BookingsModule {}
