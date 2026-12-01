import { Injectable } from '@nestjs/common';
import type { PaymentStatus } from '../generated/prisma/enums.js';
import { Db } from '../database/db.js';

@Injectable()
export class PaymentsRepo {
  constructor(private readonly db: Db) {}

  create(amount: number, gatewayRef: string) {
    return this.db.payment.create({ data: { amount, gatewayRef } });
  }

  find(id: string) {
    return this.db.payment.findUniqueOrThrow({ where: { id } });
  }

  /** Holds the row until the open transaction ends. Outside one it holds nothing. */
  async lock(id: string) {
    await this.db.$queryRaw`SELECT id FROM "Payment" WHERE id = ${id} FOR UPDATE`;
  }

  setStatus(id: string, status: PaymentStatus) {
    return this.db.payment.update({ where: { id }, data: { status } });
  }
}
