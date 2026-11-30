import { Module } from '@nestjs/common';
import { InvoicesModule } from './invoices/invoices.module.js';

@Module({
  imports: [InvoicesModule],
})
export class AppModule {}
