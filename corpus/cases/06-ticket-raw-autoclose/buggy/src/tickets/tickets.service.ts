import { ConflictException, Injectable } from '@nestjs/common';
import { TicketStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class TicketsService {
  constructor(private readonly prisma: PrismaService) {}

  open(subject: string, requester: string) {
    return this.prisma.ticket.create({ data: { subject, requester } });
  }

  /** An agent answered; the ball is in the customer's court. */
  async agentReplied(id: string) {
    await this.move(id, [TicketStatus.OPEN], TicketStatus.WAITING_ON_CUSTOMER);
  }

  /** The customer wrote back, even after the ticket was resolved. */
  async customerReplied(id: string) {
    await this.move(id, [TicketStatus.WAITING_ON_CUSTOMER, TicketStatus.RESOLVED], TicketStatus.OPEN);
  }

  async resolve(id: string) {
    await this.move(id, [TicketStatus.OPEN, TicketStatus.WAITING_ON_CUSTOMER], TicketStatus.RESOLVED);
  }

  async markSpam(id: string) {
    await this.move(id, [TicketStatus.OPEN], TicketStatus.SPAM);
  }

  private async move(id: string, from: TicketStatus[], to: TicketStatus) {
    const { count } = await this.prisma.ticket.updateMany({ where: { id, status: { in: from } }, data: { status: to } });
    if (count === 0) throw new ConflictException(`ticket ${id} cannot become ${to}`);
  }
}
