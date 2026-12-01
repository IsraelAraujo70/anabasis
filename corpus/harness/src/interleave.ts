import { setTimeout as sleep } from 'node:timers/promises';
import { withServer } from './db.js';

/** One query a Prisma client ran: a model operation, or a raw query (no model). */
export interface QueryEvent {
  model?: string;
  operation: string;
  args: unknown;
}

export interface Pause {
  /** Resolves once the matching query has run and its caller is held. */
  readonly reached: Promise<void>;
  /** Lets the held caller continue. */
  release(): void;
  /**
   * Makes the held caller fail with `Crash`, as if its process died right
   * after the query: what the query did stays (committed, or rolled back
   * with its transaction), and nothing after it runs, as long as the code
   * under test does not catch the error (a `try` around the query would see
   * a thrown error, not a dead process).
   */
  crash(): void;
}

/**
 * What a crashed caller fails with (see `Pause.crash`). It carries the code
 * Postgres gives a session it terminates (`57P01`), as a run whose process
 * dies looks to the database: a failure the code does not show, which
 * `anabasis conform` leaves out with its transaction. Build the client as
 * every scenario does, `traced(..., client.$extends(interleaver.extension()))`:
 * the recorder then sees each query before the interleaver holds its caller,
 * so the trace has the query as it returned and `Crash` only on the
 * rollback. The other way round, the query itself would carry the error and
 * be left out although it ran.
 */
export class Crash extends Error {
  readonly code = '57P01';
  constructor() {
    super('the run died here (a crash forced by the scenario)');
  }
}

interface PendingPause {
  match: (event: QueryEvent) => boolean;
  arrived: () => void;
  gate: Promise<'release' | 'crash'>;
}

/**
 * Forces one interleaving of concurrent executions, with no hook in the code
 * under test: the Prisma client is extended so that a chosen query holds its
 * caller after it returns. A scenario starts execution A, waits for A to be
 * held right after a read, lets B run, and then releases A. That is the
 * counterexample a model checker prints, replayed against real Postgres.
 */
export class Interleaver {
  private readonly pending: PendingPause[] = [];

  /** The next query that matches holds its caller until `release()` or `crash()`. One-shot. */
  pauseAfter(match: (event: QueryEvent) => boolean): Pause {
    let arrived!: () => void;
    let open!: (how: 'release' | 'crash') => void;
    const reached = new Promise<void>((resolve) => (arrived = resolve));
    const gate = new Promise<'release' | 'crash'>((resolve) => (open = resolve));
    this.pending.push({ match, arrived, gate });
    return { reached, release: () => open('release'), crash: () => open('crash') };
  }

  /** Query extension for `client.$extends(...)`. It covers model operations and raw queries. */
  extension() {
    const take = (event: QueryEvent): PendingPause | undefined => {
      const index = this.pending.findIndex((p) => p.match(event));
      return index === -1 ? undefined : this.pending.splice(index, 1)[0];
    };
    return {
      query: {
        async $allOperations(params: {
          model?: string;
          operation: string;
          args: unknown;
          query(args: unknown): Promise<unknown>;
        }): Promise<unknown> {
          const result = await params.query(params.args);
          const pause = take({ model: params.model, operation: params.operation, args: params.args });
          if (pause) {
            pause.arrived();
            if ((await pause.gate) === 'crash') throw new Crash();
          }
          return result;
        },
      },
    };
  }
}

export const isQuery =
  (model: string, operation: string) =>
  (event: QueryEvent): boolean =>
    event.model === model && event.operation === operation;

/**
 * Waits until `execution` settles or some session on `database` is waiting for
 * a lock (a row lock from `FOR UPDATE`/`UPDATE`, or an advisory lock). Tells
 * which one happened, so a scenario can assert that a lock really serialized
 * two executions instead of trusting a sleep.
 */
export async function settledOrBlocked(
  execution: Promise<unknown>,
  database: string,
): Promise<'settled' | 'blocked'> {
  let settled = false;
  const done = execution.then(
    () => (settled = true),
    () => (settled = true),
  );
  return withServer(async (client) => {
    const deadline = Date.now() + 10_000;
    while (Date.now() < deadline) {
      await Promise.race([done, sleep(10)]);
      if (settled) return 'settled';
      const { rows } = await client.query<{ n: number }>(
        `SELECT count(*)::int AS n FROM pg_stat_activity WHERE datname = $1 AND wait_event_type = 'Lock'`,
        [database],
      );
      if ((rows[0]?.n ?? 0) > 0) return 'blocked';
    }
    throw new Error('execution neither settled nor blocked on a lock within 10 s');
  });
}

/** What an execution returned, or which error class it failed with (and the message, for diagnosis). */
export type Outcome<T> = { ok: true; value: T } | { ok: false; error: string; message: string };

export async function outcome<T>(execution: Promise<T>): Promise<Outcome<T>> {
  try {
    return { ok: true, value: await execution };
  } catch (error) {
    return error instanceof Error
      ? { ok: false, error: error.constructor.name, message: error.message }
      : { ok: false, error: typeof error, message: String(error) };
  }
}

/**
 * Waits until `execution` is held at `pause`. Fails right away, with what the
 * execution did, if it finishes without reaching the pause: a scenario that
 * never reaches its interleaving point proves nothing.
 */
export async function untilHeld(pause: Pause, execution: Promise<Outcome<unknown>>): Promise<void> {
  const first = await Promise.race([pause.reached.then(() => 'held' as const), execution]);
  if (first !== 'held') {
    throw new Error(`execution ended before reaching the pause: ${JSON.stringify(first)}`);
  }
}
