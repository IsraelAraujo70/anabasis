import { prisma } from './db.js';

abstract class BaseRunner {
  async start(id: string) { // entry: Runner.start
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  }
}

export class Runner extends BaseRunner {
  async stop(id: string) { // entry: Runner.stop
    await this.mark(id);
    await this.#log(id);
  }

  private async mark(id: string) {
    await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }

  async #log(id: string) {
    await prisma.job.findUnique({ where: { id } });
  }
}

// Not exported: its methods run only through exported code.
class Internal {
  async poke(id: string) {
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } }); // uncovered
  }
}

export function makeInternal() { // entry: makeInternal
  return new Internal();
}

export abstract class Template {
  async run(id: string) {
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } }); // uncovered
  }
}

export class Sweeper {
  static async sweep(id: string) { // entry: Sweeper.sweep
    await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'QUEUED' } });
  }

  async sweep(id: string) { // entry: Sweeper.sweep
    await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }
}
