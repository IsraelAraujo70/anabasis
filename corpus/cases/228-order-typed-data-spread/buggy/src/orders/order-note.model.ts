import { randomUUID } from 'node:crypto';

export class OrderNoteModel {
  id: string;
  orderId: string;
  message: string;
  order?: unknown;

  constructor(input: { orderId: string; message: string }) {
    this.id = randomUUID();
    this.orderId = input.orderId;
    this.message = input.message;
  }
}
