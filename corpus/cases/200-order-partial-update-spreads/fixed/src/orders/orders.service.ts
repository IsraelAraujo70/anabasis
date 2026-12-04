import { ConflictException, Injectable } from '@nestjs/common';
import { OrderStatus, ShipmentStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

export interface PartialOrderInput {
  externalRef?: string;
  invoiceCode?: string;
  warehouseId?: string;
  batchId?: string;
  settledAt?: Date;
  amountCents?: number;
  meta?: Record<string, string>;
}

@Injectable()
export class OrdersService {
  constructor(private readonly prisma: PrismaService) {}

  private serializeMeta(meta: Record<string, string>): Record<string, string> {
    const out: Record<string, string> = {};
    out.channel = 'api';
    for (const [key, value] of Object.entries(meta)) {
      out[key] = value;
    }
    return out;
  }

  create(customerId: string, amountCents: number) {
    return this.prisma.order.create({ data: { customerId, amountCents } });
  }

  /**
   * Partial metadata update using >5 conditional spreads (overflowing
   * `MAX_COND_LEAVES`) plus a helper-computed mutable JSON field. None of the
   * branches touch `status` or `shipments`, so neither Order status nor
   * Shipment rows may be spuriously havoced.
   */
  patchDetails(id: string, input: PartialOrderInput) {
    return this.prisma.order.update({
      where: { id },
      data: {
        ...(input.externalRef !== undefined && { externalRef: input.externalRef }),
        ...(input.invoiceCode !== undefined && { invoiceCode: input.invoiceCode }),
        ...(input.warehouseId !== undefined && { warehouseId: input.warehouseId }),
        ...(input.batchId !== undefined && { batchId: input.batchId }),
        ...(input.settledAt !== undefined && { settledAt: input.settledAt }),
        ...(input.amountCents !== undefined && { amountCents: input.amountCents }),
        ...(input.meta !== undefined && { meta: this.serializeMeta(input.meta) }),
      },
    });
  }

  /**
   * Confirms a pending order while applying optional partial-update fields.
   * Fix: guards the write with `status: OrderStatus.PENDING`, so a concurrent
   * cancel cannot be overwritten.
   */
  async confirm(id: string, input: PartialOrderInput) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.status !== OrderStatus.PENDING) {
      throw new ConflictException(`order ${id} is ${order.status}; only pending orders confirm`);
    }
    const updated = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PENDING },
      data: {
        status: OrderStatus.PAID,
        ...(input.externalRef !== undefined && { externalRef: input.externalRef }),
        ...(input.invoiceCode !== undefined && { invoiceCode: input.invoiceCode }),
        ...(input.warehouseId !== undefined && { warehouseId: input.warehouseId }),
        ...(input.batchId !== undefined && { batchId: input.batchId }),
        ...(input.settledAt !== undefined && { settledAt: input.settledAt }),
        ...(input.amountCents !== undefined && { amountCents: input.amountCents }),
        ...(input.meta !== undefined && { meta: this.serializeMeta(input.meta) }),
      },
    });
    if (updated.count === 0) {
      throw new ConflictException(`order ${id} changed while confirming`);
    }
    return updated;
  }

  async ship(id: string) {
    const shipped = await this.prisma.order.updateMany({
      where: { id, status: OrderStatus.PAID },
      data: { status: OrderStatus.SHIPPED },
    });
    if (shipped.count === 0) {
      throw new ConflictException(`order ${id} is not paid`);
    }
    return shipped;
  }

  async cancel(id: string) {
    const cancelled = await this.prisma.order.updateMany({
      where: { id, status: { in: [OrderStatus.PENDING, OrderStatus.PAID] } },
      data: { status: OrderStatus.CANCELLED },
    });
    if (cancelled.count === 0) {
      throw new ConflictException(`order ${id} can no longer be cancelled`);
    }
    return cancelled;
  }

  createShipment(orderId: string) {
    return this.prisma.shipment.create({ data: { orderId } });
  }

  async dispatchShipment(id: string) {
    const dispatched = await this.prisma.shipment.updateMany({
      where: { id, status: ShipmentStatus.PENDING },
      data: { status: ShipmentStatus.DISPATCHED },
    });
    if (dispatched.count === 0) {
      throw new ConflictException(`shipment ${id} is not pending`);
    }
    return dispatched;
  }

  async deliverShipment(id: string) {
    const delivered = await this.prisma.shipment.updateMany({
      where: { id, status: ShipmentStatus.DISPATCHED },
      data: { status: ShipmentStatus.DELIVERED },
    });
    if (delivered.count === 0) {
      throw new ConflictException(`shipment ${id} is not dispatched`);
    }
    return delivered;
  }

  async cancelShipment(id: string) {
    const cancelled = await this.prisma.shipment.updateMany({
      where: { id, status: ShipmentStatus.PENDING },
      data: { status: ShipmentStatus.CANCELLED },
    });
    if (cancelled.count === 0) {
      throw new ConflictException(`shipment ${id} can no longer be cancelled`);
    }
    return cancelled;
  }
}
