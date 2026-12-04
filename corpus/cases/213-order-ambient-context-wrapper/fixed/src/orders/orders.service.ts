import { ConflictException, Injectable } from '@nestjs/common';
import { DbService } from '../database/db.service.js';
import { TxContext } from '../database/tx-context.js';
import { NotifierClient } from './notifier.client.js';
import { OrdersRepo } from './orders.repo.js';

@Injectable()
export class OrdersService {
  constructor(
    private readonly db: DbService,
    private readonly orders: OrdersRepo,
    private readonly notifier: NotifierClient,
  ) {}

  place(total: number) {
    return this.orders.create(total);
  }

  pay(id: string) {
    return this.db.runTransaction(async (tx) => {
      const { count } = await this.orders.markPaid(id, tx);
      if (count === 0) throw new ConflictException(`order ${id} is not PENDING`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'paid'));
    });
  }

  ship(id: string) {
    return this.db.runTransaction(async () => {
      const { count } = await this.orders.markShipped(id);
      if (count === 0) throw new ConflictException(`order ${id} is not PAID`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'shipped'));
    });
  }

  cancel(id: string) {
    return this.db.runTransaction(async () => {
      await this.orders.find(id);
      const { count } = await this.orders.markCancelled(id);
      if (count === 0) throw new ConflictException(`order ${id} cannot be cancelled`);
      TxContext.afterCommit(() => this.notifier.orderChanged(id, 'cancelled'));
    });
  }
}
