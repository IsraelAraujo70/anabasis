import type { Order, OutboxMessage, Shipment } from './src/generated/prisma/client.js';
import { OrderPaidConsumer } from './src/shipping/order-paid.consumer.js';
import { delivers, outbox, promise, rows } from './anabasis.js';

// The consumer runs only for an `order.paid` row a committed transaction wrote,
// with that row's fields as the message, any number of times (at least once).
delivers(OrderPaidConsumer.prototype.onOrderPaid, outbox<OutboxMessage>((m) => m.topic === 'order.paid'));

promise<Order>('order-ships-once', (o) => rows<Shipment>((s) => s.orderId === o.id).count() <= 1);
