import { OrdersService } from './orders/orders.service.js';
import { PrismaService } from './prisma.service.js';

/** Code that runs when the module loads. */
const service = new OrdersService(new PrismaService());

export const boot = service.setStatus('first', 'CANCELLED'); // uncovered: only

setInterval(() => service.setStatus('second', 'CANCELLED'), 60_000); // uncovered: only
