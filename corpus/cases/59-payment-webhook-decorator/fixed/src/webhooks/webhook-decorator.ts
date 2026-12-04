const WEBHOOK_EVENT_KEY = Symbol('WEBHOOK_EVENT');

/**
 * Local stub of a library decorator (such as `@StripeWebhookHandler` or
 * `@OnEvent`) that registers a provider method as a concurrent handler for
 * incoming payment webhook events.
 */
export function WebhookHandler(eventType: string): MethodDecorator {
  return (target, propertyKey) => {
    Reflect.defineMetadata(WEBHOOK_EVENT_KEY, eventType, target, propertyKey);
  };
}
