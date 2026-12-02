import { Injectable } from '@nestjs/common';
import type { ReservationStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { RESERVATION_PREDECESSORS, type ReservationState } from './reservation-state.js';

@Injectable()
export class ReservationsRepository {
  constructor(private readonly prisma: PrismaService) {}

  create(guestName: string, roomRef: string) {
    return this.prisma.reservation.create({ data: { guestName, roomRef } });
  }

  /** Moves a reservation to `to` if the table allows it from where it is now. Returns whether it moved. */
  async moveTo(id: string, to: ReservationState): Promise<boolean> {
    const from = RESERVATION_PREDECESSORS[to] ?? [];
    const { count } = await this.prisma.reservation.updateMany({
      where: { id, status: { in: from as ReservationStatus[] } },
      data: { status: to as ReservationStatus },
    });
    return count > 0;
  }

  /** Cancels a reservation whose stay is not over yet. Returns whether it moved. */
  async cancel(id: string): Promise<boolean> {
    const { count } = await this.prisma.reservation.updateMany({
      where: { id, status: { not: 'COMPLETED' } },
      data: { status: 'CANCELLED' },
    });
    return count > 0;
  }
}
