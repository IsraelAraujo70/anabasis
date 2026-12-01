import { Injectable, NotFoundException } from '@nestjs/common';
import { Prisma, type PaymentStatus } from '../generated/prisma/client.js';
import { PrismaService } from '../prisma/prisma.service.js';

export interface StatusOverride {
  status: string;
  note: string;
}

@Injectable()
export class AdminPaymentsService {
  constructor(private readonly prisma: PrismaService) {}

  async show(id: string) {
    const payment = await this.prisma.payment.findUnique({ where: { id } });
    if (!payment) throw new NotFoundException(`payment ${id}`);
    return payment;
  }

  /** Sets any status: the staff member answers for it in the note. */
  async overrideStatus(id: string, override: StatusOverride) {
    try {
      return await this.prisma.payment.update({
        where: { id },
        data: { status: override.status as PaymentStatus, note: override.note },
      });
    } catch (error) {
      if (error instanceof Prisma.PrismaClientKnownRequestError && error.code === 'P2025') {
        throw new NotFoundException(`payment ${id}`);
      }
      throw error;
    }
  }
}
