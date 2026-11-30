import { InjectQueue } from '@nestjs/bullmq';
import { Body, Controller, HttpCode, Post } from '@nestjs/common';
import type { Queue } from 'bullmq';
import type { CarrierEvent } from './carrier-events.processor.js';

/** Acknowledges carrier scans fast and leaves the work to the queue. */
@Controller('webhooks/carrier')
export class CarrierWebhookController {
  constructor(@InjectQueue('carrier-events') private readonly queue: Queue<CarrierEvent>) {}

  @Post()
  @HttpCode(202)
  async receive(@Body() event: CarrierEvent & { scanId: string }) {
    await this.queue.add(event.type, { type: event.type, trackingCode: event.trackingCode }, { jobId: event.scanId });
    return { queued: true };
  }
}
