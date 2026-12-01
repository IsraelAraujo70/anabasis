import { Module } from '@nestjs/common';
import { RefundsModule } from './refunds/refunds.module.js';

@Module({
  imports: [RefundsModule],
})
export class AppModule {}
