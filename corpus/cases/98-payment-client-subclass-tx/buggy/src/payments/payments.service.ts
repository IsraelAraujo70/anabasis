import { ConflictException, Injectable } from '@nestjs/common';
import { DatabaseService } from '../database/database.service.js';
import { PaymentStatus } from '../generated/prisma/enums.js';
import { GatewayClient } from './gateway.client.js';
import { PaymentsRepo } from './payments.repo.js';

@Injectable()
export class PaymentsService {
  constructor(
    private readonly database: DatabaseService,
    private readonly payments: PaymentsRepo,
    private readonly gateway: GatewayClient,
  ) {}

  authorize(amount: number, gatewayRef: string) {
    return this.payments.create(amount, gatewayRef);
  }

  /** Takes the money the gateway holds for the payment. */
  capture(id: string) {
    return this.database.runTransaction(async () => {
      await this.payments.lock(id);
      const payment = await this.payments.find(id);
      if (payment.status !== PaymentStatus.AUTHORIZED) {
        throw new ConflictException(`payment ${id} is ${payment.status}`);
      }
      await this.payments.setStatus(id, PaymentStatus.CAPTURED);
      await this.database.afterCommit(() => this.gateway.capture(payment.gatewayRef, payment.amount));
    });
  }

  /**
   * Releases the hold: the gateway first, and the payment is VOIDED only once
   * the gateway confirmed it.
   */
  void(id: string) {
    return this.database.runTransaction(async () => {
      await this.payments.lock(id);
      const payment = await this.payments.find(id);
      if (payment.status !== PaymentStatus.AUTHORIZED) {
        throw new ConflictException(`payment ${id} is ${payment.status}`);
      }
      await this.database.afterCommit(async () => {
        await this.gateway.void(payment.gatewayRef);
        await this.payments.setStatus(id, PaymentStatus.VOIDED);
      });
    });
  }

  /** Gives a captured payment back. */
  refund(id: string) {
    return this.database.runTransaction(async () => {
      await this.payments.lock(id);
      const payment = await this.payments.find(id);
      if (payment.status !== PaymentStatus.CAPTURED) {
        throw new ConflictException(`payment ${id} is ${payment.status}`);
      }
      await this.payments.setStatus(id, PaymentStatus.REFUNDED);
      await this.database.afterCommit(() => this.gateway.refund(payment.gatewayRef, payment.amount));
    });
  }
}
