import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { EntryType } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

/** What the bank charges per card debit. */
const FEE_CENTS = 35;

@Injectable()
export class LedgerService {
  constructor(private readonly prisma: PrismaService) {}

  debit(accountId: string, amountCents: number) {
    if (amountCents <= 0) {
      throw new BadRequestException('debit a positive amount');
    }
    return this.prisma.ledgerEntry.create({ data: { accountId, type: EntryType.DEBIT, amountCents: -amountCents } });
  }

  /** Undoes a debit with a line of the opposite sign. */
  async reverse(id: string) {
    const entry = await this.prisma.ledgerEntry.findUniqueOrThrow({ where: { id } });
    if (entry.type !== EntryType.DEBIT) {
      throw new ConflictException(`only a debit can be reversed; ${id} is a ${entry.type}`);
    }
    return this.prisma.ledgerEntry.create({
      data: { accountId: entry.accountId, type: EntryType.REVERSAL, amountCents: -entry.amountCents },
    });
  }

  /**
   * Books the fee of a settled debit. The settlement worker calls this at
   * least once per debit, and again when it times out.
   */
  async bookFee(id: string) {
    const entry = await this.prisma.ledgerEntry.findUniqueOrThrow({ where: { id } });
    if (entry.type !== EntryType.DEBIT || entry.feesBooked > 0) {
      return { booked: false };
    }
    const claimed = await this.prisma.ledgerEntry.updateMany({
      where: { id, type: EntryType.DEBIT, feesBooked: 0 },
      data: { feesBooked: { increment: 1 } },
    });
    if (claimed.count === 0) {
      return { booked: false };
    }
    await this.prisma.ledgerEntry.create({
      data: { accountId: entry.accountId, type: EntryType.FEE, amountCents: -FEE_CENTS },
    });
    return { booked: true };
  }
}
