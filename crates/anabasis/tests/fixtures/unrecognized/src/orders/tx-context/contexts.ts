import { AsyncLocalStorage } from 'node:async_hooks';
import { replaced } from '@acme/decorators';

/** The shape modeled (#121): a static store, a helper, nothing else. */
export class GoodContext {
  static readonly storage = new AsyncLocalStorage<object>();

  private constructor() {}

  static current(): object | undefined {
    return GoodContext.storage.getStore();
  }
}

/** A second static method enters the store with anything. */
export class LeakyContext {
  static readonly storage = new AsyncLocalStorage<object>();

  static current(): object | undefined {
    return this.storage.getStore();
  }

  static enter<T>(value: object, work: () => T): T {
    return this.storage.run(value, work);
  }
}

/** A subclass reaches the store as its own static field. */
export class BaseContext {
  static readonly storage = new AsyncLocalStorage<object>();

  static current(): object | undefined {
    return BaseContext.storage.getStore();
  }
}

/** Some code puts another store in the field. */
export class SwappedContext {
  static storage = new AsyncLocalStorage<object>();

  static current(): object | undefined {
    return SwappedContext.storage.getStore();
  }
}

/** The helper is async: its value is a promise, always truthy. */
export class AsyncHelperContext {
  static readonly storage = new AsyncLocalStorage<object>();

  static async current(): Promise<object | undefined> {
    return AsyncHelperContext.storage.getStore();
  }
}

/** A decorator on the helper may replace it with code that enters the store. */
export class DecoratedContext {
  static readonly storage = new AsyncLocalStorage<object>();

  @replaced()
  static current(): object | undefined {
    return DecoratedContext.storage.getStore();
  }
}

/** A namespace merged into the class replaces its helper. */
export class MergedContext {
  static readonly storage = new AsyncLocalStorage<object>();

  static current(): object | undefined {
    return MergedContext.storage.getStore();
  }
}
// biome-ignore lint: the merge is the point
export namespace MergedContext {
  export const late = true;
}

/** A store that is never empty: `getStore()` always joins. */
export class DefaultedContext {
  static readonly storage = new AsyncLocalStorage<object>({ defaultValue: {} } as never);

  static current(): object | undefined {
    return DefaultedContext.storage.getStore();
  }
}

/** A constructor with a rest parameter, whose decorator gets the class. */
export class RestCtorContext {
  static readonly storage = new AsyncLocalStorage<object>();

  constructor(@replaced() ..._args: unknown[]) {}

  static current(): object | undefined {
    return RestCtorContext.storage.getStore();
  }
}

/** The modeled shape, imported through barrels that may give another binding. */
export class ShadowedContext {
  static readonly storage = new AsyncLocalStorage<object>();

  static current(): object | undefined {
    return ShadowedContext.storage.getStore();
  }
}

/** The modeled shape, imported through a barrel that also re-exports a package. */
export class ExternalContext {
  static readonly storage = new AsyncLocalStorage<object>();

  static current(): object | undefined {
    return ExternalContext.storage.getStore();
  }
}
