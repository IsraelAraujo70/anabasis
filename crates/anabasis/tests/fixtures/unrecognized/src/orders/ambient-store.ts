import { AsyncLocalStorage } from 'node:async_hooks';

/** A store another module owns: anything that imports it can enter it. */
export const sharedStore = new AsyncLocalStorage<object>();
