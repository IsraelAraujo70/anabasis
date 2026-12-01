import { OrderStatus } from './generated/prisma/enums.js';

/** Replaced by another module through `import()`. */
export const Loaded = {
  widen(list: OrderStatus[]): boolean {
    return list.length > 0;
  },
};
