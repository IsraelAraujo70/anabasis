import { AsyncLocalStorage } from 'node:async_hooks';
import { BaseContext, SwappedContext } from './tx-context/index.js';
import * as namespaced from './tx-context/namespaced.js';

/** Reaches `BaseContext.storage` as `TenantContext.storage`. */
export class TenantContext extends BaseContext {}

export function resetSwapped(): void {
  SwappedContext.storage = new AsyncLocalStorage<object>();
}

export const handedOut = namespaced;
