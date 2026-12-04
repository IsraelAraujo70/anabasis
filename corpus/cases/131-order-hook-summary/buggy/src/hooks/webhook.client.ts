import { Injectable, Logger } from '@nestjs/common';

export interface WebhookResult {
  ok: boolean;
  externalRef?: string;
  detail: string;
}

/** Sends order lifecycle events to an external webhook and parses its HTTP body. */
@Injectable()
export class WebhookClient {
  private readonly logger = new Logger(WebhookClient.name);
  private readonly baseUrl = process.env.WEBHOOK_URL ?? 'https://webhooks.invalid';

  async notify(orderId: string, event: string): Promise<WebhookResult> {
    const response = await fetch(`${this.baseUrl}/orders/${orderId}`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ orderId, event }),
    });
    if (!response.ok) {
      const detail = await response.text();
      this.logger.warn(`webhook ${event} failed for ${orderId}: ${detail}`);
      return { ok: false, detail };
    }
    const body = (await response.json()) as { ref?: string; status?: string };
    this.logger.log(`webhook ${event} succeeded for ${orderId}`, body);
    return {
      ok: true,
      externalRef: body.ref,
      detail: body.status ?? 'ok',
    };
  }
}
