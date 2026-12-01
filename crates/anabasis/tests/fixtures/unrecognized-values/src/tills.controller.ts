import { Body, ConflictException, Controller, Param, Post } from '@nestjs/common';
import { Prisma } from './generated/prisma/client.js';
import { PrismaService } from './prisma.service.js';

interface AmountBody {
  amount: string;
}

/** Decimal.js arithmetic the model does not follow: any value, reported. */
@Controller('tills')
export class TillsController {
  constructor(private readonly prisma: PrismaService) {}

  @Post(':id/fee')
  async fee(@Param('id') id: string, @Body() body: AmountBody) {
    const amount = new Prisma.Decimal(body.amount);
    if (amount.lt('0.01')) { // expect: {"op": "if", "cond": {"cmp": ["body.amount", "<", {"dec": "0.01"}]}}
      throw new ConflictException('a fee is at least a cent');
    }
    const till = await this.prisma.till.findUniqueOrThrow({ where: { id } });
    if (till.cash.lt(amount)) { // expect: {"op": "if", "cond": {"cmp": ["till.cash", "<", "body.amount"]}}
      throw new ConflictException('not enough cash');
    }
    // `===` on a Decimal.js object compares references: never a number.
    if (till.cash === amount) { // expect: {"op": "if", "cond": "opaque"}
      throw new ConflictException('the same object');
    }
    // `>` on two Decimal.js objects compares their text: never a number.
    if (till.cash > amount) { // expect: {"op": "if", "cond": "opaque"}
      throw new ConflictException('compared as text');
    }
    switch (till.cash) {
      case amount: // expect: {"op": "if", "cond": "opaque"}
        throw new ConflictException('the same object');
    }
    if (till.cash.isNegative()) { // expect: {"op": "if", "cond": "opaque"}
      throw new ConflictException('-0 is negative to Decimal.js');
    }
    return this.prisma.till.update({ where: { id }, data: { cash: { decrement: amount.plus('0.50') } } }); // expect: {"op": "write", "set": {"cash": {"sub": {"plus": ["body.amount", {"dec": "0.5"}]}}}}
  }

  @Post(':id/interest')
  interest(@Param('id') id: string) {
    return this.prisma.till.update({ where: { id }, data: { cash: { multiply: '1.01' } } }); // uncovered: value
  }

  @Post(':id/scale')
  async scale(@Param('id') id: string) {
    const till = await this.prisma.till.findUniqueOrThrow({ where: { id } });
    return this.prisma.till.update({ where: { id }, data: { cash: till.cash.mul(2).toDecimalPlaces(2) } }); // uncovered: value
  }

  @Post(':id/float')
  float(@Param('id') id: string, @Body() body: AmountBody) {
    return this.prisma.till.update({ where: { id }, data: { cash: { increment: Number(body.amount) } } }); // uncovered: value
  }
}
