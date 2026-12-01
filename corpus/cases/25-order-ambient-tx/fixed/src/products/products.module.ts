import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { ProductsController } from './products.controller.js';
import { ProductsRepo } from './products.repo.js';

@Module({
  imports: [PrismaModule],
  controllers: [ProductsController],
  providers: [ProductsRepo],
  exports: [ProductsRepo],
})
export class ProductsModule {}
