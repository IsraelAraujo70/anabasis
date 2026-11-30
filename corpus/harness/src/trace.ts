import { mkdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
// The instrumentation `anabasis init` writes into a project, used as is: the
// corpus records its traces with the same file a user gets.
import { traceClient, traceRun } from '../../../crates/anabasis/assets/anabasis.trace.js';

export { traceRun };

/** Where the traces of a run of the corpus go; `global-setup` empties it. */
export const tracesDir = resolve(import.meta.dirname, '../../traces');

/** The trace of one corpus project: `traces/<case>/<variant>.jsonl`. */
export function tracePath(caseName: string, variant: string): string {
  return join(tracesDir, caseName, `${variant}.jsonl`);
}

/** `client`, recording every query into the project's trace for `anabasis conform`. */
export function traced<C extends object>(caseName: string, variant: string, client: C): C {
  const file = tracePath(caseName, variant);
  mkdirSync(dirname(file), { recursive: true });
  return traceClient(client, { file });
}
