import { Controller, Param, Post } from '@nestjs/common';
import { BookingsService } from './bookings.service.js';
import { PrismaService } from './prisma.service.js';

@Controller('bookings')
export class BookingsController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly bookings: BookingsService,
  ) {}

  @Post()
  create() {
    return this.prisma.booking.create({ data: { amount: 0 } });
  }

  @Post(':id/confirm')
  confirm(@Param('id') id: string) {
    return this.prisma.booking.updateMany({
      where: { id, status: 'DRAFT' },
      data: { status: 'DONE' },
    });
  }

  @Post(':id/cancel')
  cancel(@Param('id') id: string) {
    return this.prisma.booking.updateMany({
      where: { id, status: 'DRAFT' },
      data: { status: 'CANCELLED' },
    });
  }

  @Post('sync')
  sync() {
    return this.bookings.runSync();
  }

  @Post('repair')
  async repair() {
    await this.prisma.$executeRaw`CALL repair_pending_bookings()`;
    await this.prisma.$executeRaw`CALL reconcile_bookings()`;
  }

  @Post(':id/close-with-parent')
  closeWithParent(@Param('id') id: string) {
    return this.prisma.booking.update({
      where: { id },
      data: {
        status: 'DONE',
        amount: { decrement: 1 },
        parent: { update: { amount: 0 } },
      },
    });
  }
}
