// Written by `anabasis init`; anabasis owns this file and rewrites it.
//
// Records what a test makes the database do, for `anabasis conform`, which
// checks that every recorded run is a behaviour of the model `anabasis check`
// builds. Use it in integration tests only:
//
//   const prisma = traceClient(new PrismaClient({ adapter }), { file: 'trace.jsonl' });
//   // hand `prisma` to the app instead of its own client, then:
//   await traceRun(() => orders.ship(id));
//
// Each line of the file is one event: a query when it returns (with its call
// stack, its transaction and what it found or changed), or the commit or
// rollback of a transaction. Stacks must point at the TypeScript sources
// (vitest does it; plain Node needs `--enable-source-maps`).

import { AsyncLocalStorage } from 'node:async_hooks';
import { appendFileSync } from 'node:fs';

/** The version of the trace format. */
const FORMAT = 1;

interface Scope {
  /** The run (`traceRun`) the code is in. */
  run?: number;
  /** The interactive transaction the code is in. */
  tx?: number;
  /** The stack of the `$transaction` call that opened it. */
  txSite?: string[];
  /** The stack of the call that made the query being sent. */
  site?: string[];
}

const scope = new AsyncLocalStorage<Scope>();
let runs = 0;
let txs = 0;

/** Runs `fn` as one run of an entry point: every query it makes belongs to that run. */
export function traceRun<T>(fn: () => T): T {
  runs += 1;
  return scope.run({ run: runs }, fn);
}

export interface TraceOptions {
  /** The JSONL file events are appended to. Defaults to `$ANABASIS_TRACE`. */
  file?: string;
}

/**
 * Returns `client` recording every query it runs, for `anabasis conform`.
 * Call it on the fully extended client: the recording extension must be the
 * last one added, so it sees a query return before any other extension
 * (such as one that holds the caller) does.
 */
export function traceClient<C extends object>(client: C, options: TraceOptions = {}): C {
  const file = options.file ?? process.env.ANABASIS_TRACE;
  if (!file) throw new Error('traceClient: pass { file } or set ANABASIS_TRACE');
  const write = (event: Record<string, unknown>) =>
    appendFileSync(file, `${JSON.stringify({ anabasis: FORMAT, ...event }, replacer)}\n`);
  const extensible = client as unknown as { $extends(extension: unknown): C };
  const extended = extensible.$extends({
    query: {
      async $allOperations(params: {
        model?: string;
        operation: string;
        args: unknown;
        query(args: unknown): Promise<unknown>;
      }): Promise<unknown> {
        const at = scope.getStore() ?? {};
        const base = {
          ev: 'query',
          run: at.run ?? null,
          tx: at.tx ?? null,
          model: params.model ?? null,
          op: params.operation,
          args: params.args ?? null,
          site: at.site ?? null,
          txSite: at.txSite ?? null,
        };
        try {
          const result = await params.query(params.args);
          write({ ...base, result: result ?? null });
          return result;
        } catch (error) {
          write({ ...base, error: describe(error) });
          throw error;
        }
      },
    },
  });
  return wrapClient(extended, write);
}

type Write = (event: Record<string, unknown>) => void;

const RAW = new Set(['$queryRaw', '$executeRaw', '$queryRawUnsafe', '$executeRawUnsafe']);

/** The client, recording the call site of each query and the transaction it runs in. */
function wrapClient<C extends object>(client: C, write: Write): C {
  return new Proxy(client, {
    get(target, key) {
      const value: unknown = Reflect.get(target, key, target);
      if (typeof key !== 'string') return value;
      if (typeof value === 'function') {
        const fn = value as (...args: unknown[]) => unknown;
        if (key === '$transaction') return transaction(target, fn, write);
        if (key === '$extends') return (...args: unknown[]) => wrapClient(fn.apply(target, args) as object, write);
        if (RAW.has(key)) return located(target, fn);
        return fn.bind(target);
      }
      // A model delegate: `prisma.order`.
      if (value && typeof value === 'object' && !key.startsWith('$') && !key.startsWith('_')) {
        return delegate(value);
      }
      return value;
    },
  });
}

