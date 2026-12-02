/**
 * The reservation status, mirrored from the database enum so the domain and
 * the API do not import the ORM's generated types.
 */
export enum ReservationState {
  PENDING = 'PENDING',
  CONFIRMED = 'CONFIRMED',
  CHECKED_IN = 'CHECKED_IN',
  COMPLETED = 'COMPLETED',
  CANCELLED = 'CANCELLED',
  NO_SHOW = 'NO_SHOW',
}

/**
 * For each status, the statuses a reservation may come from. A status with no
 * entry is never moved into by hand. The front desk and the channel manager
 * both go through this table.
 */
export const RESERVATION_PREDECESSORS: Partial<Record<ReservationState, readonly ReservationState[]>> = {
  [ReservationState.CONFIRMED]: [ReservationState.PENDING],
  [ReservationState.CHECKED_IN]: [ReservationState.CONFIRMED],
  [ReservationState.COMPLETED]: [ReservationState.CHECKED_IN],
  [ReservationState.CANCELLED]: [ReservationState.PENDING, ReservationState.CONFIRMED],
  [ReservationState.NO_SHOW]: [ReservationState.CONFIRMED],
};
