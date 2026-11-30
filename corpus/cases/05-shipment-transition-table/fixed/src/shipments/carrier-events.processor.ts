import { Processor, WorkerHost } from '@nestjs/bullmq';
import type { Job } from 'bullmq';
import { PrismaService } from '../prisma/prisma.service.js';
import { moveShipment } from './shipment-transitions.js';

export interface CarrierEvent {
  type: 'picked_up' | 'out_for_delivery' | 'delivered' | 'returned_to_sender';
  trackingCode: string;
}

/** Consumes carrier scans. The queue retries failed jobs, and the carrier may send a scan twice. */
@Processor('carrier-events')
export class CarrierEventsProcessor extends WorkerHost {
  constructor(private readonly prisma: PrismaService) {
    super();
  }

  async process(job: Job<CarrierEvent>): Promise<void> {
    await this.handle(job.data);
  }

  async handle(event: CarrierEvent): Promise<void> {
    switch (event.type) {
      case 'picked_up':
        await moveShipment(this.prisma, event.trackingCode, 'IN_TRANSIT');
        break;
      case 'out_for_delivery':
        await moveShipment(this.prisma, event.trackingCode, 'OUT_FOR_DELIVERY');
        break;
      case 'delivered':
        // Carriers sometimes skip the out-for-delivery scan; record that step
        // too, so the history follows the table.
        await moveShipment(this.prisma, event.trackingCode, 'OUT_FOR_DELIVERY');
        await moveShipment(this.prisma, event.trackingCode, 'DELIVERED');
        break;
      case 'returned_to_sender':
        await moveShipment(this.prisma, event.trackingCode, 'RETURNED');
        break;
    }
  }
}
