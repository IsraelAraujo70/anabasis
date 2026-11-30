import { Injectable } from '@nestjs/common';

export interface PaymentIntent {
  id: string;
  clientSecret: string;
}

/** HTTP client for the payment provider. It answers asynchronously through the payment webhook. */
@Injectable()
export class PaymentGateway {
  private readonly baseUrl = process.env.PAYMENTS_API_URL ?? 'https://payments.invalid';

  async createIntent(bookingId: string, amountCents: number): Promise<PaymentIntent> {
    const response = await fetch(`${this.baseUrl}/v1/intents`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'idempotency-key': `booking-${bookingId}` },
      body: JSON.stringify({ amount: amountCents, currency: 'usd', metadata: { bookingId } }),
    });
    if (!response.ok) throw new Error(`payment provider answered ${response.status}`);
    return (await response.json()) as PaymentIntent;
  }
}
