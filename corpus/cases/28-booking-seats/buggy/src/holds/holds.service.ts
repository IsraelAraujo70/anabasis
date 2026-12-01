import { ConflictException, Injectable } from '@nestjs/common';
import { HoldStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class HoldsService {
  constructor(private readonly prisma: PrismaService) {}

  /** Holds a seat for a buyer while they pay, if nobody else holds it. */
  async hold(seatId: string, holder: string) {
    const seat = await this.prisma.seat.findUniqueOrThrow({ where: { id: seatId } });
    const taken = await this.prisma.seatHold.findFirst({ where: { seatId, status: HoldStatus.ACTIVE } });
    if (taken) {
      throw new ConflictException(`seat ${seat.label} is held`);
    }
    return this.prisma.seatHold.create({ data: { showId: seat.showId, seatId, holder } });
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
