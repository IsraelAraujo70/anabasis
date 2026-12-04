/**
 * Internal scalar domain model for an order item: constructed in memory from
 * named scalar properties only, carrying no Prisma relation keys.
 */
export class OrderItemDraft {
  readonly sku: string;
  readonly quantity: number;

  constructor(props: { sku: string; quantity: number }) {
    this.sku = props.sku;
    this.quantity = props.quantity;
  }
}
