import { ConflictException, Injectable } from '@nestjs/common';
import { InvoiceStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

@Injectable()
export class InvoicesService {
  constructor(private readonly prisma: PrismaService) {}

  create(customerId: string, amount: number) {
    return this.prisma.invoice.create({ data: { customerId, amount } });
  }

  /** Sends a draft to the customer. */
  async issue(id: string) {
    const issued = await this.prisma.invoice.updateMany({
      where: { id, status: InvoiceStatus.DRAFT },
      data: { status: InvoiceStatus.ISSUED },
    });
    if (issued.count === 0) {
      throw new ConflictException(`invoice ${id} is not a draft`);
    }
    return issued;
  }

  /** Records the customer's payment of an issued invoice. */
  async pay(id: string) {
    const paid = await this.prisma.invoice.updateMany({
      where: { id, status: { not: InvoiceStatus.DRAFT } },
      data: { status: InvoiceStatus.PAID },
    });
    if (paid.count === 0) {
      throw new ConflictException(`invoice ${id} was never issued`);
    }
    return paid;
  }

  /** Cancels an invoice nobody has paid. */
  async void(id: string) {
    const voided = await this.prisma.invoice.updateMany({
      where: { id, status: { in: [InvoiceStatus.DRAFT, InvoiceStatus.ISSUED] } },
      data: { status: InvoiceStatus.VOID },
    });
    if (voided.count === 0) {
      throw new ConflictException(`invoice ${id} is already paid or void`);
    }
    return voided;
  }
}
