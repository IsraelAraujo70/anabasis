import { Module } from '@nestjs/common';
import { DatabaseService } from './database.service.js';
import { ambientDb, Db } from './db.js';

@Module({
  providers: [DatabaseService, { provide: Db, useFactory: ambientDb, inject: [DatabaseService] }],
  exports: [DatabaseService, Db],
})
export class DatabaseModule {}
