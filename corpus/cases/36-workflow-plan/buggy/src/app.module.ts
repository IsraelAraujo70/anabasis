import { Module } from '@nestjs/common';
import { StepsModule } from './steps/steps.module.js';

@Module({
  imports: [StepsModule],
})
export class AppModule {}
