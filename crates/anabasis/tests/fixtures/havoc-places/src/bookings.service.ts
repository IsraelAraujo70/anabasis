import { Injectable } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class BookingsService {
  constructor(private readonly prisma: PrismaService) {}

  runSync() {
    return this.prisma.$executeRaw`CALL sync_bookings()`;
  }
}
