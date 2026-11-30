import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { WalletStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class WalletsService {
  constructor(private readonly prisma: PrismaService) {}

  open(ownerId: string) {
    return this.prisma.wallet.create({ data: { ownerId } });
  }

  async deposit(id: string, amount: number) {
    if (amount <= 0) {
      throw new BadRequestException('deposit a positive amount');
    }
    const credited = await this.prisma.wallet.updateMany({
      where: { id, status: WalletStatus.ACTIVE },
      data: { balance: { increment: amount } },
    });
    if (credited.count === 0) {
      throw new ConflictException('the wallet is not active');
    }
    return credited;
  }

  async withdraw(id: string, amount: number) {
    if (amount <= 0) {
      throw new BadRequestException('withdraw a positive amount');
    }
    const debited = await this.prisma.wallet.updateMany({
      where: { id, status: WalletStatus.ACTIVE, balance: { gte: amount } },
      data: { balance: { decrement: amount } },
    });
    if (debited.count === 0) {
      throw new ConflictException('not enough balance');
    }
    return debited;
  }

  /** Closes an empty wallet for good. */
  close(id: string) {
    return this.prisma.$transaction(async (tx) => {
      const wallet = await tx.wallet.findUniqueOrThrow({ where: { id } });
      if (wallet.status !== WalletStatus.ACTIVE) {
        throw new ConflictException(`wallet ${id} is already ${wallet.status}`);
      }
      if (wallet.balance !== 0) {
        throw new ConflictException(`withdraw the ${wallet.balance} left first`);
      }
      // A deposit may land after the read: the write tests the balance again,
      // on the row as it is once this transaction holds its lock.
      const closed = await tx.wallet.updateMany({
        where: { id, status: WalletStatus.ACTIVE, balance: 0 },
        data: { status: WalletStatus.CLOSED },
      });
      if (closed.count === 0) {
        throw new ConflictException('the balance changed: withdraw it first');
      }
      return closed;
    });
  }
}
