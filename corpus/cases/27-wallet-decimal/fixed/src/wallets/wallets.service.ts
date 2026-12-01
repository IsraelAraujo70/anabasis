import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { Prisma } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class WalletsService {
  constructor(private readonly prisma: PrismaService) {}

  open(ownerId: string) {
    return this.prisma.wallet.create({ data: { ownerId } });
  }

  async deposit(id: string, amount: string) {
    const value = new Prisma.Decimal(amount);
    if (!value.isFinite() || value.lte(0)) {
      throw new BadRequestException('deposit a positive amount');
    }
    return this.prisma.$transaction(async (tx) => {
      const credited = await tx.wallet.update({ where: { id }, data: { balance: { increment: value } } });
      await tx.ledgerEntry.create({ data: { walletId: id, amount: value } });
      return credited;
    });
  }

  /** Takes money out of a wallet, if there is enough. */
  async withdraw(id: string, amount: string) {
    const value = new Prisma.Decimal(amount);
    if (!value.isFinite() || value.lte(0)) {
      throw new BadRequestException('withdraw a positive amount');
    }
    return this.prisma.$transaction(async (tx) => {
      // The lock keeps every other withdrawal out from the read to the
      // commit, so the balance tested is the balance debited.
      await tx.$queryRaw`SELECT id FROM "Wallet" WHERE id = ${id} FOR UPDATE`;
      const wallet = await tx.wallet.findUniqueOrThrow({ where: { id } });
      if (wallet.balance.lt(value)) {
        throw new ConflictException(`only ${wallet.balance.toFixed(4)} left`);
      }
      const debited = await tx.wallet.update({ where: { id }, data: { balance: { decrement: value } } });
      await tx.ledgerEntry.create({ data: { walletId: id, amount: value.negated() } });
      return debited;
    });
  }
}
