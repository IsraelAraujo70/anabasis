import { BadRequestException, ConflictException, Injectable } from '@nestjs/common';
import { ReservationState } from './reservation-state.js';
import { ReservationsRepository } from './reservations.repository.js';

export interface ChangeStatusBody {
  status: ReservationState;
}

/** An event from the channel manager that sold the room. */
export interface ChannelEvent {
  reservationId: string;
  state: ReservationState;
}

@Injectable()
export class ReservationsService {
  constructor(private readonly repository: ReservationsRepository) {}

  book(guestName: string, roomRef: string) {
    return this.repository.create(guestName, roomRef);
  }

  /** The front desk moves a reservation by hand. */
  async changeStatus(id: string, body: ChangeStatusBody): Promise<void> {
    switch (body.status) {
      case ReservationState.CONFIRMED:
      case ReservationState.CHECKED_IN:
      case ReservationState.COMPLETED:
      case ReservationState.NO_SHOW:
        return this.move(id, body.status);
      case ReservationState.CANCELLED:
        // A guest may cancel until the stay is over.
        if (!(await this.repository.cancel(id))) {
          throw new ConflictException(`Reservation ${id} cannot be cancelled now`);
        }
        return;
      default:
        throw new BadRequestException(`A reservation cannot be moved to ${body.status} by hand`);
    }
  }

  /** The channel manager reports what happened on its side; only a cancellation changes anything here. */
  async onChannelEvent(event: ChannelEvent): Promise<void> {
    if (event.state === ReservationState.CANCELLED) {
      await this.repository.moveTo(event.reservationId, event.state);
    }
  }

  private async move(id: string, to: ReservationState): Promise<void> {
    if (!(await this.repository.moveTo(id, to))) {
      throw new ConflictException(`Reservation ${id} cannot move to ${to} now`);
    }
  }
}
