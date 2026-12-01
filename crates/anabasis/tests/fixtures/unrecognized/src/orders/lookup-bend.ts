import { OrderStatus } from '../generated/prisma/enums.js';
import { AFTER_PENDING } from './lookup-alias.js';

/** Changes `AFTER` through the alias another module exports. */
export function bendAfter(): void {
  AFTER_PENDING.unshift(OrderStatus.CANCELLED);
}
