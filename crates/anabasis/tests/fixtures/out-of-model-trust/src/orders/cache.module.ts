import { Module } from '@nestjs/common';
import Redis from 'ioredis';

export const CACHE_CLIENT = 'CACHE_CLIENT';

@Module({
  providers: [
    {
      provide: CACHE_CLIENT,
      useFactory: () => new Redis({ lazyConnect: true }),
    },
  ],
  exports: [CACHE_CLIENT],
})
export class CacheModule {}
