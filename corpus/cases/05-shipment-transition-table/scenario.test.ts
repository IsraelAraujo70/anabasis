import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { CarrierEventsProcessor as BuggyProcessor } from './buggy/src/shipments/carrier-events.processor.js';
import { SHIPMENT_PREDECESSORS } from './buggy/src/shipments/shipment-transitions.js';
import { ShipmentsController as BuggyShipments } from './buggy/src/shipments/shipments.controller.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { CarrierEventsProcessor as FixedProcessor } from './fixed/src/shipments/carrier-events.processor.js';
import { ShipmentsController as FixedShipments } from './fixed/src/shipments/shipments.controller.js';

const CASE = '05-shipment-transition-table';

// The shipments module registers a BullMQ queue, which needs Redis. The bug
// lives in how the worker handles a scan, so the scenario wires the worker
// and the controller directly and hands scans to the worker itself.
async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const app = await compile(
      { controllers: [BuggyShipments], providers: [BuggyPrismaService, BuggyProcessor] },
      BuggyPrismaService,
      traced(CASE, variant, new BuggyClient({ adapter })),
    );
    return { app, shipments: app.get(BuggyShipments), worker: app.get(BuggyProcessor) };
  }
  const app = await compile(
    { controllers: [FixedShipments], providers: [FixedPrismaService, FixedProcessor] },
    FixedPrismaService,
    traced(CASE, variant, new FixedClient({ adapter })),
  );
  return { app, shipments: app.get(FixedShipments), worker: app.get(FixedProcessor) };
}

/** Steps of a history that the code's own SHIPMENT_PREDECESSORS table does not allow. */
function offTable(steps: string[]): string[] {
  return steps.filter((step) => {
    const [from, to] = step.split(' -> ') as [string, keyof typeof SHIPMENT_PREDECESSORS];
    return from !== '(new)' && !SHIPMENT_PREDECESSORS[to].some((allowed) => allowed === from);
  });
}

// No race needed: the carrier skips the out-for-delivery scan, which carriers do.
describe('a parcel is delivered without an out-for-delivery scan', () => {
  it.each([
    {
      variant: 'buggy' as const,
      history: ['(new) -> LABEL_CREATED', 'LABEL_CREATED -> IN_TRANSIT', 'IN_TRANSIT -> DELIVERED'],
      offTable: ['IN_TRANSIT -> DELIVERED'],
    },
    {
      variant: 'fixed' as const,
      history: [
        '(new) -> LABEL_CREATED',
        'LABEL_CREATED -> IN_TRANSIT',
        'IN_TRANSIT -> OUT_FOR_DELIVERY',
        'OUT_FOR_DELIVERY -> DELIVERED',
      ],
      offTable: [],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, shipments, worker } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const trackingCode = `TRK-${crypto.randomUUID()}`;
      const shipment = await traceRun(() => shipments.create({ orderRef: 'order-7', trackingCode }));
      await traceRun(() => worker.handle({ type: 'picked_up', trackingCode }));
      await traceRun(() => worker.handle({ type: 'delivered', trackingCode }));

      const steps = await history(sql, 'Shipment', shipment.id);
      expect({ history: steps, offTable: offTable(steps) }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes the fixed IR has no statement for: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
