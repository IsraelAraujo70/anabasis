import { ConflictException, Injectable } from '@nestjs/common';
import { DatabaseService } from '../database/database.service.js';
import { BookingStatus } from '../generated/prisma/enums.js';
import { BookingsRepo } from './bookings.repo.js';
import { NotifierClient } from './notifier.client.js';

@Injectable()
export class BookingsService {
  constructor(
    private readonly database: DatabaseService,
    private readonly bookings: BookingsRepo,
    private readonly notifier: NotifierClient,
  ) {}

  hold(roomId: string, guestName: string) {
    return this.bookings.create(roomId, guestName);
  }

  /** The guest paid the deposit. */
  confirm(id: string) {
    return this.database.runTransaction(async () => {
      await this.bookings.lock(id);
      const booking = await this.bookings.find(id);
      if (booking.status !== BookingStatus.HELD) {
        throw new ConflictException(`booking ${id} is ${booking.status}`);
      }
      await this.bookings.setStatus(id, BookingStatus.CONFIRMED);
    });
  }

  /** The front desk lets the guest in. */
  checkIn(id: string) {
    return this.database.runTransaction(async () => {
      await this.bookings.lock(id);
      const booking = await this.bookings.find(id);
      if (booking.status !== BookingStatus.CONFIRMED) {
        throw new ConflictException(`booking ${id} is ${booking.status}`);
      }
      await this.bookings.setStatus(id, BookingStatus.CHECKED_IN);
    });
  }

  /**
   * The guest gives the room up before arriving; they are told once that
   * commits. The booking is checked first, then cancelled under the lock.
   */
  async cancel(id: string) {
    const booking = await this.bookings.find(id);
    if (booking.status !== BookingStatus.HELD && booking.status !== BookingStatus.CONFIRMED) {
      throw new ConflictException(`booking ${id} is ${booking.status}`);
    }
    return this.database.runTransaction(async () => {
      await this.bookings.lock(id);
      await this.bookings.setStatus(id, BookingStatus.CANCELLED);
      await this.database.afterCommit(() => this.notifier.bookingCancelled(id));
    });
  }
}
