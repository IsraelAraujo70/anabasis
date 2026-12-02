import type { OrderRepository } from '../repositories/order.repository.js';

export interface PaymentEvent {
  type: 'payment.succeeded' | 'payment.failed';
  orderId: string;
  paymentRef: string;
}

export class PaymentService {
  constructor(private readonly orders: OrderRepository) {}

  /** Whether the event changed the order. A retried delivery changes nothing. */
  async handle(event: PaymentEvent): Promise<boolean> {
    if (event.type !== 'payment.succeeded') return false;
    const marked = await this.orders.markPaid(event.orderId, event.paymentRef);
    return marked > 0;
  }
}
