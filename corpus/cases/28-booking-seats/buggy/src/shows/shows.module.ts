import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { ShowsController } from './shows.controller.js';
import { ShowsService } from './shows.service.js';

@Module({
  imports: [PrismaModule],
  controllers: [ShowsController],
  providers: [ShowsService],
})
export class ShowsModule {}
