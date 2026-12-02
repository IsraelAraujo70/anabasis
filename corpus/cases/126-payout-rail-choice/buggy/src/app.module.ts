import { Module } from '@nestjs/common';
import { PayoutsModule } from './payouts/payouts.module.js';

@Module({
  imports: [PayoutsModule],
})
export class AppModule {}
