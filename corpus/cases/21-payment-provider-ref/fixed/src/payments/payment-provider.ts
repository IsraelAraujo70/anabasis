import { Injectable } from '@nestjs/common';

/** The card processor. It answers with its own id for the charge, and reports the outcome later, by webhook. */
@Injectable()
export class PaymentProvider {
  async charge(paymentId: string, amountCents: number): Promise<{ ref: string }> {
    const response = await fetch(`${process.env.PROVIDER_URL}/charges`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'idempotency-key': paymentId },
      body: JSON.stringify({ amountCents, metadata: { paymentId } }),
    });
    return (await response.json()) as { ref: string };
  }
}