function delegate(target: object): object {
  return new Proxy(target, {
    get(t, key) {
      const value: unknown = Reflect.get(t, key, t);
      return typeof value === 'function' ? located(t, value as (...args: unknown[]) => unknown) : value;
    },
  });
}

/**
 * `fn` on `self`, remembering the stack, run and transaction of each call:
 * Prisma sends a query only when its promise is awaited, which may happen
 * elsewhere (a caller awaiting the promise a service returned), where the
 * caller's frames, and the run, are gone.
 */
function located(self: object, fn: (...args: unknown[]) => unknown) {
  return (...args: unknown[]) => {
    const at: Scope = { ...scope.getStore(), site: stack() };
    const promise = fn.apply(self, args);
    if (promise && typeof promise === 'object' && typeof (promise as PromiseLike<unknown>).then === 'function') {
      // The query starts in the caller's scope; whoever awaits it goes on in
      // its own.
      const p = promise as Record<string, unknown>;
      const then = (promise as PromiseLike<unknown>).then;
      let started: Promise<unknown> | undefined;
      const start = () => (started ??= scope.run(at, () => Promise.resolve(then.call(promise))));
      p.then = (onFulfilled?: (v: unknown) => unknown, onRejected?: (e: unknown) => unknown) =>
        start().then(onFulfilled, onRejected);
      p.catch = (onRejected?: (e: unknown) => unknown) => start().catch(onRejected);
      p.finally = (onFinally?: () => void) => start().finally(onFinally);
    }
    return promise;
  };
}

/** `$transaction`: an interactive one gets an id, the stack of its call, and a commit or rollback event. */
function transaction(self: object, fn: (...args: unknown[]) => unknown, write: Write) {
  return (work: unknown, ...rest: unknown[]) => {
    if (typeof work !== 'function') return fn.call(self, work, ...rest);
    txs += 1;
    const tx = txs;
    const outer = scope.getStore() ?? {};
    const inner: Scope = { run: outer.run, tx, txSite: stack() };
    const callback = (client: object) => scope.run(inner, () => (work as (c: object) => unknown)(wrapClient(client, write)));
    return (fn.call(self, callback, ...rest) as Promise<unknown>).then(
      (result) => {
        write({ ev: 'commit', run: outer.run ?? null, tx });
        return result;
      },
      (error: unknown) => {
        write({ ev: 'rollback', run: outer.run ?? null, tx, error: describe(error) });
        throw error;
      },
    );
  };
}

/** The current stack, innermost frame first, as `file:line:column`. */
function stack(): string[] {
  const limit = Error.stackTraceLimit;
  Error.stackTraceLimit = 100;
  const text = new Error().stack ?? '';
  Error.stackTraceLimit = limit;
  const frames: string[] = [];
  for (const line of text.split('\n').slice(1)) {
    const match = /\(?((?:file:\/\/)?[^()\s]+:\d+:\d+)\)?\s*$/.exec(line.trim());
    if (match?.[1]) frames.push(match[1]);
  }
  return frames;
}

function describe(error: unknown) {
  if (error instanceof Error) {
    const code = (error as { code?: unknown }).code;
    return { name: error.constructor.name, code: typeof code === 'string' ? code : null, message: error.message };
  }
  return { name: typeof error, code: null, message: String(error) };
}

/** JSON for what Prisma returns: integers that do not fit a double, decimals and bytes as text. */
function replacer(this: Record<string, unknown>, key: string, value: unknown): unknown {
  if (typeof value === 'bigint') return value.toString();
  if (value instanceof Uint8Array) return Buffer.from(value).toString('base64');
  // A Decimal's `toJSON` runs before the replacer and may write `1e-7`: read
  // the value itself and write it in fixed notation.
  const raw = this[key];
  if (raw && typeof raw === 'object' && (raw as { constructor?: { name?: string } }).constructor?.name === 'Decimal') {
    return (raw as { toFixed(): string }).toFixed();
  }
  return value;
}
