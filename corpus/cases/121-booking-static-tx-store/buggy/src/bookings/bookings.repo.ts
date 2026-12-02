import { Injectable } from '@nestjs/common';
import { Db } from '../database/db.js';
import type { BookingStatus } from '../generated/prisma/enums.js';

@Injectable()
export class BookingsRepo {
  constructor(private readonly db: Db) {}

  create(roomId: string, guestName: string) {
    return this.db.booking.create({ data: { roomId, guestName } });
  }

  find(id: string) {
    return this.db.booking.findUniqueOrThrow({ where: { id } });
  }

  /** Holds the row until the open transaction ends. Outside one it holds nothing. */
  async lock(id: string) {
    await this.db.$queryRaw`SELECT id FROM "Booking" WHERE id = ${id} FOR UPDATE`;
  }

  setStatus(id: string, status: BookingStatus) {
    return this.db.booking.update({ where: { id }, data: { status } });
  }
}
