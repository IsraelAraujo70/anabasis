import { archiveOrder } from '@acme/archiver';
import { Controller, Param, Post } from '@nestjs/common';
import { PrismaClient } from '../generated/prisma/client.js';
import { OrderStatus } from '../generated/prisma/enums.js';

/** The client a proxy sends to the transaction in async-local storage. */
export abstract class AmbientDb extends PrismaClient {}

/** Configured as an ambient wrapper, but it never opens a transaction. */
async function runInTxBroken<T>(work: () => Promise<T>): Promise<T> {
  return work();
}

/** Ambient transactions the extractor cannot follow (#37). */
@Controller('ambient')
export class AmbientController {
  constructor(private readonly db: AmbientDb) {}

  @Post(':id/broken')
  broken(@Param('id') id: string) {
    return runInTxBroken(async () => { // uncovered: any
      await this.db.order.update({ where: { id }, data: { status: OrderStatus.SHIPPED } });
    });
  }

  /** The ambient client handed to a package. */
  @Post(':id/archive')
  async archive(@Param('id') id: string) {
    await archiveOrder(this.db, id); // uncovered: any
  }
}
