import { Body, ConflictException, Controller, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

interface ReadingBody {
  reading: number;
}

@Controller('meters')
export class MetersController {
  constructor(private readonly prisma: PrismaService) {}

  private step = 1;

  private offset() {
    return Math.round(Math.random() * 10);
  }

  @Post()
  create(@Body() body: ReadingBody) {
    return this.prisma.meter.create({ data: { reading: body.reading * 2 } }); // uncovered: value
  }

  @Post('copy')
  copy(@Body() body: ReadingBody) {
    return this.prisma.meter.create({ data: { ...body } }); // uncovered: value
  }

  @Post(':id/double')
  double(@Param('id') id: string) {
    return this.prisma.meter.update({ where: { id }, data: { reading: { multiply: 2 } } }); // uncovered: value
  }

  @Post(':id/replace')
  replace(@Param('id') id: string, @Body() body: ReadingBody) {
    return this.prisma.meter.update({ where: { id }, data: body }); // uncovered: value
  }

  @Post(':id/drift')
  drift(@Param('id') id: string) {
    return this.prisma.meter.update({ where: { id }, data: { reading: { increment: this.offset() } } }); // uncovered: value
  }

  @Post(':id/reset')
  reset(@Param('id') id: string) {
    return this.prisma.$executeRaw`UPDATE "Meter" SET reading = 0 WHERE id = ${id}`; // uncovered: value
  }

  /** A field the code assigns is not the value it starts with. */
  @Post(':id/bump')
  async bump(@Param('id') id: string) {
    this.step = this.step - 1;
    return this.prisma.meter.update({ where: { id }, data: { reading: { increment: this.step } } }); // uncovered: value
  }

  /** Only the top level and `AND` of a filter are read: the `NOT` is dropped. */
  @Post(':id/tick')
  tick(@Param('id') id: string) {
    return this.prisma.meter.updateMany({ // expect: {"match": [{"field": "reading", "op": ">=", "value": 5}]}
      where: { id, reading: { gte: 5 }, NOT: { reading: { gt: 9 } } },
      data: { reading: { decrement: 1 } },
    });
  }

  /** A field the read does not select is not there: the test is opaque. */
  @Post(':id/trim')
  async trim(@Param('id') id: string) {
    const meter = await this.prisma.meter.findUniqueOrThrow({ where: { id }, select: { id: true } });
    if (meter.reading > 3) { // expect: {"op": "if", "cond": "opaque"}
      throw new ConflictException('too high');
    }
    return this.prisma.meter.update({ where: { id }, data: { reading: { decrement: 1 } } });
  }
}
