import { Body, Controller, Param, Post } from '@nestjs/common';
import { InvoicesService } from './invoices.service.js';

interface CreateInvoiceBody {
  customerId: string;
  amount: number;
}

@Controller('invoices')
export class InvoicesController {
  constructor(private readonly invoices: InvoicesService) {}

  @Post()
  create(@Body() body: CreateInvoiceBody) {
    return this.invoices.create(body.customerId, body.amount);
  }

  @Post(':id/issue')
  issue(@Param('id') id: string) {
    return this.invoices.issue(id);
  }

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.invoices.pay(id);
  }

  @Post(':id/void')
  void(@Param('id') id: string) {
    return this.invoices.void(id);
  }
}
