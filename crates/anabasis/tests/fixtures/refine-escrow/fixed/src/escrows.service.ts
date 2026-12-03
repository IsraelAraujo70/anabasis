import { Injectable } from '@nestjs/common';
import { EscrowStatus, PrismaClient } from '@prisma/client';

@Injectable()
export class EscrowsService {
  constructor(private readonly prisma: PrismaClient) {}

  async create() {
    return this.prisma.escrow.create({
      data: { status: EscrowStatus.OPEN },
    });
  }

  async fund(id: string) {
    return this.prisma.escrow.updateMany({
      where: { id, status: EscrowStatus.OPEN },
      data: { status: EscrowStatus.FUNDED },
    });
  }

  async release(id: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Escrow" WHERE id = ${id} FOR UPDATE`;
      const row = await tx.escrow.findUnique({ where: { id } });
      if (!row || row.status !== EscrowStatus.FUNDED) {
        return;
      }
      await tx.escrow.update({
        where: { id },
        data: { status: EscrowStatus.RELEASED },
      });
    });
  }

  async refund(id: string) {
    return this.prisma.$transaction(async (tx) => {
      await tx.$queryRaw`SELECT id FROM "Escrow" WHERE id = ${id} FOR UPDATE`;
      const row = await tx.escrow.findUnique({ where: { id } });
      if (
        !row ||
        (row.status !== EscrowStatus.OPEN && row.status !== EscrowStatus.FUNDED)
      ) {
        return;
      }
      await tx.escrow.update({
        where: { id },
        data: { status: EscrowStatus.REFUNDED },
      });
    });
  }
}
