import { Body, Controller, Param, Post } from '@nestjs/common';
import { WalletsService } from './wallets.service.js';

interface OpenWalletBody {
  ownerId: string;
}

/** Money travels as a decimal string ("10.50"), never as a float. */
interface AmountBody {
  amount: string;
}

@Controller('wallets')
export class WalletsController {
  constructor(private readonly wallets: WalletsService) {}

  @Post()
  open(@Body() body: OpenWalletBody) {
    return this.wallets.open(body.ownerId);
  }

  @Post(':id/deposits')
  deposit(@Param('id') id: string, @Body() body: AmountBody) {
    return this.wallets.deposit(id, body.amount);
  }

  @Post(':id/withdrawals')
  withdraw(@Param('id') id: string, @Body() body: AmountBody) {
    return this.wallets.withdraw(id, body.amount);
  }
}
