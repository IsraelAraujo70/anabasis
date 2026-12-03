import type { PrismaClient } from './generated/prisma/client.js';

export const PaymentProcessor = class {
  constructor(private readonly db: PrismaClient) {}

  create(amountCents: number) {
    return this.db.payment.create({ data: { amountCents } });
  }

  async authorize(id: string): Promise<number> {
    const { count } = await this.db.payment.updateMany({
      where: { id, status: 'PENDING' },
      data: { status: 'AUTHORIZED' },
    });
    return count;
  }

  async capture(id: string): Promise<number> {
    const { count } = await this.db.payment.updateMany({
      where: { id, status: 'AUTHORIZED' },
      data: { status: 'CAPTURED' },
    });
    return count;
  }

  async refund(id: string): Promise<number> {
    const { count } = await this.db.payment.updateMany({
      where: { id, status: 'CAPTURED' },
      data: { status: 'REFUNDED' },
    });
    return count;
  }
};

const FailureWebhook = class {
  constructor(private readonly db: PrismaClient) {}

  async handleFailure(id: string): Promise<number> {
    const { count } = await this.db.payment.updateMany({
      where: { id, status: { notIn: ['CAPTURED', 'REFUNDED', 'FAILED'] } },
      data: { status: 'FAILED' },
    });
    return count;
  }
};

export const PaymentWebhook = FailureWebhook;
