import { Controller, Param, Post } from '@nestjs/common';
import { EscrowsService } from './escrows.service';

@Controller('escrows')
export class EscrowsController {
  constructor(private readonly escrows: EscrowsService) {}

  @Post()
  create() {
    return this.escrows.create();
  }

  @Post(':id/fund')
  fund(@Param('id') id: string) {
    return this.escrows.fund(id);
  }

  @Post(':id/release')
  release(@Param('id') id: string) {
    return this.escrows.release(id);
  }

  @Post(':id/refund')
  refund(@Param('id') id: string) {
    return this.escrows.refund(id);
  }
}
