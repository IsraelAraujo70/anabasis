import { Module } from '@nestjs/common';
import { ambientDb, Db, TransactionRunner } from './ambient.js';
import { PrismaService } from './prisma.service.js';

@Module({
  providers: [PrismaService, TransactionRunner, { provide: Db, useFactory: ambientDb, inject: [PrismaService] }],
  exports: [Db, TransactionRunner],
})
export class PrismaModule {}
