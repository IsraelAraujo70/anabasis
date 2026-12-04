import { Body, Controller, Param, Patch, Post } from '@nestjs/common';
import { OrdersService, type PartialOrderInput } from './orders.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create(@Body() body: { customerId: string; amountCents: number }) {
    return this.orders.create(body.customerId, body.amountCents);
  }

  @Patch(':id')
  patchDetails(@Param('id') id: string, @Body() body: PartialOrderInput) {
    return this.orders.patchDetails(id, body);
  }

  @Post(':id/confirm')
  confirm(@Param('id') id: string, @Body() body: PartialOrderInput) {
    return this.orders.confirm(id, body);
  }

  @Post(':id/ship')
  ship(@Param('id') id: string) {
    return this.orders.ship(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.orders.cancel(id);
  }

  @Post(':id/shipments')
  createShipment(@Param('id') orderId: string) {
    return this.orders.createShipment(orderId);
  }

  @Post('shipments/:id/dispatch')
  dispatchShipment(@Param('id') id: string) {
    return this.orders.dispatchShipment(id);
  }

  @Post('shipments/:id/deliver')
  deliverShipment(@Param('id') id: string) {
    return this.orders.deliverShipment(id);
  }

  @Post('shipments/:id/cancel')
  cancelShipment(@Param('id') id: string) {
    return this.orders.cancelShipment(id);
  }
}
