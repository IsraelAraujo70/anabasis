import { Injectable } from '@nestjs/common';

/** The guest messaging service's HTTP API. A timeout or a 5xx here throws. */
@Injectable()
export class NotifierClient {
  private readonly baseUrl = process.env.NOTIFIER_URL ?? 'https://notifier.invalid';

  async bookingCancelled(bookingId: string): Promise<void> {
    const response = await fetch(`${this.baseUrl}/bookings/${bookingId}/cancelled`, {
      method: 'POST',
      signal: AbortSignal.timeout(5_000),
    });
    if (!response.ok) {
      throw new Error(`notifier answered ${response.status}`);
    }
  }
}
