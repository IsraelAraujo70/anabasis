import type { Step } from './src/generated/prisma/client.js';
import { StepStatus } from './src/generated/prisma/enums.js';
import { promise } from './anabasis.js';

// The part of "a step exists only after its prerequisite is DONE" that one row
// can state: a step that did not finish DONE has created no dependents. The
// whole promise, over the dependent rows themselves, waits on #39 and #40.
promise<Step>('no-dependents-before-done', (s) => s.status === StepStatus.DONE || s.dependentsCreated === 0);
