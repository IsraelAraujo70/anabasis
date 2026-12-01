import { Logger } from '@nestjs/common';

/**
 * What every message consumer of the service shares. The broker redelivers a
 * message until its handler returns, so a handler that keeps failing would
 * block its partition: `consume` runs the handler, and when it throws, logs
 * the error and gives the subclass a chance to park the work, then returns,
 * which commits the offset.
 */
export abstract class BaseConsumer<TMessage> {
  protected readonly logger = new Logger(this.constructor.name);

  /** Does the work the message asks for. */
  protected abstract handle(message: TMessage): Promise<void>;

  /** Parks the work of a message whose handler threw. */
  protected abstract onFailure(message: TMessage, error: unknown): Promise<void>;

  protected async consume(message: TMessage): Promise<void> {
    try {
      await this.handle(message);
    } catch (error) {
      this.logger.error(`handler failed: ${String(error)}`);
      await this.onFailure(message, error);
    }
  }
}
