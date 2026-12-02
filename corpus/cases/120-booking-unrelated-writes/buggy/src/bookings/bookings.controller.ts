import { Body, Controller, Get, Param, Post, Query } from '@nestjs/common';
import type { PageQuery } from '../common/page-query.js';
import { BookingsService } from './bookings.service.js';

interface HoldBody {
  guestId: string;
  roomId: string;
  nights: number;
}

@Controller('bookings')
export class BookingsController {
  constructor(private readonly bookings: BookingsService) {}

  @Post()
  hold(@Body() body: HoldBody) {
    return this.bookings.hold(body.guestId, body.roomId, body.nights);
  }

  @Get()
  list(@Query() query: Partial<PageQuery>) {
    return this.bookings.list(query);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.bookings.cancel(id);
  }
}
