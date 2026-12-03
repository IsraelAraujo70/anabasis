import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrdersService } from './orders.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create(@Body() body: { batchId: string; totalCents: number }) {
    return this.orders.create(body.batchId, body.totalCents);
  }

  @Post(':id/pay')
  pay(@Param('id') id: string) {
    return this.orders.pay(id);
  }

  @Post('batches/:batchId/ship')
  shipBatch(@Param('batchId') batchId: string) {
    return this.orders.shipBatch(batchId);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.orders.cancel(id);
  }
}
