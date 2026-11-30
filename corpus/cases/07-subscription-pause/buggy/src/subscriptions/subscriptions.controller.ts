import { Body, Controller, HttpCode, Param, Post } from '@nestjs/common';
import { SubscriptionsService } from './subscriptions.service.js';

@Controller('subscriptions')
export class SubscriptionsController {
  constructor(private readonly subscriptions: SubscriptionsService) {}

  @Post()
  start(@Body() body: { customerId: string; priceCents: number }) {
    return this.subscriptions.start(body.customerId, body.priceCents);
  }

  @Post(':id/pause')
  pause(@Param('id') id: string) {
    return this.subscriptions.pause(id);
  }

  @Post(':id/resume')
  resume(@Param('id') id: string) {
    return this.subscriptions.resume(id);
  }

  @Post(':id/cancel')
  @HttpCode(204)
  cancel(@Param('id') id: string) {
    return this.subscriptions.cancel(id);
  }
}
