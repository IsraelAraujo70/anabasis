import { Module } from '@nestjs/common';
import { PrismaModule } from '../prisma/prisma.module.js';
import { RiskDecisionsConsumer } from './risk-decisions.consumer.js';

@Module({
  imports: [PrismaModule],
  controllers: [RiskDecisionsConsumer],
})
export class RiskModule {}
