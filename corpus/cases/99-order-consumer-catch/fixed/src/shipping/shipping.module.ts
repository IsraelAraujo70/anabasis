import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { CarrierClient } from './carrier.client.js';
import { NotificationsClient } from './notifications.client.js';
import { ShipmentConsumer } from './shipment.consumer.js';

@Module({
  imports: [PrismaModule],
  controllers: [ShipmentConsumer],
  providers: [CarrierClient, NotificationsClient],
})
export class ShippingModule {}
