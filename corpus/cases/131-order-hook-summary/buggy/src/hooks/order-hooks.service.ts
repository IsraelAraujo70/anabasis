import { Injectable, Logger } from '@nestjs/common';
import { AuditWriter } from './audit.writer.js';
import { WebhookClient } from './webhook.client.js';

@Injectable()
export class OrderHooksService {
  private readonly logger = new Logger(OrderHooksService.name);

  constructor(
    private readonly webhook: WebhookClient,
    private readonly audit: AuditWriter,
  ) {}

  /**
   * Fire-and-forget hook started with `void` after an order transition commits.
   * Calls the webhook (parsing `res.json()` / `response.text()`), logs via the
   * injected NestJS logger, and writes only untracked audit/timestamp fields.
   */
  async onOrderEvent(orderId: string, kind: string): Promise<void> {
    const event = kind.trim().toLowerCase();
    const result = await this.webhook.notify(orderId, event);
    this.logger.log(`order ${orderId} event ${event} -> ${result.detail}`);
    const actions = {
      sync: () => this.audit.markSynced(orderId),
      record: (ref: string | undefined, detail: string) =>
        this.audit.record(orderId, event, ref, detail),
    };
    if (result.ok) {
      await actions.sync();
    }
    await actions.record(result.externalRef, result.detail);
  }
}
