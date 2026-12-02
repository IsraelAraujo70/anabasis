import { AsyncLocalStorage } from 'node:async_hooks';

/** The shape modeled, but a namespace import hands the class out. */
export class NamespacedContext {
  static readonly storage = new AsyncLocalStorage<object>();

  static current(): object | undefined {
    return NamespacedContext.storage.getStore();
  }
}
