import type { Job } from './src/generated/prisma/client.js';
import { GeocoderClient } from './src/jobs/geocoder.client.js';
import { promise } from './anabasis.js';

// Draft form for #45 (calls to an outside API counted as events), declared
// here until `anabasis init` writes it into anabasis.d.ts. Phase B of #45
// moves it there and drops this line. `calls(fn, where)` is how many calls to
// `fn` so far had an argument for which `where` holds.
declare function calls<Arg>(fn: (arg: Arg) => unknown, where: (arg: Arg) => boolean): number;

promise<Job>('one-paid-call-per-attempt', (j) =>
  calls(GeocoderClient.prototype.geocode, (c) => c.jobId === j.id && c.attempt === j.attempts) <= 1);
