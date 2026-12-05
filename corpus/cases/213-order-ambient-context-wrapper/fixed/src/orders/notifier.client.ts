import { Injectable } from '@nestjs/common';
import { setHeader } from '../common/metadata.js';

@Injectable()
export class NotifierClient {
  async orderChanged(orderId: string, event: string): Promise<void> {
    const headers: Record<string, string> = {};
    setHeader(headers, 'x-order-id', orderId);
    setHeader(headers, 'x-order-event', event);
    void headers;
  }
}
