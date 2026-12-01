import { ConflictException, Injectable } from '@nestjs/common';
import { HoldStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class HoldsService {
  constructor(private readonly prisma: PrismaService) {}

  /** Holds a seat for a buyer while they pay, if nobody else holds it. */
  async hold(seatId: string, holder: string) {
    const seat = await this.prisma.seat.findUniqueOrThrow({ where: { id: seatId } });
    // Every hold of a show's seats takes the show's row lock first, so the
    // test and the create below run one hold at a time per show; a second
    // hold waits here and then sees the first one's committed row.
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Show" WHERE id = ${seat.showId} FOR UPDATE`;
      const taken = await tx.seatHold.findFirst({ where: { seatId, status: HoldStatus.ACTIVE } });
      if (taken) {
        throw new ConflictException(`seat ${seat.label} is held`);
      }
      return tx.seatHold.create({ data: { showId: seat.showId, seatId, holder } });
    });
  }

  /** The buyer gave up, or the hold timed out: the seat is free again. */
  async release(id: string) {
    const released = await this.prisma.seatHold.updateMany({
      where: { id, status: HoldStatus.ACTIVE },
      data: { status: HoldStatus.RELEASED },
    });
    return { released: released.count };
  }
}
