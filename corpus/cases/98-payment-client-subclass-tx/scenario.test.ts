import { PrismaPg } from '@prisma/adapter-pg';
import { describe, expect, it } from 'vitest';
import {
  compile,
  connectSql,
  databaseUrl,
  expectConformance,
  history,
  outcome,
  traced,
  traceRun,
} from '../../harness/src/index.js';
import { DatabaseService as BuggyDatabaseService } from './buggy/src/database/database.service.js';
import { PrismaClient as BuggyClient } from './buggy/src/generated/prisma/client.js';
import { GatewayClient as BuggyGateway } from './buggy/src/payments/gateway.client.js';
import { PaymentsController as BuggyPaymentsController } from './buggy/src/payments/payments.controller.js';
import { PaymentsModule as BuggyPaymentsModule } from './buggy/src/payments/payments.module.js';
import { DatabaseService as FixedDatabaseService } from './fixed/src/database/database.service.js';
import { PrismaClient as FixedClient } from './fixed/src/generated/prisma/client.js';
import { GatewayClient as FixedGateway } from './fixed/src/payments/gateway.client.js';
import { PaymentsController as FixedPaymentsController } from './fixed/src/payments/payments.controller.js';
import { PaymentsModule as FixedPaymentsModule } from './fixed/src/payments/payments.module.js';

const CASE = '98-payment-client-subclass-tx';

/**
 * The traced client, with the methods `DatabaseService` declares on top of
 * `PrismaClient` (`runTransaction`, `afterCommit`): the app's own code runs,
 * on a client whose queries the trace records. `this` is the traced client.
 */
function asDatabaseService<C extends object>(client: C, service: { prototype: object }): C {
  const own = new Set(Object.getOwnPropertyNames(service.prototype).filter((k) => k !== 'constructor'));
  const proxy: C = new Proxy(client, {
    get(target, key) {
      if (typeof key === 'string' && own.has(key)) {
        const method = Reflect.get(service.prototype, key) as (...args: unknown[]) => unknown;
        return method.bind(proxy);
      }
      return Reflect.get(target, key);
    },
  });
  return proxy;
}

/** The card gateway, replaced. While `holdVoids` is on, a void waits for `releaseVoids`. */
class FakeGateway {
  calls: string[] = [];
  voidStarted: Promise<void> = Promise.resolve();
  private gate: Promise<void> = Promise.resolve();
  private open: () => void = () => undefined;
  private started: () => void = () => undefined;

  holdVoids(): void {
    this.gate = new Promise((resolve) => (this.open = resolve));
    this.voidStarted = new Promise((resolve) => (this.started = resolve));
  }

  releaseVoids(): void {
    this.open();
  }

  async capture(gatewayRef: string): Promise<void> {
    this.calls.push(`capture ${gatewayRef}`);
  }

  async void(gatewayRef: string): Promise<void> {
    this.calls.push(`void ${gatewayRef}`);
    this.started();
    await this.gate;
  }

  async refund(gatewayRef: string): Promise<void> {
    this.calls.push(`refund ${gatewayRef}`);
  }
}

async function boot(variant: 'buggy' | 'fixed') {
  const adapter = new PrismaPg({ connectionString: databaseUrl(CASE, variant) });
  const gateway = new FakeGateway();
  if (variant === 'buggy') {
    const prisma = asDatabaseService(traced(CASE, variant, new BuggyClient({ adapter })), BuggyDatabaseService);
    const app = await compile({ imports: [BuggyPaymentsModule] }, BuggyDatabaseService, prisma, [[BuggyGateway, gateway]]);
    return { app, gateway, payments: app.get(BuggyPaymentsController) };
  }
  const prisma = asDatabaseService(traced(CASE, variant, new FixedClient({ adapter })), FixedDatabaseService);
  const app = await compile({ imports: [FixedPaymentsModule] }, FixedDatabaseService, prisma, [[FixedGateway, gateway]]);
  return { app, gateway, payments: app.get(FixedPaymentsController) };
}

// No race: the after-commit hooks run, in both twins.
describe('a void with nothing in between', () => {
  it.each([{ variant: 'buggy' as const }, { variant: 'fixed' as const }])('$variant', async ({ variant }) => {
    const { app, gateway, payments } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const ref = `auth_${crypto.randomUUID()}`;
      const payment = await traceRun(() => payments.authorize({ amount: 2500, gatewayRef: ref }));
      await traceRun(() => payments.void(payment.id));
      expect({ calls: gateway.calls, history: await history(sql, 'Payment', payment.id) }).toEqual({
        calls: [`void ${ref}`],
        history: ['(new) -> AUTHORIZED', 'AUTHORIZED -> VOIDED'],
      });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// The void's transaction commits, and its after-commit hook calls the
// gateway, which the scenario holds; a capture runs meanwhile. In the buggy
// twin the void wrote nothing before the commit: the capture finds the
// payment AUTHORIZED and takes the money, then the hook marks it VOIDED. In
// the fixed twin the void wrote VOIDED under the lock: the capture is refused.
describe('a capture lands while the void is at the gateway', () => {
  it.each([
    {
      variant: 'buggy' as const,
      captured: 'ok',
      history: ['(new) -> AUTHORIZED', 'AUTHORIZED -> CAPTURED', 'CAPTURED -> VOIDED'],
    },
    {
      variant: 'fixed' as const,
      captured: 'ConflictException',
      history: ['(new) -> AUTHORIZED', 'AUTHORIZED -> VOIDED'],
    },
  ])('$variant', async ({ variant, ...expected }) => {
    const { app, gateway, payments } = await boot(variant);
    const sql = await connectSql(CASE, variant);
    try {
      const payment = await traceRun(() => payments.authorize({ amount: 4200, gatewayRef: `auth_${crypto.randomUUID()}` }));
      gateway.holdVoids();
      const voided = outcome(traceRun(() => payments.void(payment.id)));
      await gateway.voidStarted;
      const captured = await outcome(traceRun(() => payments.capture(payment.id)));
      gateway.releaseVoids();
      const v = await voided;
      expect({
        voided: v.ok ? 'ok' : v.error,
        captured: captured.ok ? 'ok' : captured.error,
        history: await history(sql, 'Payment', payment.id),
      }).toEqual({ voided: 'ok', ...expected });
    } finally {
      await sql.end();
      await app.close();
    }
  });
});

// M5: both traces conform to their own twin's models; the buggy run, read
// against the fixed twin's model, leaves it: the fixed model writes VOIDED
// (the same repository line) inside the transaction, not after it.
it('the traces conform to the models', () => expectConformance(CASE, 'leaves'));
