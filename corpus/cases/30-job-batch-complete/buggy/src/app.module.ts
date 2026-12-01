import { Module } from '@nestjs/common';
import { BatchesModule } from './batches/batches.module.js';

@Module({
  imports: [BatchesModule],
})
export class AppModule {}
