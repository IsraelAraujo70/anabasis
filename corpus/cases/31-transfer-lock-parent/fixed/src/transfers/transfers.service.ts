import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class TransfersService {
  constructor(private readonly prisma: PrismaService) {}

  receive(amount: number) {
    if (amount <= 0) {
      throw new BadRequestException('receive a positive amount');
    }
    return this.prisma.transfer.create({ data: { amount } });
  }

  /** Credits part of a transfer to a recipient, as long as some of it is left. */
  payOut(transferId: string, recipientId: string, amount: number) {
    if (amount <= 0) {
      throw new BadRequestException('pay out a positive amount');
    }
    return this.prisma.$transaction(async (tx) => {
      // Every payout of this transfer takes the transfer's lock first, so the
      // sum read below cannot change before this payout commits.
      await tx.$queryRaw`SELECT id FROM "Transfer" WHERE id = ${transferId} FOR UPDATE`;
      const transfer = await tx.transfer.findUniqueOrThrow({ where: { id: transferId } });
      // Credit first, then check the total, this payout included: over the
      // transfer's amount, the throw rolls the payout back.
      const payout = await tx.payout.create({ data: { transferId, recipientId, amount } });
      const paid = await tx.payout.aggregate({ where: { transferId }, _sum: { amount: true } });
      if ((paid._sum.amount ?? 0) > transfer.amount) {
        throw new ConflictException(`transfer ${transferId} has only ${transfer.amount} to pay out`);
      }
      return payout;
    });
  }
}
