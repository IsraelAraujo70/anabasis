import type { ExpiryService } from './services/expiry.service.js';

/** Runs the expiry every `everyMs`; returns a function that stops it. */
export function startExpiryWorker(expiry: ExpiryService, everyMs = 60_000): () => void {
  const timer = setInterval(() => {
    expiry.expireUnpaid().catch((err) => console.error('order expiry failed', err));
  }, everyMs);
  return () => clearInterval(timer);
}
