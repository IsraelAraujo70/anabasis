import { Module } from '@nestjs/common';
import { DatabaseModule } from '../database/database.module.js';
import { GatewayClient } from './gateway.client.js';
import { PaymentsController } from './payments.controller.js';
import { PaymentsRepo } from './payments.repo.js';
import { PaymentsService } from './payments.service.js';

@Module({
  imports: [DatabaseModule],
  controllers: [PaymentsController],
  providers: [PaymentsRepo, PaymentsService, GatewayClient],
})
export class PaymentsModule {}
