import { Injectable } from '@nestjs/common';

/** The mail provider's HTTP API. A timeout or a 5xx here throws. */
@Injectable()
export class MailerClient {
  private readonly baseUrl = process.env.MAILER_URL ?? 'https://mailer.invalid';

  async send(orderId: string, kind: string): Promise<void> {
    const response = await fetch(`${this.baseUrl}/messages`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ orderId, kind }),
      signal: AbortSignal.timeout(5_000),
    });
    if (!response.ok) {
      throw new Error(`mailer answered ${response.status}`);
    }
  }
}
