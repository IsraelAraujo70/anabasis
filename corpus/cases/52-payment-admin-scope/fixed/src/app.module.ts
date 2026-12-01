import { Module } from '@nestjs/common';
import { AdminModule } from './admin/admin.module.js';
import { HealthController } from './health/health.controller.js';
import { PaymentsModule } from './payments/payments.module.js';

@Module({
  imports: [PaymentsModule, AdminModule],
  controllers: [HealthController],
})
export class AppModule {}
