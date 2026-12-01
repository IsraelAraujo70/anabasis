import { BadRequestException, Body, Controller, Post } from '@nestjs/common';
import { ProductsRepo } from './products.repo.js';

interface CreateProductBody {
  sku: string;
  stock: number;
}

@Controller('products')
export class ProductsController {
  constructor(private readonly products: ProductsRepo) {}

  @Post()
  create(@Body() body: CreateProductBody) {
    if (body.stock < 0) {
      throw new BadRequestException('stock cannot be negative');
    }
    return this.products.create(body.sku, body.stock);
  }
}
