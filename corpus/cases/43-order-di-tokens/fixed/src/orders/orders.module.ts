import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { OrderPersistenceModule } from './order-storage.module.js';
import { OrdersController } from './orders.controller.js';
import { OrdersService } from './orders.service.js';
import { PrismaOrderFulfillment } from './prisma-order.fulfillment.js';
import { OrderFulfillment } from './tokens.js';

@Module({
  imports: [PrismaModule, OrderPersistenceModule],
  controllers: [OrdersController],
  providers: [
    OrdersService,
    { provide: OrderFulfillment, useClass: PrismaOrderFulfillment },
  ],
})
export class OrdersModule {}
