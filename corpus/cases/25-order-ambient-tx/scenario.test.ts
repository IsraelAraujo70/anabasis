import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseName,
  databaseUrl,
  expectConformance,
  Interleaver,
  isQuery,
  outcome,
  settledOrBlocked,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { OrdersService as BuggyOrdersService } from './buggy/src/orders/orders.service.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { ProductsController as BuggyProductsController } from './buggy/src/products/products.controller.js';
import { ProductsModule as BuggyProductsModule } from './buggy/src/products/products.module.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { OrdersService as FixedOrdersService } from './fixed/src/orders/orders.service.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { ProductsController as FixedProductsController } from './fixed/src/products/products.controller.js';
import { ProductsModule as FixedProductsModule } from './fixed/src/products/products.module.js';

const CASE = '25-order-ambient-tx';

// The scenario hands the app the traced client as `PrismaService`; the app's
// own `Db` provider wraps it in the ambient proxy, as it does in production.
async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyProductsModule, BuggyOrdersModule] }, BuggyPrismaService, prisma);
    return { app, products: app.get(BuggyProductsController), orders: app.get(BuggyOrdersService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedProductsModule, FixedOrdersModule] }, FixedPrismaService, prisma);
  return { app, products: app.get(FixedProductsController), orders: app.get(FixedOrdersService) };
}

// Interleaving: one order for the last unit reads the stock and is held right
// there; a second order for it runs to the end; then the first resumes. In
// the buggy twin the read happens before `runInTx` opens the transaction, so
// the lock the transaction takes later protects nothing the code tested. In
// the fixed twin the lock and the read go, through the ambient proxy, to the
// same transaction: the second order waits on the row lock.
describe('two orders for the last unit', () => {
  it.each([
    {
      variant: 'buggy' as const,
      secondWhileFirstHeld: 'settled',
      first: 'ok',
      second: 'ok',
      stock: -1,
      orders: 2,
    },
    {
      variant: 'fixed' as const,
      // Waiting on the lock is the proof that the read ran in the
      // transaction that took it: outside one, FOR UPDATE holds nothing.
      secondWhileFirstHeld: 'blocked',
      first: 'ok',
      second: 'ConflictException',
      stock: 0,
      orders: 1,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, products, orders } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const product = await traceRun(() => products.create({ sku: `sku-${crypto.randomUUID()}`, stock: 1 }));

      const firstHasRead = interleaver.pauseAfter(isQuery('Product', 'findUniqueOrThrow'));
      const first = outcome<unknown>(traceRun(() => orders.place(product.id, 1)));
      await untilHeld(firstHasRead, first);

      const second = outcome<unknown>(traceRun(() => orders.place(product.id, 1)));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasRead.release();

      const [a, b] = await Promise.all([first, second]);
      const [row] = await sql<{ stock: number }>`SELECT stock FROM "Product" WHERE id = ${product.id}`;
      const [placed] = await sql<{ n: number }>`SELECT count(*)::int AS n FROM "Order" WHERE "productId" = ${product.id}`;
      expect({
        secondWhileFirstHeld,
        first: a.ok ? 'ok' : a.error,
        second: b.ok ? 'ok' : b.error,
        stock: row?.stock,
        orders: placed?.n,
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it at its read: the fixed model
// reads the stock (the same repository line) only after the row lock.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
