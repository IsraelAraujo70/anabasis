import { Body, Controller, Get, Param, Patch } from '@nestjs/common';
import { AdminPaymentsService, type StatusOverride } from './admin-payments.service.js';

/**
 * The back office. Support staff fix a payment by hand when the provider and
 * the books disagree; every override is reviewed afterwards from its note.
 */
@Controller('admin/payments')
export class AdminPaymentsController {
  constructor(private readonly admin: AdminPaymentsService) {}

  @Get(':id')
  show(@Param('id') id: string) {
    return this.admin.show(id);
  }

  @Patch(':id/status')
  overrideStatus(@Param('id') id: string, @Body() body: StatusOverride) {
    return this.admin.overrideStatus(id, body);
  }
}
