import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { HoldsController } from './holds.controller.js';
import { HoldsService } from './holds.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [HoldsController],
  providers: [HoldsService],
})
export class HoldsModule {}
