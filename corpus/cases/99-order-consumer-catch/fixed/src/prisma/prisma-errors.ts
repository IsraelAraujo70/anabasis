import { Prisma } from '../generated/prisma/client.js';

/** Whether a query failed because the row it needed was not there (P2025). */
export function isRecordNotFound(error: unknown): boolean {
  return error instanceof Prisma.PrismaClientKnownRequestError && error.code === 'P2025';
}
