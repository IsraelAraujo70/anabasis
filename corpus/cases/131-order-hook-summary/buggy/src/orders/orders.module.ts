import { Module } from '@nestjs/common';
import { HooksModule } from '../hooks/hooks.module.js';
import { PrismaModule } from '../prisma/prisma.module.js';
import { OrdersController } from './orders.controller.js';
import { OrdersRepo } from './orders.repo.js';
import { OrdersService } from './orders.service.js';

@Module({
  imports: [PrismaModule, HooksModule],
  controllers: [OrdersController],
  providers: [OrdersRepo, OrdersService],
})
export class OrdersModule {}
