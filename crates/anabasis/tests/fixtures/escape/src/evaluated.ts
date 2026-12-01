import { OrderStatus } from './generated/prisma/enums.js';

/** Reaches its parameter through `eval`, which names nothing. */
export function evaluated(list: OrderStatus[]): boolean {
  return eval('list.push("DELIVERED") > 0');
}
