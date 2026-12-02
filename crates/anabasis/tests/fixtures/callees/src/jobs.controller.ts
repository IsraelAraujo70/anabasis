import { Body, Controller, Param, Post } from '@nestjs/common';
import type { JobKind } from './generated/prisma/enums.js';
import { FINISHERS } from './finishers.js';
import { PrismaService } from './prisma.service.js';
import { DoneWorker, FailWorker } from './workers.js';

@Controller('jobs')
export class JobsController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly done: DoneWorker,
    private readonly fail: FailWorker,
  ) {}

  @Post(':id/ternary')
  ternary(@Param('id') id: string, @Body() body: { ok: boolean }) {
    const worker = body.ok ? this.done : this.fail;
    return worker.finish(id);
  }

  @Post(':id/coalesce')
  coalesce(@Param('id') id: string, @Body() body: { kind: JobKind }) {
    return (this.workerOf(body.kind) ?? this.done).finish(id);
  }

  @Post(':id/or')
  or(@Param('id') id: string, @Body() body: { kind: JobKind }) {
    return (this.workerOf(body.kind) || this.done).finish(id);
  }

  @Post(':id/factory')
  async factory(@Param('id') id: string, @Body() body: { kind: JobKind }) {
    await this.exhaustive(body.kind).finish(id);
    await this.prisma.job.create({ data: { kind: body.kind } });
  }

  @Post(':id/table')
  async table(@Param('id') id: string, @Body() body: { kind: JobKind }) {
    const finisher = FINISHERS[body.kind];
    await finisher.finish(this.prisma, id);
    await this.prisma.job.create({ data: { kind: body.kind } });
  }

  @Post(':id/callee')
  async callee(@Param('id') id: string, @Body() body: { kind: JobKind }) {
    const run = this.runnerOf(body.kind, id);
    await run(await this.start(id));
  }

  @Post(':id/missing')
  async missing(@Param('id') id: string, @Body() body: { kind: JobKind }) {
    const finisher = FINISHERS[body.kind];
    await finisher.finish(this.prisma, await this.start(id));
  }

  private start(id: string) {
    return this.prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  }

  /** A function per kind, `undefined` for a kind the switch lacks. */
  private runnerOf(kind: JobKind, id: string) {
    switch (kind) {
      case 'EMAIL':
        return (_started: unknown) => this.done.finish(id);
      case 'EXPORT':
        return (_started: unknown) => this.fail.finish(id);
    }
  }

  /** The worker that takes jobs of this kind, if one does. */
  private workerOf(kind: JobKind): FailWorker | undefined {
    switch (kind) {
      case 'EXPORT':
        return this.fail;
      default:
        return undefined;
    }
  }

  /** No default: a kind the switch lacks falls through to `undefined`. */
  private exhaustive(kind: JobKind) {
    switch (kind) {
      case 'EMAIL':
        return this.done;
      case 'EXPORT':
        return this.fail;
    }
  }
}
