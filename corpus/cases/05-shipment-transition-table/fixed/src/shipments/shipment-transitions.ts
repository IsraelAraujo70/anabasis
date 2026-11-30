import type { ShipmentStatus } from '../generated/prisma/enums.js';
import type { PrismaService } from '../prisma/prisma.service.js';

/** For each status, the statuses a shipment may come from. Support and finance read this table. */
export const SHIPMENT_PREDECESSORS: Record<ShipmentStatus, ShipmentStatus[]> = {
  LABEL_CREATED: [],
  IN_TRANSIT: ['LABEL_CREATED'],
  OUT_FOR_DELIVERY: ['IN_TRANSIT'],
  DELIVERED: ['OUT_FOR_DELIVERY'],
  RETURNED: ['IN_TRANSIT', 'OUT_FOR_DELIVERY'],
  LOST: ['IN_TRANSIT'],
};

/** Moves a shipment to `to` if the table allows it from where it is now. Returns whether it moved. */
export async function moveShipment(
  prisma: PrismaService,
  trackingCode: string,
  to: ShipmentStatus,
): Promise<boolean> {
  const { count } = await prisma.shipment.updateMany({
    where: { trackingCode, status: { in: SHIPMENT_PREDECESSORS[to] } },
    data: { status: to },
  });
  return count > 0;
}
