import type { Prisma } from '../generated/prisma/client.js';

/**
 * Serializes every status change of one account. Call it first inside the
 * transaction; Postgres releases it when the transaction ends.
 */
export async function lockAccount(tx: Prisma.TransactionClient, accountId: string): Promise<void> {
  await tx.$executeRaw`SELECT pg_advisory_xact_lock(hashtext(${`account:${accountId}`}))`;
}
