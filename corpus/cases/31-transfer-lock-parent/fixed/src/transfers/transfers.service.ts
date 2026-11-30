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
      const paid = await tx.payout.aggregate({ where: { transferId }, _sum: { amount: true } });
      const left = transfer.amount - (paid._sum.amount ?? 0);
      if (amount > left) {
        throw new ConflictException(`only ${left} of transfer ${transferId} is left`);
      }
      return tx.payout.create({ data: { transferId, recipientId, amount } });
    });
  }
}
