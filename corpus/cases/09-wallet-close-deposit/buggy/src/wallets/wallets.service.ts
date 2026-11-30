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
      return tx.wallet.update({ where: { id }, data: { status: WalletStatus.CLOSED } });
    });
  }
}
