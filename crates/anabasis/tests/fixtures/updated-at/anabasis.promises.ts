import type { Slot } from './src/generated/prisma/client.js';
import { lease } from './anabasis.js';

lease<Slot>('slot-touch', (s) => s.touchedAt, 60_000);
