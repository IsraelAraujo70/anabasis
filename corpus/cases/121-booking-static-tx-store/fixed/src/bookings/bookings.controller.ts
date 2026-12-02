import { Body, Controller, Param, Post } from '@nestjs/common';
import { BookingsService } from './bookings.service.js';

interface HoldBody {
  roomId: string;
  guestName: string;
}

@Controller('bookings')
export class BookingsController {
  constructor(private readonly bookings: BookingsService) {}

  @Post()
  hold(@Body() body: HoldBody) {
    return this.bookings.hold(body.roomId, body.guestName);
  }

  @Post(':id/confirm')
  confirm(@Param('id') id: string) {
    return this.bookings.confirm(id);
  }

  @Post(':id/check-in')
  checkIn(@Param('id') id: string) {
    return this.bookings.checkIn(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.bookings.cancel(id);
  }
}
