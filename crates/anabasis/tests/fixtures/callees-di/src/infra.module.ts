import { Module } from '@nestjs/common';
import { ALIAS_WORKER, SYMBOL_WORKER } from './tokens.js';
import { DoneWorker, FailWorker } from './workers.js';

@Module({
  providers: [
    { provide: 'INNER', useClass: FailWorker },
    { provide: ALIAS_WORKER, useExisting: 'INNER' },
    { provide: SYMBOL_WORKER, useClass: DoneWorker },
  ],
  exports: [SYMBOL_WORKER, ALIAS_WORKER],
})
export class StorageModule {}

@Module({
  imports: [StorageModule],
  exports: [StorageModule],
})
export class ReexportModule {}
