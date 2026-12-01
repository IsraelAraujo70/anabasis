import { Module } from '@nestjs/common';
import { WalletsModule } from './wallets/wallets.module.js';

@Module({
  imports: [WalletsModule],
})
export class AppModule {}
