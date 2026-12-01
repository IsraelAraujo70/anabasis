import { Injectable } from '@nestjs/common';

/**
 * The payment provider's HTTP API. A charge it accepts is confirmed later by
 * webhook. A timeout or a 5xx here throws, though the provider may have
 * charged the card anyway.
 */
@Injectable()
export class PaymentProvider {
  private readonly baseUrl = process.env.PROVIDER_URL ?? 'https://provider.invalid';

  async charge(providerRef: string, amountCents: number): Promise<void> {
    const response = await fetch(`${this.baseUrl}/charges`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ reference: providerRef, amount: amountCents }),
      signal: AbortSignal.timeout(5_000),
    });
    if (!response.ok) {
      throw new Error(`provider answered ${response.status}`);
    }
  }
}
