import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  type Sql,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { PrismaService as BuggyPrismaService } from './buggy/src/prisma/prisma.service.js';
import { StepsModule as BuggyStepsModule } from './buggy/src/steps/steps.module.js';
import { StepsService as BuggyStepsService } from './buggy/src/steps/steps.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { PrismaService as FixedPrismaService } from './fixed/src/prisma/prisma.service.js';
import { StepsModule as FixedStepsModule } from './fixed/src/steps/steps.module.js';
import { StepsService as FixedStepsService } from './fixed/src/steps/steps.service.js';

const CASE = '36-workflow-plan';

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  if (variant === 'buggy') {
    const app = await compile(
      { imports: [BuggyStepsModule] },
      BuggyPrismaService,
      traced(CASE, variant, new BuggyClient({ adapter })),
    );
    return { app, steps: app.get(BuggyStepsService) };
  }
  const app = await compile(
    { imports: [FixedStepsModule] },
    FixedPrismaService,
    traced(CASE, variant, new FixedClient({ adapter })),
  );
  return { app, steps: app.get(FixedStepsService) };
}

interface StepRow {
  type: string;
  status: string;
  prerequisite: string | null;
  dependentsCreated: number;
}

/** Every step of a plan as Postgres stored it, in the order they were created. */
async function plan(sql: Sql, planId: string): Promise<StepRow[]> {
  return sql<StepRow>`
    SELECT s.type::text AS type, s.status::text AS status, p.type::text AS prerequisite,
           s."dependentsCreated" AS "dependentsCreated"
    FROM "Step" s LEFT JOIN "Step" p ON p.id = s."prerequisiteId"
    WHERE s."planId" = ${planId}
    ORDER BY s."createdAt", s.type`;
}

/**
 * The whole promise, over two rows: the steps whose prerequisite is not DONE.
 * The model cannot state it before #39 and #40; this is where it is checked.
 */
async function waitingOnUnfinished(sql: Sql, planId: string): Promise<string[]> {
  const rows = await sql<{ type: string }>`
    SELECT s.type::text AS type
    FROM "Step" s JOIN "Step" p ON p.id = s."prerequisiteId"
    WHERE s."planId" = ${planId} AND p.status <> 'DONE'
    ORDER BY s.type`;
  return rows.map((r) => r.type);
}

// No race needed: a worker reports that a step failed, which workers do.
describe('the first step of a plan fails', () => {
  it.each([
    {
      variant: 'buggy' as const,
      // VALIDATE exists although FETCH failed: a worker can claim it.
      steps: [
        { type: 'FETCH', status: 'FAILED', prerequisite: null, dependentsCreated: 1 },
        { type: 'VALIDATE', status: 'PENDING', prerequisite: 'FETCH', dependentsCreated: 0 },
      ],
      waitingOnUnfinished: ['VALIDATE'],
      fetchHistory: ['(new) -> PENDING', 'PENDING -> RUNNING', 'RUNNING -> FAILED'],
    },
    {
      variant: 'fixed' as const,
      steps: [{ type: 'FETCH', status: 'FAILED', prerequisite: null, dependentsCreated: 0 }],
      waitingOnUnfinished: [],
      fetchHistory: ['(new) -> PENDING', 'PENDING -> RUNNING', 'RUNNING -> FAILED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, steps } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const planId = `plan-${crypto.randomUUID()}`;
      const fetch = await traceRun(() => steps.startPlan(planId));
      await traceRun(() => steps.claim(fetch.id));
      await traceRun(() => steps.finish(fetch.id, 'FAILED'));

      expect({
        steps: await plan(sql, planId),
        waitingOnUnfinished: await waitingOnUnfinished(sql, planId),
        fetchHistory: await history(sql, 'Step', fetch.id),
      }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// A retry puts the step back to PENDING; the buggy twin lays out the next
// steps on every attempt, so a step retried once and then done waits twice.
describe('a step is retried, then succeeds', () => {
  it.each([
    {
      variant: 'buggy' as const,
      steps: [
        { type: 'FETCH', status: 'DONE', prerequisite: null, dependentsCreated: 1 },
        { type: 'VALIDATE', status: 'PENDING', prerequisite: 'FETCH', dependentsCreated: 0 },
        { type: 'VALIDATE', status: 'PENDING', prerequisite: 'FETCH', dependentsCreated: 0 },
      ],
      // Right after the retry, before FETCH is DONE.
      waitingAfterRetry: ['VALIDATE'],
    },
    {
      variant: 'fixed' as const,
      steps: [
        { type: 'FETCH', status: 'DONE', prerequisite: null, dependentsCreated: 1 },
        { type: 'VALIDATE', status: 'PENDING', prerequisite: 'FETCH', dependentsCreated: 0 },
      ],
      waitingAfterRetry: [],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, steps } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const planId = `plan-${crypto.randomUUID()}`;
      const fetch = await traceRun(() => steps.startPlan(planId));
      await traceRun(() => steps.claim(fetch.id));
      await traceRun(() => steps.finish(fetch.id, 'RETRY'));
      const waitingAfterRetry = await waitingOnUnfinished(sql, planId);
      await traceRun(() => steps.claim(fetch.id));
      await traceRun(() => steps.finish(fetch.id, 'SUCCEEDED'));

      expect({ steps: await plan(sql, planId), waitingAfterRetry }).toEqual(expected);
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// Both twins grow a plan the same way when every step succeeds: NEXT_STEPS
// gives VALIDATE two steps, and the loop creates both.
describe('every step succeeds', () => {
  it.each(['buggy' as const, 'fixed' as const])('%s', async (variant) => {
    const { app, steps } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const planId = `plan-${crypto.randomUUID()}`;
      const fetch = await traceRun(() => steps.startPlan(planId));
      await traceRun(() => steps.claim(fetch.id));
      await traceRun(() => steps.finish(fetch.id, 'SUCCEEDED'));
      const [, validate] = await sql<{ id: string }>`
        SELECT id FROM "Step" WHERE "planId" = ${planId} ORDER BY "createdAt"`;
      await traceRun(() => steps.claim(validate!.id));
      await traceRun(() => steps.finish(validate!.id, 'SUCCEEDED'));

      expect({
        steps: await plan(sql, planId),
        waitingOnUnfinished: await waitingOnUnfinished(sql, planId),
      }).toEqual({
        steps: [
          { type: 'FETCH', status: 'DONE', prerequisite: null, dependentsCreated: 1 },
          { type: 'VALIDATE', status: 'DONE', prerequisite: 'FETCH', dependentsCreated: 2 },
          { type: 'PUBLISH', status: 'PENDING', prerequisite: 'VALIDATE', dependentsCreated: 0 },
          { type: 'NOTIFY', status: 'PENDING', prerequisite: 'VALIDATE', dependentsCreated: 0 },
        ],
        waitingOnUnfinished: [],
      });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it where a failed step counts a
// dependent the fixed model never creates.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
