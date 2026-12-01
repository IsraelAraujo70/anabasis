import { Injectable } from '@nestjs/common';

/** The notifications service's HTTP API, which tells the customer. */
@Injectable()
export class NotificationsClient {
  private readonly baseUrl = process.env.NOTIFICATIONS_URL ?? 'https://notifications.invalid';

  async orderShipped(orderId: string, trackingCode: string): Promise<void> {
    const response = await fetch(`${this.baseUrl}/order-shipped`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ orderId, trackingCode }),
      signal: AbortSignal.timeout(5_000),
    });
    if (!response.ok) {
      throw new Error(`notifications answered ${response.status}`);
    }
  }
}
