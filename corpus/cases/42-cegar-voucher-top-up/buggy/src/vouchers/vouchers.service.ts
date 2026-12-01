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
    await this.prisma.voucher.update({ where: { id }, data: { balance: { increment: amount } } });
    const voucher = await this.prisma.voucher.findUniqueOrThrow({ where: { id } });
    if (voucher.balance > MAX_BALANCE) {
      // Undo the excess. Until this lands, everyone sees it.
      await this.prisma.voucher.update({ where: { id }, data: { balance: { decrement: amount } } });
      throw new BadRequestException(`a voucher holds at most ${MAX_BALANCE}`);
    }
    return voucher;
  }
}
