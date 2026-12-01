import { Body, Controller, Param, Post } from '@nestjs/common';
import { VouchersService } from './vouchers.service.js';

interface IssueVoucherBody {
  code: string;
  balance: number;
}

interface AmountBody {
  amount: number;
}

@Controller('vouchers')
export class VouchersController {
  constructor(private readonly vouchers: VouchersService) {}

  @Post()
  issue(@Body() body: IssueVoucherBody) {
    return this.vouchers.issue(body.code, body.balance);
  }

  @Post(':id/top-ups')
  topUp(@Param('id') id: string, @Body() body: AmountBody) {
    return this.vouchers.topUp(id, body.amount);
  }
}
