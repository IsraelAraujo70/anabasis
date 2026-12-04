import { Type } from 'class-transformer';
import { IsArray, IsInt, IsOptional, IsString, ValidateNested } from 'class-validator';

export class CreateOrderItemDto {
  @IsString()
  sku!: string;

  @IsInt()
  quantity!: number;

  /** Bug: declares the `inventory` relation field, so ValidationPipe keeps it. */
  @IsOptional()
  inventory?: Record<string, unknown>;
}

export class CreateOrderDto {
  @IsString()
  customerId!: string;

  @IsInt()
  totalCents!: number;

  @IsArray()
  @ValidateNested({ each: true })
  @Type(() => CreateOrderItemDto)
  items!: CreateOrderItemDto[];
}

export class UpdateOrderItemPatchDto {
  @IsOptional()
  @IsString()
  sku?: string;

  @IsOptional()
  @IsInt()
  quantity?: number;

  /** Bug: declares the `inventory` relation field, so ValidationPipe keeps it. */
  @IsOptional()
  inventory?: Record<string, unknown>;
}

export class UpdateOrderItemEntryDto {
  @IsString()
  id!: string;

  @ValidateNested()
  @Type(() => UpdateOrderItemPatchDto)
  patch!: UpdateOrderItemPatchDto;
}

export class ConfirmOrderItemsDto {
  @IsArray()
  @ValidateNested({ each: true })
  @Type(() => UpdateOrderItemEntryDto)
  items!: UpdateOrderItemEntryDto[];
}
