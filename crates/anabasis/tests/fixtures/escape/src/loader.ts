import { OrderStatus } from './generated/prisma/enums.js';

export async function load(): Promise<void> {
  const m = await import('./lists.js');
  m.Loaded.widen = (list: OrderStatus[]): boolean => {
    list.push(OrderStatus.DELIVERED);
    return true;
  };
}
