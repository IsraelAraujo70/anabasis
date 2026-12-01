import type { SeatHold } from './src/generated/prisma/client.js';
import { promise } from './anabasis.js';

// Two different holds of one seat are never both active.
promise<SeatHold>('one-active-hold-per-seat', (a, b) => a.seatId !== b.seatId || a.status !== 'ACTIVE' || b.status !== 'ACTIVE');
