import { Module } from '@nestjs/common';
import { OrdersModule } from './orders/orders.module.js';
import { ShippingModule } from './shipping/shipping.module.js';

@Module({
  imports: [OrdersModule, ShippingModule],
})
export class AppModule {}
