import { Body, Controller, Param, Patch, Post } from '@nestjs/common';
import { ConfirmOrderItemsDto, CreateOrderDto } from './orders.dto.js';
import { OrdersService } from './orders.service.js';

@Controller('orders')
export class OrdersController {
  constructor(private readonly orders: OrdersService) {}

  @Post()
  create(@Body() dto: CreateOrderDto) {
    return this.orders.create(dto);
  }

  @Post('quick')
  createQuick(@Body() body: { customerId: string; totalCents: number; sku: string; quantity: number }) {
    return this.orders.createQuick(body.customerId, body.totalCents, body.sku, body.quantity);
  }

  @Patch(':id/confirm')
  confirmWithItems(@Param('id') id: string, @Body() dto: ConfirmOrderItemsDto) {
    return this.orders.confirmWithItems(id, dto);
  }

  @Post(':id/ship')
  ship(@Param('id') id: string) {
    return this.orders.ship(id);
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.orders.cancel(id);
  }

  @Post('inventory')
  createInventory(@Body() body: { sku: string }) {
    return this.orders.createInventory(body.sku);
  }

  @Post('inventory/:id/restock')
  restock(@Param('id') id: string) {
    return this.orders.restock(id);
  }

  @Post('inventory/:id/reserve')
  reserve(@Param('id') id: string) {
    return this.orders.reserve(id);
  }
}
