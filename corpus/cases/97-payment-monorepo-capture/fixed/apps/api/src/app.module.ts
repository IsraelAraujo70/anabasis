import { Module } from '@nestjs/common';
import { PaymentsModule } from '@shop/payments';
import { PaymentsController } from './payments/payments.controller.js';
import { WarehouseController } from './payments/warehouse.controller.js';

@Module({
  imports: [PaymentsModule],
  controllers: [PaymentsController, WarehouseController],
})
export class AppModule {}
