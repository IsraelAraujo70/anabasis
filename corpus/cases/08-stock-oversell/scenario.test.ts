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
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { ProductsModule as BuggyProductsModule } from './buggy/src/products/products.module.js';
import { ProductsService as BuggyProductsService } from './buggy/src/products/products.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { ProductsModule as FixedProductsModule } from './fixed/src/products/products.module.js';
import { ProductsService as FixedProductsService } from './fixed/src/products/products.service.js';

const CASE = '08-stock-oversell';

async function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }).$extends(interleaver.extension()));
    const app = await compile({ imports: [BuggyProductsModule] }, BuggyPrismaService, prisma);
    return { app, products: app.get(BuggyProductsService) };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }).$extends(interleaver.extension()));
  const app = await compile({ imports: [FixedProductsModule] }, FixedPrismaService, prisma);
  return { app, products: app.get(FixedProductsService) };
}

// Interleaving: one reservation of the last unit reads the stock and is held
// right there; a second reservation of it runs to the end; then the first
// resumes. Nothing in the buggy twin keeps the second out between the first's
// read, test and decrement.
describe('two reservations of the last unit', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // A plain read takes no lock, and the decrement does not test again.
      secondWhileFirstHeld: 'settled',
      first: 'ok',
      second: 'ok',
      stock: -1,
    },
    {
      variant: 'fixed' as const,
      // The second takes the unit; the first's conditional decrement then
      // finds the filter false and changes nothing.
      secondWhileFirstHeld: 'settled',
      first: 'ConflictException',
      second: 'ok',
      stock: 0,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { app, products } = await boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const product = await traceRun(() => products.create(`sku-${crypto.randomUUID()}`, 1));

      const firstHasRead = interleaver.pauseAfter(isQuery('Product', 'findUniqueOrThrow'));
      const first = outcome<unknown>(traceRun(() => products.reserve(product.id, 1)));
      await untilHeld(firstHasRead, first);

      const second = outcome<unknown>(traceRun(() => products.reserve(product.id, 1)));
      const secondWhileFirstHeld = await settledOrBlocked(second, databaseName(CASE, variant));
      firstHasRead.release();

      const [a, b] = await Promise.all([first, second]);
      const [row] = await sql<{ stock: number }>`SELECT stock FROM "Product" WHERE id = ${product.id}`;
      expect({
        secondWhileFirstHeld,
        first: a.ok ? 'ok' : a.error,
        second: b.ok ? 'ok' : b.error,
        stock: row?.stock,
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes the fixed IR has no statement for: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
