import { Body, Controller, Param, Post } from '@nestjs/common';
import { HoldsService } from './holds.service.js';

interface HoldBody {
  holder: string;
}

@Controller()
export class HoldsController {
  constructor(private readonly holds: HoldsService) {}

  @Post('seats/:seatId/holds')
  hold(@Param('seatId') seatId: string, @Body() body: HoldBody) {
    return this.holds.hold(seatId, body.holder);
  }

  @Post('holds/:id/release')
  release(@Param('id') id: string) {
    return this.holds.release(id);
  }
}
