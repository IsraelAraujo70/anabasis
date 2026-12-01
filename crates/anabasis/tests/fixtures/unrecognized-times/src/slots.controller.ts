import { Body, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

export const HOLD_MS = 60 * 1000;

interface HoldBody {
  until: number;
  at: Date;
}

@Controller('slots')
export class SlotsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  open() {
    return this.prisma.slot.create({ data: {} }); // expect: {"set": {"heldAt": null}}
  }

  @Post(':id/hold')
  async hold(@Param('id') id: string) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    if (slot.heldAt !== null && slot.heldAt < new Date(Date.now() - HOLD_MS)) { // expect: {"cond": {"and": ["opaque", {"elapsed": "slot.heldAt", "ms": 60001}]}}
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } }); // expect: {"set": {"heldAt": {"now": true}}}
    }
  }

  @Post(':id/early-clock')
  async earlyClock(@Param('id') id: string) {
    const now = Date.now();
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    if (now - (slot.heldAt?.getTime() ?? 0) >= HOLD_MS) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
  }

  @Post(':id/same-instant')
  async sameInstant(@Param('id') id: string) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    if (slot.heldAt?.getTime() === Date.now()) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: null } }); // expect: {"set": {"heldAt": null}}
    }
  }

  @Post(':id/two-fields')
  async twoFields(@Param('id') id: string) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    if ((slot.heldAt?.getTime() ?? 0) < slot.createdAt.getTime()) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
  }

  @Post(':id/deadline')
  async deadline(@Param('id') id: string, @Body() body: HoldBody) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    if ((slot.heldAt?.getTime() ?? 0) + HOLD_MS < body.until) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
  }

  @Post(':id/scaled')
  async scaled(@Param('id') id: string) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    if ((Date.now() - (slot.heldAt?.getTime() ?? 0)) * 2 > HOLD_MS) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
  }

  @Post('sweep')
  async sweep() {
    const slots = await this.prisma.slot.findMany({});
    const now = Date.now();
    for (const slot of slots) {
      // Read once, before the loop: after the first update, an old reading.
      if (now - (slot.heldAt?.getTime() ?? 0) >= HOLD_MS) { // uncovered: only
        await this.prisma.slot.update({ where: { id: slot.id }, data: { heldAt: new Date() } });
      }
    }
  }

  @Post(':id/concat')
  async concat(@Param('id') id: string) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    // A Date plus a number is a string.
    if (Date.now() > (slot.heldAt as unknown as number) + HOLD_MS) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
  }

  @Post(':id/no-fallback')
  async noFallback(@Param('id') id: string) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    // No instant: undefined + HOLD_MS is NaN, and the test is false.
    if (Date.now() >= (slot.heldAt?.getTime() as number) + HOLD_MS) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
  }

  @Post(':id/as-text')
  async asText(@Param('id') id: string) {
    const slot = await this.prisma.slot.findUniqueOrThrow({ where: { id } });
    const cutoff = new Date(Date.now() - HOLD_MS);
    if ((slot.heldAt?.toISOString() ?? '') < cutoff.toISOString()) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
    if (`${slot.heldAt?.getTime() ?? 0}` < `${Date.now() - HOLD_MS}`) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
    if (String(slot.heldAt?.getTime() ?? 0) < String(Date.now() - HOLD_MS)) { // uncovered: only
      await this.prisma.slot.update({ where: { id }, data: { heldAt: new Date() } });
    }
  }

  @Post(':id/note')
  note(@Param('id') id: string) {
    // Touches no tracked field, but a run that lost the lease must not do it.
    return this.prisma.slot.update({ where: { id }, data: { note: 'seen' } }); // expect: {"op": "write", "where": "any"}
  }

  @Post(':id/given')
  given(@Param('id') id: string, @Body() body: HoldBody) {
    return this.prisma.slot.update({ where: { id }, data: { heldAt: body.at } }); // uncovered: value
  }

  @Post(':id/ahead')
  ahead(@Param('id') id: string) {
    return this.prisma.slot.update({ where: { id }, data: { heldAt: new Date(Date.now() + HOLD_MS) } }); // uncovered: value
  }
}
