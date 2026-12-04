import { Controller, Param, Post } from '@nestjs/common';
import { OrderCleanupService } from './order-cleanup.service.js';

@Controller('order-cleanup')
export class OrderCleanupController {
  constructor(private readonly cleanup: OrderCleanupService) {}

  @Post(':id/expired')
  purgeExpired(@Param('id') id: string) {
    return this.cleanup.purgeExpired(id);
  }

  @Post(':id/cancelled')
  purgeCancelled(@Param('id') id: string) {
    return this.cleanup.purgeCancelled(id);
  }

  @Post(':id/archived')
  purgeArchived(@Param('id') id: string) {
    return this.cleanup.purgeArchived(id);
  }

  @Post(':id/duplicate')
  purgeDuplicate(@Param('id') id: string) {
    return this.cleanup.purgeDuplicate(id);
  }

  @Post(':id/stale')
  purgeStale(@Param('id') id: string) {
    return this.cleanup.purgeStale(id);
  }

  @Post(':id/test')
  purgeTest(@Param('id') id: string) {
    return this.cleanup.purgeTest(id);
  }
}
