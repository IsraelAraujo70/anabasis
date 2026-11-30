import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { RefundsController } from './refunds.controller.js';
import { RefundsService } from './refunds.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [RefundsController],
  providers: [RefundsService],
})
export class RefundsModule {}
