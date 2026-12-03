import { Body, Controller, Param, Post } from '@nestjs/common';
import { DoneWorker, FailWorker, makeHandler, WorkerHelper } from './worker.helper.js';

@Controller('callbacks')
export class CallbacksController {
  constructor(
    private readonly helper: WorkerHelper,
    private readonly done: DoneWorker,
    private readonly fail: FailWorker,
  ) {}

  @Post(':id/inline')
  inlineCallback(@Param('id') id: string) {
    return this.helper.inTx(id, (tx, jobId) =>
      tx.job.updateMany({ where: { id: jobId, status: 'RUNNING' }, data: { status: 'DONE' } }),
    );
  }

  @Post(':id/captured')
  capturedClosure(@Param('id') id: string) {
    const handler = makeHandler(this.done, id);
    return this.helper.invoke(handler);
  }

  @Post(':id/chosen')
  chosenCallback(@Param('id') id: string, @Body() body: { ok: boolean }) {
    const handler = body.ok
      ? (tx: Parameters<DoneWorker['finishTx']>[0], jobId: string) => this.done.finishTx(tx, jobId)
      : (tx: Parameters<FailWorker['finishTx']>[0], jobId: string) => this.fail.finishTx(tx, jobId);
    return this.helper.inTx(id, handler);
  }

  @Post(':id/bound')
  boundAndCall(@Param('id') id: string) {
    const bound = this.done.finish.bind(this.done);
    return this.helper.callBound(id, bound);
  }

  @Post(':id/options')
  optionsCallback(@Param('id') id: string) {
    return this.helper.runWithOptions(id, {
      onRun: (tx, jobId) =>
        tx.job.updateMany({ where: { id: jobId, status: 'RUNNING' }, data: { status: 'DONE' } }),
    });
  }

  @Post(':id/spread')
  spreadCallback(@Param('id') id: string) {
    const args: [string, (jobId: string) => Promise<unknown>] = [
      id,
      (jobId: string) => this.done.finish(jobId),
    ];
    return this.helper.runDirect(...args);
  }
}
