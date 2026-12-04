import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { OrderCleanupController } from './order-cleanup.controller.js';
import { OrderCleanupService } from './order-cleanup.service.js';
import { OrdersController } from './orders.controller.js';
import { OrdersService } from './orders.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [OrdersController, OrderCleanupController],
  providers: [OrdersService, OrderCleanupService],
})
export class OrdersModule {}
