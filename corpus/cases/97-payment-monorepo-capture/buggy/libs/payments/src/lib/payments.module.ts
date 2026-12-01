import { Module } from '@nestjs/common';
import { DbModule } from '@shop/db';
import { PaymentsService } from './payments.service.js';

@Module({
  imports: [DbModule],
  providers: [PaymentsService],
  exports: [PaymentsService],
})
export class PaymentsModule {}
