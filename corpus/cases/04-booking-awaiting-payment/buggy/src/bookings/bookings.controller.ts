import { Body, Controller, HttpCode, Param, Post } from '@nestjs/common';
import { BookingsService, type NewBooking } from './bookings.service.js';

@Controller('bookings')
export class BookingsController {
  constructor(private readonly bookings: BookingsService) {}

  @Post()
  create(@Body() body: NewBooking) {
    return this.bookings.create(body);
  }

  @Post(':id/checkout')
  checkout(@Param('id') id: string) {
    return this.bookings.checkout(id);
  }

  @Post(':id/cancel')
  @HttpCode(204)
  cancel(@Param('id') id: string) {
    return this.bookings.cancel(id);
  }
}
