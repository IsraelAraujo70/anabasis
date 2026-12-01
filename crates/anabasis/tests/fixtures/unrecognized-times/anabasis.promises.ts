import type { Slot } from './src/generated/prisma/client.js';
import { lease } from './anabasis.js';
import { HOLD_MS } from './src/slots.controller.js';

lease<Slot>('slot-hold', (s) => s.heldAt, HOLD_MS);
