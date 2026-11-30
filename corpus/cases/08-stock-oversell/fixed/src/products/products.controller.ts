import { Body, Controller, Param, Post } from '@nestjs/common';
import { ProductsService } from './products.service.js';

interface CreateProductBody {
  sku: string;
  stock: number;
}

interface QuantityBody {
  quantity: number;
}

@Controller('products')
export class ProductsController {
  constructor(private readonly products: ProductsService) {}

  @Post()
  create(@Body() body: CreateProductBody) {
    return this.products.create(body.sku, body.stock);
  }

  @Post(':id/restock')
  restock(@Param('id') id: string, @Body() body: QuantityBody) {
    return this.products.restock(id, body.quantity);
  }

  @Post(':id/reserve')
  reserve(@Param('id') id: string, @Body() body: QuantityBody) {
    return this.products.reserve(id, body.quantity);
  }
}
