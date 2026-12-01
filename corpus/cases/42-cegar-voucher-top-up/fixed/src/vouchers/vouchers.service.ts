import { BadRequestException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

/** The most a voucher may hold. */
const MAX_BALANCE = 5;

@Injectable()
export class VouchersService {
  constructor(private readonly prisma: PrismaService) {}

  issue(code: string, balance: number) {
    if (balance <= 0 || balance > MAX_BALANCE) {
      throw new BadRequestException(`a voucher holds 1 to ${MAX_BALANCE}`);
    }
    return this.prisma.voucher.create({ data: { code, balance } });
  }

  /** Adds to a voucher, as long as it stays within the limit. */
  async topUp(id: string, amount: number) {
    if (amount <= 0) {
      throw new BadRequestException('top up a positive amount');
    }
    return this.prisma.$transaction(async (tx) => {
      await tx.voucher.update({ where: { id }, data: { balance: { increment: amount } } });
      // Tested after the write, on the row this transaction holds locked: an
      // excess rolls the increment back before anyone sees it.
      const voucher = await tx.voucher.findUniqueOrThrow({ where: { id } });
      if (voucher.balance > MAX_BALANCE) {
        throw new BadRequestException(`a voucher holds at most ${MAX_BALANCE}`);
      }
      return voucher;
    });
  }
}
