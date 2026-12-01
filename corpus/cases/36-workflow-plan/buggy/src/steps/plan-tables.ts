import { StepStatus, StepType } from '../generated/prisma/enums.js';

/** How a worker says a step ended. */
export type Outcome = 'SUCCEEDED' | 'FAILED' | 'RETRY';

/** The status a step is left in, for each way it can end. */
export const OUTCOME_STATUS: Record<Outcome, StepStatus> = {
  SUCCEEDED: StepStatus.DONE,
  FAILED: StepStatus.FAILED,
  RETRY: StepStatus.PENDING,
};

/** For each step type, the steps that wait on it. Operations reads this table to plan capacity. */
export const NEXT_STEPS: Record<StepType, StepType[]> = {
  FETCH: [StepType.VALIDATE],
  VALIDATE: [StepType.PUBLISH, StepType.NOTIFY],
  PUBLISH: [],
  NOTIFY: [],
};
