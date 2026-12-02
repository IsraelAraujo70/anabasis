import type { OrderRepository } from '../repositories/order.repository.js';

/** Unpaid orders are cancelled after this long. */
export const PAYMENT_WINDOW_MS = 30 * 60 * 1000;

export class ExpiryService {
  constructor(private readonly orders: OrderRepository) {}

  /** Cancels the orders still unpaid after the payment window; how many it cancelled. */
  async expireUnpaid(now = new Date()): Promise<number> {
    const cutoff = new Date(now.getTime() - PAYMENT_WINDOW_MS);
    const stale = await this.orders.findPendingBefore(cutoff);
    let cancelled = 0;
    for (const order of stale) {
      // Paid since the read: the payment won, leave the order alone.
      cancelled += await this.orders.cancelIfPending(order.id);
    }
    return cancelled;
  }
}
