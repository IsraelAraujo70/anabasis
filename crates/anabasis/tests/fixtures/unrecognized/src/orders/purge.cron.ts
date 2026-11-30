import { Injectable } from '@nestjs/common';
import { Cron } from '@nestjs/schedule';
import { PrismaClient } from '../generated/prisma/client.js';

/** A client made at module level instead of injected. */
const db = new PrismaClient();

@Injectable()
export class PurgeCron {
  @Cron('*/5 * * * *')
  purge() {
    return db.order.updateMany({ where: { status: 'PENDING' }, data: { status: 'CANCELLED' } });
  }
}
