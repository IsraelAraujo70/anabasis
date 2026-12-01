import type { Payment } from './src/generated/prisma/client.js';
import { GatewayClient } from './src/payments/gateway.client.js';
import { GatewayWebhookController } from './src/payments/gateway-webhook.controller.js';
import { answers, assume, callback, promise, provider } from './anabasis.js';

// What the card gateway did with each payment: charged the card (PAID) or
// declined it (FAILED). The database does not hold it.
const gateway = provider<Payment, 'PAID' | 'FAILED'>('gateway', ['PAID', 'FAILED']);

// A charge answers what the gateway did, or nothing (a timeout).
answers(gateway, GatewayClient.prototype.charge, (paymentId) => ({ id: paymentId }));
// Its webhook reports what it did with the payment it names.
callback(gateway, GatewayWebhookController.prototype.handle, (event) => ({
  row: { id: event.paymentId },
  outcome: event.status,
}));
// It says only what it did: FAILED only for a card it never charges.
assume(gateway, 'honest');

promise<Payment>('no-credit-back-for-a-charged-card', (p) => gateway(p) !== 'PAID' || p.creditReturned === 0);
