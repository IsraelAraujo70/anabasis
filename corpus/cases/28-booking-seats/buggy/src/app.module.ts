import { Module } from '@nestjs/common';
import { HoldsModule } from './holds/holds.module.js';
import { ShowsModule } from './shows/shows.module.js';

@Module({
  imports: [ShowsModule, HoldsModule],
})
export class AppModule {}
