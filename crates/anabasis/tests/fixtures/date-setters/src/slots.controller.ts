import { Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

export const HOLD_MS = 60 * 1000;

@Controller('slots')
export class SlotsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/hold')
  async hold(@Param('id') id: string) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    const now = new Date();
    // Backdates the stamp this run writes: no longer the clock.
    now.setHours(0);
    if (Date.now() - (slot.heldAt?.getTime() ?? 0) >= HOLD_MS) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: now } }); // uncovered: value
    }
  }
}
