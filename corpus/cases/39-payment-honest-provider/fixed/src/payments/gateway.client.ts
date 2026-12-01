import { Injectable } from '@nestjs/common';

/** What the card gateway says it did with a charge. */
export type ChargeOutcome = 'PAID' | 'FAILED';

/**
 * HTTP client for the card gateway. A charge answers PAID or FAILED, or
 * nothing at all: a timeout, a lost connection or a 5xx, after which the
 * gateway may or may not have charged the card. Either way it reports the
 * outcome later through its webhook.
 */
@Injectable()
export class GatewayClient {
  private readonly baseUrl = process.env.GATEWAY_API_URL ?? 'https://gateway.invalid';

  async charge(paymentId: string, amount: number): Promise<ChargeOutcome | undefined> {
    const response = await fetch(`${this.baseUrl}/v1/charges`, {
      method: 'POST',
      headers: { 'content-type': 'application/json', 'idempotency-key': `payment-${paymentId}` },
      body: JSON.stringify({ amount, currency: 'usd', metadata: { paymentId } }),
      signal: AbortSignal.timeout(10_000),
    }).catch(() => undefined);
    if (response === undefined || !response.ok) {
      return undefined;
    }
    const body = (await response.json()) as { status: ChargeOutcome };
    return body.status;
  }
}
