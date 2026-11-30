import type { Order, OutboxMessage, Shipment } from './src/generated/prisma/client.js';
import { OrderPaidConsumer } from './src/shipping/order-paid.consumer.js';
import { promise } from './anabasis.js';

// Draft forms for #22 (declared delivery) and #40 (count over related rows),
// declared here until `anabasis init` writes them into anabasis.d.ts. Phase B
// of #45 moves them there and drops these lines.
interface Outbox<Row> {
  readonly row: Row;
}
declare function outbox<Row>(where: (row: Row) => boolean): Outbox<Row>;
declare function delivers<Row>(handler: (message: Row) => unknown, from: Outbox<Row>): void;
declare function count<Row>(where: (row: Row) => boolean): number;

// The consumer runs only for an `order.paid` row a committed transaction wrote,
// with that row's fields as the message, any number of times (at least once).
delivers(OrderPaidConsumer.prototype.onOrderPaid, outbox<OutboxMessage>((m) => m.topic === 'order.paid'));

promise<Order>('order-ships-once', (o) => count<Shipment>((s) => s.orderId === o.id) <= 1);
