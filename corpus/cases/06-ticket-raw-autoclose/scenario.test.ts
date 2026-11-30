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
  type Sql,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { AutoCloseCron as BuggyCron } from './buggy/src/tickets/auto-close.cron.js';
import { TicketsModule as BuggyTicketsModule } from './buggy/src/tickets/tickets.module.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { AutoCloseCron as FixedCron } from './fixed/src/tickets/auto-close.cron.js';
import { TicketsModule as FixedTicketsModule } from './fixed/src/tickets/tickets.module.js';

const CASE = '06-ticket-raw-autoclose';

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const app = await compile({ imports: [BuggyTicketsModule] }, BuggyPrismaService, traced(CASE, variant, new BuggyClient({ adapter })));
    return { app, cron: app.get(BuggyCron) };
  }
  const app = await compile({ imports: [FixedTicketsModule] }, FixedPrismaService, traced(CASE, variant, new FixedClient({ adapter })));
  return { app, cron: app.get(FixedCron) };
}

/** A ticket nobody has touched for eight days. */
async function idleTicket(sql: Sql, status: string): Promise<string> {
  const [ticket] = await sql<{ id: string }>`
    INSERT INTO "Ticket" (id, subject, requester, status, "updatedAt")
    VALUES (gen_random_uuid(), 'help', 'r@example.com', ${status}::"TicketStatus", now() - interval '8 days')
    RETURNING id`;
  return ticket?.id ?? '';
}

// No race needed: the hourly cron runs over idle tickets in every status.
// Its raw UPDATE has no status filter, so on the buggy twin it closes spam
// (a terminal status) and tickets still waiting on an agent.
describe('the auto-close cron runs over week-old tickets', () => {
  it.each([
    {
      variant: 'buggy' as const,
      histories: {
        SPAM: ['(new) -> SPAM', 'SPAM -> CLOSED'],
        OPEN: ['(new) -> OPEN', 'OPEN -> CLOSED'],
        WAITING_ON_CUSTOMER: ['(new) -> WAITING_ON_CUSTOMER', 'WAITING_ON_CUSTOMER -> CLOSED'],
      },
    },
    {
      variant: 'fixed' as const,
      histories: {
        SPAM: ['(new) -> SPAM'],
        OPEN: ['(new) -> OPEN'],
        WAITING_ON_CUSTOMER: ['(new) -> WAITING_ON_CUSTOMER', 'WAITING_ON_CUSTOMER -> CLOSED'],
      },
    },
  ])('$variant', async ({ variant, histories }) => {
    const { app, cron } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const ids = {
        SPAM: await idleTicket(sql, 'SPAM'),
        OPEN: await idleTicket(sql, 'OPEN'),
        WAITING_ON_CUSTOMER: await idleTicket(sql, 'WAITING_ON_CUSTOMER'),
      };
      await traceRun(() => cron.closeIdleTickets());

      expect({
        SPAM: await history(sql, 'Ticket', ids.SPAM),
        OPEN: await history(sql, 'Ticket', ids.OPEN),
        WAITING_ON_CUSTOMER: await history(sql, 'Ticket', ids.WAITING_ON_CUSTOMER),
      }).toEqual(histories);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, has writes the fixed IR has no statement for: the fix moved them.
it('the traces conform to the models', () => expectConformance(CASE, 'outside'));
