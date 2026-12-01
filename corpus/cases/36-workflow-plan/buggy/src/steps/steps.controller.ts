import { Body, Controller, HttpCode, Param, Post } from '@nestjs/common';
import type { Outcome } from './plan-tables.js';
import { StepsService } from './steps.service.js';

interface FinishBody {
  outcome: Outcome;
}

@Controller()
export class StepsController {
  constructor(private readonly steps: StepsService) {}

  @Post('plans/:planId')
  startPlan(@Param('planId') planId: string) {
    return this.steps.startPlan(planId);
  }

  /** A worker takes a pending step. */
  @Post('steps/:id/claim')
  @HttpCode(204)
  async claim(@Param('id') id: string) {
    await this.steps.claim(id);
  }

  /** A worker reports how the step it took ended. */
  @Post('steps/:id/finish')
  @HttpCode(204)
  async finish(@Param('id') id: string, @Body() body: FinishBody) {
    await this.steps.finish(id, body.outcome);
  }
}
