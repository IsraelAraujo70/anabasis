import { Body, Controller, Param, Post } from '@nestjs/common';
import { LedgerService } from './ledger.service.js';

interface DebitBody {
  amountCents: number;
}

@Controller()
export class LedgerController {
  constructor(private readonly ledger: LedgerService) {}

  @Post('accounts/:accountId/debits')
  debit(@Param('accountId') accountId: string, @Body() body: DebitBody) {
    return this.ledger.debit(accountId, body.amountCents);
  }

  @Post('entries/:id/reverse')
  reverse(@Param('id') id: string) {
    return this.ledger.reverse(id);
  }

  /** Called by the settlement worker once a debit settles. */
  @Post('entries/:id/fee')
  bookFee(@Param('id') id: string) {
    return this.ledger.bookFee(id);
  }
}
