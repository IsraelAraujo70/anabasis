import { Body, Controller, HttpCode, Param, Post } from '@nestjs/common';
import { AccountsService } from './accounts.service.js';

@Controller('accounts')
export class AccountsController {
  constructor(private readonly accounts: AccountsService) {}

  @Post()
  create(@Body() body: { email: string }) {
    return this.accounts.create(body.email);
  }

  @Post(':id/failed-logins')
  @HttpCode(204)
  async failedLogin(@Param('id') id: string) {
    await this.accounts.recordFailedLogin(id);
  }

  @Post(':id/reinstate')
  reinstate(@Param('id') id: string) {
    return this.accounts.reinstate(id);
  }
}
