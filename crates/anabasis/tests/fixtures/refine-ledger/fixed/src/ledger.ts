import { AccountStatus, PrismaClient } from '@prisma/client';

export async function openAccount(prisma: PrismaClient) {
  return prisma.ledgerAccount.create({
    data: { status: AccountStatus.ACTIVE, balance: 0 },
  });
}

export async function creditAccount(
  prisma: PrismaClient,
  id: string,
  amount: number,
) {
  if (amount <= 0 || amount > 1) {
    return;
  }
  return prisma.ledgerAccount.updateMany({
    where: { id, status: AccountStatus.ACTIVE },
    data: { balance: { increment: amount } },
  });
}

export async function debitAccount(
  prisma: PrismaClient,
  id: string,
  amount: number,
) {
  if (amount <= 0) {
    return;
  }
  return prisma.ledgerAccount.updateMany({
    where: { id, status: AccountStatus.ACTIVE, balance: { gte: amount } },
    data: { balance: { decrement: amount } },
  });
}

export async function closeAccount(prisma: PrismaClient, id: string) {
  return prisma.ledgerAccount.updateMany({
    where: { id, status: AccountStatus.ACTIVE, balance: 0 },
    data: { status: AccountStatus.CLOSED },
  });
}
