import type { PrismaClient } from './generated/prisma/client.js';

class InstantPayoutRepo {
  constructor(private readonly db: PrismaClient) {}

  create(accountId: string) {
    return this.db.payout.create({ data: { accountId } });
  }

  async markSent(id: string): Promise<number> {
    const { count } = await this.db.payout.updateMany({
      where: { id, status: 'PENDING' },
      data: { status: 'SENT' },
    });
    return count;
  }

  async settle(id: string): Promise<number> {
    const { count } = await this.db.payout.updateMany({
      where: { id, status: 'SENT' },
      data: { status: 'SETTLED' },
    });
    return count;
  }

  async markReturned(id: string): Promise<number> {
    const { count } = await this.db.payout.updateMany({
      where: { id, status: { in: ['PENDING', 'SENT'] } },
      data: { status: 'RETURNED' },
    });
    return count;
  }
}

class BatchPayoutRepo {
  constructor(private readonly db: PrismaClient) {}

  async settle(id: string): Promise<number> {
    const payout = await this.db.payout.findUnique({ where: { id } });
    if (!payout || payout.status !== 'SENT') return 0;
    const { count } = await this.db.payout.updateMany({
      where: { id, status: 'SENT' },
      data: { status: 'SETTLED' },
    });
    return count;
  }
}

export function buildRepos(db: PrismaClient) {
  return { instant: new InstantPayoutRepo(db), batch: new BatchPayoutRepo(db) };
}

export async function createPayout({ repo, accountId }: { repo: InstantPayoutRepo; accountId: string }) {
  return repo.create(accountId);
}

export async function dispatchPayout({ repo, id }: { repo: InstantPayoutRepo; id: string }) {
  return repo.markSent(id);
}

export async function settlePayout(repo: InstantPayoutRepo | BatchPayoutRepo, id: string) {
  return repo.settle(id);
}

export async function returnPayout({ repo, id }: { repo: InstantPayoutRepo; id: string }) {
  return repo.markReturned(id);
}
