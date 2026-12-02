import type { PrismaClient } from './generated/prisma/client.js';
import { OrderRepository } from './repositories/order.repository.js';
import { ExpiryService } from './services/expiry.service.js';
import { OrderService } from './services/order.service.js';
import { PaymentService } from './services/payment.service.js';

export interface Services {
  orders: OrderService;
  payments: PaymentService;
  expiry: ExpiryService;
}

/** Wires the app by hand: one repository, shared by the services. */
export function buildServices(db: PrismaClient): Services {
  const orders = new OrderRepository(db);
  return {
    orders: new OrderService(orders),
    payments: new PaymentService(orders),
    expiry: new ExpiryService(orders),
  };
}
