import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { CacheModule } from './cache.module.js';
import { OrdersController } from './orders.controller.js';
import { OrdersService } from './orders.service.js';

@Module({
  imports: [PrismaModule, CacheModule],
  controllers: [OrdersController],
  providers: [OrdersService],
})
export class OrdersModule {}
