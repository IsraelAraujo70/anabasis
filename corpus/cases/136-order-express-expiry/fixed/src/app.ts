import express, { type ErrorRequestHandler } from 'express';
import type { Services } from './container.js';
import { orderRoutes } from './routes/orders.js';
import { webhookRoutes } from './routes/webhooks.js';

const errors: ErrorRequestHandler = (err, _req, res, _next) => {
  const status = typeof err?.status === 'number' ? err.status : 500;
  res.status(status).json({ error: status === 500 ? 'internal error' : String(err.message) });
};

export function createApp(services: Services) {
  const app = express();
  app.use(express.json());
  app.use(orderRoutes(services.orders));
  app.use(webhookRoutes(services.payments));
  app.use(errors);
  return app;
}
