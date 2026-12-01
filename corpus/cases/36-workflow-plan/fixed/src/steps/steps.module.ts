import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { StepsController } from './steps.controller.js';
import { StepsService } from './steps.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [StepsController],
  providers: [StepsService],
})
export class StepsModule {}
