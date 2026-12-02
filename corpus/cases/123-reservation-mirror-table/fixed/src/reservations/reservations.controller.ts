import { Body, Controller, Param, Patch, Post } from '@nestjs/common';
import { type ChangeStatusBody, type ChannelEvent, ReservationsService } from './reservations.service.js';

interface BookBody {
  guestName: string;
  roomRef: string;
}

@Controller('reservations')
export class ReservationsController {
  constructor(private readonly reservations: ReservationsService) {}

  @Post()
  book(@Body() body: BookBody) {
    return this.reservations.book(body.guestName, body.roomRef);
  }

  @Patch(':id/status')
  changeStatus(@Param('id') id: string, @Body() body: ChangeStatusBody) {
    return this.reservations.changeStatus(id, body);
  }

  @Post('channel-events')
  onChannelEvent(@Body() event: ChannelEvent) {
    return this.reservations.onChannelEvent(event);
  }
}
