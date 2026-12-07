import { Module } from '@nestjs/common';
import { Subject } from 'rxjs';

export const ORDER_EVENTS = 'ORDER_EVENTS';

export interface OrderEvent {
  id: string;
  event: 'shipped' | 'cancelled';
}

@Module({
  providers: [
    {
      provide: ORDER_EVENTS,
      useFactory: () => new Subject<OrderEvent>(),
    },
  ],
  exports: [ORDER_EVENTS],
})
export class EventsModule {}
