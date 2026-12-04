import { ValidationPipe } from '@nestjs/common';
import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { OrdersController as BuggyOrders } from './buggy/src/orders/orders.controller.js';
import {
  ConfirmOrderItemsDto as BuggyConfirmDto,
  CreateOrderDto as BuggyCreateOrderDto,
} from './buggy/src/orders/orders.dto.js';
import { OrdersModule as BuggyOrdersModule } from './buggy/src/orders/orders.module.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { OrdersController as FixedOrders } from './fixed/src/orders/orders.controller.js';
import {
  ConfirmOrderItemsDto as FixedConfirmDto,
  CreateOrderDto as FixedCreateOrderDto,
} from './fixed/src/orders/orders.dto.js';
import { OrdersModule as FixedOrdersModule } from './fixed/src/orders/orders.module.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';

const CASE = '57-order-dto-nested-write';

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = traced(CASE, variant, new BuggyClient({ adapter }));
    const app = await compile({ imports: [BuggyOrdersModule] }, BuggyPrismaService, prisma);
    return {
      app,
      orders: app.get(BuggyOrders),
      CreateDto: BuggyCreateOrderDto,
      ConfirmDto: BuggyConfirmDto,
    };
  }
  const prisma = traced(CASE, variant, new FixedClient({ adapter }));
  const app = await compile({ imports: [FixedOrdersModule] }, FixedPrismaService, prisma);
  return {
    app,
    orders: app.get(FixedOrders),
    CreateDto: FixedCreateOrderDto,
    ConfirmDto: FixedConfirmDto,
  };
}

// Both twins run the exact same `ValidationPipe({ whitelist: true })` (matching
// `src/main.ts`) and receive the exact same request payloads carrying an extra
// `inventory` relation key.
// - In `buggy`, `CreateOrderItemDto` and `UpdateOrderItemPatchDto` declare
//   `inventory`, so the extra relation key passes through to Prisma: creating a
//   negative-stock `Inventory` row on `create` and overwriting an existing
//   `Inventory` row's `available` to `-1` on `confirmWithItems`.
// - In `fixed`, neither DTO declares `inventory`, so `ValidationPipe` strips
//   the extra key before Prisma runs: zero rogue negative-stock rows are
//   created and the existing `Inventory` row keeps `available = 1`.
describe('nested write through DTO spread with extra relation key under ValidationPipe({ whitelist: true })', () => {
  it.each([
    {
      variant: 'buggy' as const,
      rogueNegativeInventoryRows: 1,
      availableAfterConfirm: -1,
      quickItems: 1,
    },
    {
      variant: 'fixed' as const,
      rogueNegativeInventoryRows: 0,
      availableAfterConfirm: 1,
      quickItems: 1,
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, orders, CreateDto, ConfirmDto } = await boot(variant);
    const pipe = new ValidationPipe({ whitelist: true });
    const sql = await connectSql(CASE, variant);
    try {
      // Seed an Inventory row with available = 1 through normal routes.
      const inv = await traceRun(() => orders.createInventory({ sku: 'WIDGET-1' }));
      await traceRun(() => orders.restock(inv.id));

      // 1. Send POST /orders with an extra nested `inventory` relation key.
      const createDto = (await pipe.transform(
        {
          customerId: 'customer-1',
          totalCents: 4200,
          items: [
            {
              sku: 'WIDGET-1',
              quantity: 2,
              inventory: { create: { sku: 'ROGUE', available: -5 } },
            },
          ],
        },
        { type: 'body', metatype: CreateDto },
      )) as InstanceType<typeof CreateDto>;
      const order = await traceRun(() => orders.create(createDto));

      // 2. Link the order item to `inv` and send PATCH /orders/:id/confirm
      //    with an extra nested `inventory: { update: { available: -1 } }` key.
      const itemId = order.items[0].id;
      await sql`UPDATE "OrderItem" SET "inventoryId" = ${inv.id} WHERE id = ${itemId}`;

      const confirmDto = (await pipe.transform(
        {
          items: [
            {
              id: itemId,
              patch: {
                quantity: 3,
                inventory: { update: { available: -1 } },
              },
            },
          ],
        },
        { type: 'body', metatype: ConfirmDto },
      )) as InstanceType<typeof ConfirmDto>;
      await traceRun(() => orders.confirmWithItems(order.id, confirmDto));

      // 3. Exercise the internal scalar domain model path (`OrderItemDraft`).
      const quickOrder = await traceRun(() =>
        orders.createQuick({
          customerId: 'customer-2',
          totalCents: 1500,
          sku: 'GADGET-2',
          quantity: 1,
        }),
      );

      const rogueRows = await sql<{ count: string }>`
        SELECT COUNT(*)::text AS count FROM "Inventory" WHERE sku = 'ROGUE' AND available < 0
      `;
      const [invRow] = await sql<{ available: number }>`
        SELECT available FROM "Inventory" WHERE id = ${inv.id}
      `;
      expect({
        rogueNegativeInventoryRows: Number(rogueRows[0].count),
        availableAfterConfirm: invRow.available,
        quickItems: quickOrder.items.length,
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy trace, read
// against the fixed twin's model, conforms on Order's transitions (Prisma's
// nested write on Inventory happens inside Order.create/Order.update).
it('the traces conform to the models', () => expectConformance(CASE, 'conforms'));
