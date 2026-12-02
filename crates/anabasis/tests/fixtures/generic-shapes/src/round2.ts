import { prisma } from './db.js';

type Status = 'QUEUED' | 'RUNNING' | 'DONE';

async function setStatus(id: string, status: Status) {
  await prisma.job.update({ where: { id }, data: { status } });
}

// A data class is an input: its field defaults say nothing of what a caller passes.
export class Opts {
  force = false;
}

export async function cancelWith(id: string, o: Opts) { // entry: cancelWith
  if (!o.force) return;
  await setStatus(id, 'QUEUED');
}

export const shorthand = {
  async forceDone(id: string) { // unread
    await setStatus(id, 'DONE');
  },
};

export const api = {
  write: async function (id: string) { // entry: api.write
    await setStatus(id, 'DONE');
  },
  forceDone: async function (id: string) { // entry: api.forceDone
    await this.write(id); // havoc
  },
};

// Not exported: reached through the functions below.
class Repo {
  cancel = async (id: string) => setStatus(id, 'DONE');
  static reset = async (id: string) => setStatus(id, 'QUEUED');
}

export const viaField = (r: Repo, id: string) => r.cancel(id); // entry: viaField

export const viaStatic = (id: string) => Repo.reset(id); // entry: viaStatic

export async function destructured({ repo, id }: { repo: Repo; id: string }) { // entry: destructured
  await repo.cancel(id); // havoc
}

export const nested = {
  sub: { go: (id: string) => setStatus(id, 'DONE') }, // unread
};

const Anonymous = class {
  async go(id: string) {
    await setStatus(id, 'DONE');
  }
};
export const Aliased = Anonymous; // unread

function overloaded(id: string): Promise<void>;
async function overloaded(id: string) {
  await setStatus(id, 'RUNNING');
}
export const viaOverload = overloaded; // unread

export class FieldAlias {
  cancel = setStatus; // unread
}

const OnEvent = (_: string) => (_t: object, _k: string) => {};

export class Worker2 {
  static async handle() { // entry: Worker2.handle
    await prisma.job.findMany();
  }

  @OnEvent('job.stale')
  private async handle(id: string) { // unrecognized
    await setStatus(id, 'DONE');
  }
}
