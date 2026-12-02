import { Router } from 'express';
import type { OrderService } from '../services/order.service.js';

export function orderRoutes(orders: OrderService): Router {
  const router = Router();

  router.post('/orders', async (req, res) => {
    const order = await orders.place({
      customerId: String(req.body.customerId),
      totalCents: Number(req.body.totalCents),
    });
    res.status(201).json(order);
  });

  router.get('/orders/:id', async (req, res) => {
    res.json(await orders.get(req.params.id));
  });

  router.post('/orders/:id/ship', async (req, res) => {
    await orders.ship(req.params.id);
    res.status(204).end();
  });

  return router;
}
