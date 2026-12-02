import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import { Allow, Blocker, ReviewController } from './review.controller.js';

@Module({
  controllers: [ReviewController],
  providers: [PrismaService, Blocker, Allow],
})
export class ReviewModule {}
