import { Body, Controller, Param, Post } from '@nestjs/common';
import { WalletsService } from './wallets.service.js';

interface OpenWalletBody {
  ownerId: string;
}

interface AmountBody {
  amount: number;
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

  @Post(':id/close')
  close(@Param('id') id: string) {
    return this.wallets.close(id);
  }
}
