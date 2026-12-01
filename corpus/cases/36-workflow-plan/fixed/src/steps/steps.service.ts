import { ConflictException, Injectable } from '@nestjs/common';
import { StepStatus, StepType } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { NEXT_STEPS, OUTCOME_STATUS, type Outcome } from './plan-tables.js';

@Injectable()
export class StepsService {
  constructor(private readonly prisma: PrismaService) {}

  /** A plan starts with one FETCH step; the rest grows from NEXT_STEPS. */
  startPlan(planId: string) {
    return this.prisma.step.create({ data: { planId, type: StepType.FETCH } });
  }

  async claim(id: string) {
    const { count } = await this.prisma.step.updateMany({
      where: { id, status: StepStatus.PENDING },
      data: { status: StepStatus.RUNNING },
    });
    if (count === 0) {
      throw new ConflictException(`step ${id} is not pending`);
    }
  }

  /** Records how a running step ended and creates the steps that wait on it. */
  finish(id: string, outcome: Outcome) {
    return this.prisma.$transaction(async (tx) => {
      const step = await tx.step.findUniqueOrThrow({ where: { id } });
      const status = OUTCOME_STATUS[outcome];
      // The steps that wait on this one exist only once it is DONE: a failed
      // or retried step grows nothing.
      const next = status === StepStatus.DONE ? NEXT_STEPS[step.type] : [];
      const { count } = await tx.step.updateMany({
        where: { id, status: StepStatus.RUNNING },
        data: { status, dependentsCreated: next.length },
      });
      if (count === 0) {
        throw new ConflictException(`step ${id} is not running`);
      }
      for (const type of next) {
        await tx.step.create({ data: { planId: step.planId, type, prerequisiteId: id } });
      }
    });
  }
}
