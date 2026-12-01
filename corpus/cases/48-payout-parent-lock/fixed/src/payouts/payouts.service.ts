import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { PayoutStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class PayoutsService {
  constructor(private readonly prisma: PrismaService) {}

  receive(amount: number) {
    if (amount <= 0) {
      throw new BadRequestException('receive a positive amount');
    }
    return this.prisma.transfer.create({ data: { amount } });
  }

  plan(transferId: string, recipientId: string, amount: number) {
    return this.prisma.payout.create({ data: { transferId, recipientId, amount } });
  }

  /** Hands a pending payout to the bank. */
  send(id: string) {
    return this.prisma.$transaction(async (tx) => {
      // Everything done to a transfer's payouts happens under the transfer's lock.
      const payout = await tx.payout.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Transfer" WHERE id = ${payout.transferId} FOR UPDATE`;
      const current = await tx.payout.findUniqueOrThrow({ where: { id } });
      if (current.status !== PayoutStatus.PENDING) {
        throw new ConflictException(`payout ${id} is ${current.status}; only pending payouts are sent`);
      }
      return tx.payout.update({ where: { id }, data: { status: PayoutStatus.SENT } });
    });
  }

  /** Drops a payout that was not sent yet. */
  cancel(id: string) {
    return this.prisma.$transaction(async (tx) => {
      const payout = await tx.payout.findUniqueOrThrow({ where: { id } });
      await tx.$queryRaw`SELECT id FROM "Transfer" WHERE id = ${payout.transferId} FOR UPDATE`;
      const current = await tx.payout.findUniqueOrThrow({ where: { id } });
      if (current.status !== PayoutStatus.PENDING) {
        throw new ConflictException(`payout ${id} is ${current.status}; it can no longer be cancelled`);
      }
      return tx.payout.update({ where: { id }, data: { status: PayoutStatus.CANCELLED } });
    });
  }
}
