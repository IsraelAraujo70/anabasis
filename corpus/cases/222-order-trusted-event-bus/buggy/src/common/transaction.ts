import type { Prisma } from '../generated/prisma/client.js';
import type { PrismaService } from '../prisma/prisma.service.js';

export type Tx = Prisma.TransactionClient;

/** Every multi-step write goes through here, so isolation and timeouts live in one place. */
export function runTransaction<T>(prisma: PrismaService, work: (tx: Tx) => Promise<T>): Promise<T> {
  return prisma.$transaction(work, { isolationLevel: 'ReadCommitted', maxWait: 2_000, timeout: 5_000 });
}
