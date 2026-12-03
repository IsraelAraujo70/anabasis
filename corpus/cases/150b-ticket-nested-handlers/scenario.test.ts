import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  Interleaver,
  isQuery,
  outcome,
  traced,
  traceRun,
  untilHeld,
} from '../../harness/src/index.js';
import { api as buggyApi } from './buggy/src/api.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { api as fixedApi } from './fixed/src/api.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';

const CASE = '150b-ticket-nested-handlers';

function boot(variant: 'buggy' | 'fixed', interleaver: Interleaver) {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const prisma = new BuggyClient({ adapter });
    const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as BuggyClient;
    return { prisma, db, api: buggyApi };
  }
  const prisma = new FixedClient({ adapter });
  const db = traced(CASE, variant, prisma.$extends(interleaver.extension())) as unknown as FixedClient;
  return { prisma, db, api: fixedApi };
}

describe('resolve races close on an in-progress ticket', () => {
  it.each([
    {
      variant: 'buggy' as const,
      resolved: 1,
      history: ['(new) -> OPEN', 'OPEN -> IN_PROGRESS', 'IN_PROGRESS -> CLOSED', 'CLOSED -> RESOLVED'],
    },
    {
      variant: 'fixed' as const,
      resolved: 0,
      history: ['(new) -> OPEN', 'OPEN -> IN_PROGRESS', 'IN_PROGRESS -> CLOSED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const interleaver = new Interleaver();
    const { prisma, db, api } = boot(variant, interleaver);
    const sql = await connectSql(CASE, variant);
    try {
      const ticket = await traceRun(() => api.tickets.lifecycle.open(db as never, 'printer jammed'));
      await traceRun(() => api.tickets.lifecycle.start(db as never, ticket.id));

      const read = interleaver.pauseAfter(isQuery('Ticket', 'findUnique'));
      const resolving = outcome(traceRun(() => api.tickets.lifecycle.resolve(db as never, ticket.id)));
      await untilHeld(read, resolving);

      await traceRun(() => api.tickets.lifecycle.close(db as never, ticket.id));
      read.release();

      const res = await resolving;
      expect({
        resolved: res.ok ? res.value : res.error,
        history: await history(sql, 'Ticket', ticket.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await prisma.$disconnect();
    }
  });
});

it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
