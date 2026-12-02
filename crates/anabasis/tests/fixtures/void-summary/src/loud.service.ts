import { Injectable } from '@nestjs/common';
import { AcctStatus } from './generated/prisma/enums.js';
import { PrismaClient } from './generated/prisma/client.js';
import { PrismaService } from './prisma.service.js';

const db = new PrismaClient();

/** Shuts an account through a client of its own. */
export class Shutter {
  static async shut(id: string) {
    await db.acct.update({ where: { id }, data: { status: AcctStatus.SHUT } });
  }
}

/** Has the service it is handed ping an account. */
export async function pingWith(service: { ping(id: string): Promise<void> }, id: string) {
  await service.ping(id);
}

@Injectable()
export class LoudService {
  constructor(private readonly prisma: PrismaService) {}

  async ping(id: string) {
    await this.prisma.acct.update({ where: { id }, data: { status: AcctStatus.SHUT } });
  }
}
