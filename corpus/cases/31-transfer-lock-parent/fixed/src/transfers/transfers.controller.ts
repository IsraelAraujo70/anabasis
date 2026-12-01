import { Body, Controller, Param, Post } from '@nestjs/common';
import { TransfersService } from './transfers.service.js';

interface ReceiveBody {
  amount: number;
}

interface PayoutBody {
  recipientId: string;
  amount: number;
}

@Controller('transfers')
export class TransfersController {
  constructor(private readonly transfers: TransfersService) {}

  @Post()
  receive(@Body() body: ReceiveBody) {
    return this.transfers.receive(body.amount);
  }

  @Post(':id/payouts')
  payOut(@Param('id') id: string, @Body() body: PayoutBody) {
    return this.transfers.payOut(id, body.recipientId, body.amount);
  }
}
