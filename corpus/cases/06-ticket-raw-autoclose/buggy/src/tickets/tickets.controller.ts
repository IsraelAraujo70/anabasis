import { Body, Controller, HttpCode, Param, Post } from '@nestjs/common';
import { TicketsService } from './tickets.service.js';

@Controller('tickets')
export class TicketsController {
  constructor(private readonly tickets: TicketsService) {}

  @Post()
  open(@Body() body: { subject: string; requester: string }) {
    return this.tickets.open(body.subject, body.requester);
  }

  @Post(':id/agent-replies')
  @HttpCode(204)
  agentReplied(@Param('id') id: string) {
    return this.tickets.agentReplied(id);
  }

  @Post(':id/customer-replies')
  @HttpCode(204)
  customerReplied(@Param('id') id: string) {
    return this.tickets.customerReplied(id);
  }

  @Post(':id/resolve')
  @HttpCode(204)
  resolve(@Param('id') id: string) {
    return this.tickets.resolve(id);
  }

  @Post(':id/spam')
  @HttpCode(204)
  markSpam(@Param('id') id: string) {
    return this.tickets.markSpam(id);
  }
}
