import { Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

@Controller('slots')
export class SlotsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post()
  open() {
    return this.prisma.slot.create({ data: {} }); // expect: {"set": {"owner": 0, "touchedAt": {"now": true}}}
  }

  @Post(':id/claim')
  claim(@Param('id') id: string) {
    return this.prisma.slot.update({ where: { id }, data: { owner: 1 } }); // expect: {"set": {"owner": 1, "touchedAt": {"now": true}}}
  }

  @Post(':id/note')
  note(@Param('id') id: string) {
    return this.prisma.slot.update({ where: { id }, data: { note: 'seen' } }); // expect: {"set": {"touchedAt": {"now": true}}}
  }

  @Post(':id/clear')
  clear(@Param('id') id: string) {
    return this.prisma.slot.updateMany({ where: { id }, data: { touchedAt: null } }); // expect: {"set": {"touchedAt": null}}
  }
}
