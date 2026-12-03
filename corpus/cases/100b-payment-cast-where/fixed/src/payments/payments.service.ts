import { ConflictException, Injectable } from '@nestjs/common';
import type { Prisma } from '../generated/prisma/client.js';
import { AccountStatus, PaymentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class PaymentsService {
  constructor(private readonly prisma: PrismaService) {}

  createAccount(owner: string) {
    return this.prisma.account.create({ data: { owner } });
  }

  freezeAccount(accountId: string) {
    return this.prisma.$transaction(async (tx) => {
      const frozen = await tx.account.updateMany({
        where: { id: accountId, status: AccountStatus.ACTIVE },
        data: { status: AccountStatus.FROZEN },
      });
      if (frozen.count === 0) {
        throw new ConflictException(`account ${accountId} is already frozen`);
      }
      const payments = await tx.payment.findMany({ where: { accountId }, select: { status: true } });
      if (payments.some((p) => p.status === PaymentStatus.CAPTURED)) {
        throw new ConflictException(`account ${accountId} already has captured payments`);
      }
      return frozen;
    });
  }

  createPayment(accountId: string, amountCents: number) {
    return this.prisma.payment.create({ data: { accountId, amountCents } });
  }

  async authorize(id: string) {
    const authorized = await this.prisma.payment.updateMany({
      where: { id, status: PaymentStatus.PENDING },
      data: { status: PaymentStatus.AUTHORIZED },
    });
    if (authorized.count === 0) {
      throw new ConflictException(`payment ${id} is not pending`);
    }
    return authorized;
  }

  /**
   * Captures an authorized payment on an active account.
   * Fix: guards with both CAS status through a cast and parent account status.
   */
  capture(accountId: string, id: string, merchantId?: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.account.update({ where: { id: accountId }, data: { lastCaptureAt: new Date() } });
      const current = await tx.payment.findUniqueOrThrow({ where: { id } });
      if (current.status !== PaymentStatus.AUTHORIZED) {
        throw new ConflictException(`payment ${id} is ${current.status}; only authorized payments capture`);
      }
      const accountFilter = { status: AccountStatus.ACTIVE } satisfies Prisma.AccountWhereInput;
      const where = (<Prisma.PaymentWhereInput>{
        id, accountId,
        AND: [{ status: current.status as PaymentStatus }, { account: accountFilter }],
        ...(merchantId ? { merchantId } : {}),
      })!;
      const captured = await tx.payment.updateMany({
        where,
        data: { status: PaymentStatus.CAPTURED },
      });
      if (captured.count === 0) {
        throw new ConflictException(`payment ${id} could not be captured`);
      }
      return captured;
    });
  }

  async voidPayment(id: string) {
    const voided = await this.prisma.payment.updateMany({
      where: { id, status: { in: [PaymentStatus.PENDING, PaymentStatus.AUTHORIZED] } },
      data: { status: PaymentStatus.VOIDED },
    });
    if (voided.count === 0) {
      throw new ConflictException(`payment ${id} can no longer be voided`);
    }
    return voided;
  }
}
