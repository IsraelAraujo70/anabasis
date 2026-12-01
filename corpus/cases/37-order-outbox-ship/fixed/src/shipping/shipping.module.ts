import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { OrderPaidConsumer } from './order-paid.consumer.js';

@Module({
  imports: [PrismaModule],
  controllers: [OrderPaidConsumer],
})
export class ShippingModule {}
