import { Injectable } from '@nestjs/common';
import { OrderItemDraft } from './order-item-draft.js';
import type { ConfirmOrderItemsDto, CreateOrderDto } from './orders.dto.js';
import { OrdersRepo } from './orders.repo.js';

@Injectable()
export class OrdersService {
  constructor(private readonly repo: OrdersRepo) {}

  create(dto: CreateOrderDto) {
    return this.repo.create(dto);
  }

  createQuick(customerId: string, totalCents: number, sku: string, quantity: number) {
    const draft = new OrderItemDraft({ sku, quantity });
    return this.repo.createQuick(customerId, totalCents, draft);
  }

  confirmWithItems(id: string, dto: ConfirmOrderItemsDto) {
    return this.repo.confirmWithItems(id, dto);
  }

  ship(id: string) {
    return this.repo.ship(id);
  }

  cancel(id: string) {
    return this.repo.cancel(id);
  }

  createInventory(sku: string) {
    return this.repo.createInventory(sku);
  }

  restock(id: string) {
    return this.repo.restock(id);
  }

  reserve(id: string) {
    return this.repo.reserve(id);
  }
}
