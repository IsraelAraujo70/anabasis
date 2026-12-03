import { Module } from '@nestjs/common';
import { PrismaOrderStore } from './prisma-order.store.js';
import { ORDER_STORE } from './tokens.js';

@Module({
  providers: [
    PrismaOrderStore,
    { provide: 'PRIMARY_ORDER_STORE', useExisting: PrismaOrderStore },
    {
      provide: ORDER_STORE,
      useFactory: (store: PrismaOrderStore) => store,
      inject: ['PRIMARY_ORDER_STORE'],
    },
  ],
  exports: [ORDER_STORE],
})
export class OrderStorageModule {}

@Module({
  imports: [OrderStorageModule],
  exports: [OrderStorageModule],
})
export class OrderPersistenceModule {}
