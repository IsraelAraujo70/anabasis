import { prisma } from './db.js';

type Status = 'QUEUED' | 'RUNNING' | 'DONE';

// Not exported: it runs only through the exported code below.
class JobStore {
  async move(id: string, from: Status, to: Status) {
    await prisma.job.updateMany({ where: { id, status: from }, data: { status: to } });
  }

  static async reset(id: string) {
    await prisma.job.updateMany({ where: { id, status: 'DONE' }, data: { status: 'QUEUED' } });
  }
}

export async function reopen(store: JobStore, id: string) { // entry: reopen
  await store.move(id, 'DONE', 'QUEUED');
}

export async function resetOne(id: string) { // entry: resetOne
  await JobStore.reset(id);
}

export class Controller {
  cancel = async (id: string) => { // entry: Controller.cancel
    await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'QUEUED' } });
  };

  retry(id: string): Promise<void>;
  retry(id: string, force: boolean): Promise<void>;
  async retry(id: string, force?: boolean) { // entry: Controller.retry
    if (force) await prisma.job.updateMany({ where: { id }, data: { status: 'QUEUED' } });
  }
}

export const handlers = {
  finishAll: async (id: string) => { // entry: handlers.finishAll
    await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  },
};

export default (async (id: string) => { // entry: default
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
});

export const Legacy = class {
  async touch(id: string) { // entry: Legacy.touch
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'DONE' } });
  }
};
