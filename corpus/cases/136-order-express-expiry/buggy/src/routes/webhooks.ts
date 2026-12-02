import { Router } from 'express';
import type { PaymentEvent, PaymentService } from '../services/payment.service.js';

export function webhookRoutes(payments: PaymentService): Router {
  const router = Router();

  router.post('/webhooks/payments', async (req, res) => {
    const changed = await payments.handle(req.body as PaymentEvent);
    res.status(changed ? 200 : 202).json({ changed });
  });

  return router;
}
