import { PrismaClient } from '../generated/prisma/client.js';
import { sharedStore } from './ambient-store.js';
import { exportedStore } from './ambient.controller.js';

const client = new PrismaClient();

/** An interceptor that puts its own transaction in stores it imports. */
export function interceptShared<T>(next: () => Promise<T>): Promise<T> {
  return client.$transaction((tx) => sharedStore.run(tx, next));
}

export function interceptExported<T>(next: () => Promise<T>): Promise<T> {
  return client.$transaction((tx) => exportedStore.run(tx, next));
}
