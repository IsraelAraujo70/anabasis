import { Controller, Param, Post } from '@nestjs/common';
import { AcctStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';
import { SideService } from './side.service.js';

@Controller('accts')
export class AcctsController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly side: SideService,
  ) {}

  @Post(':id/touch')
  touch(@Param('id') id: string) {
    void this.side.bumpBal(id); // case: field
  }

  @Post(':id/audit')
  audit(@Param('id') id: string) {
    void this.side.audit(id); // case: untracked
  }

  @Post('open')
  open() {
    void this.side.openAnother(); // case: create
  }

  @Post(':id/block')
  block(@Param('id') id: string) {
    void this.side.blockCard(id); // case: other-entity
  }

  @Post(':id/shut')
  shut(@Param('id') id: string) {
    void this.side.shutRetrying(id, 3); // case: recursion
  }

  @Post(':id/loop')
  loop(@Param('id') id: string) {
    void this.side.loopA(id); // case: cycle-a
  }

  @Post(':id/loop-back')
  loopBack(@Param('id') id: string) {
    void this.side.loopB(id); // case: cycle-b
  }

  @Post(':id/callback')
  callback(@Param('id') id: string) {
    void this.side.run(id, () => this.prisma.acct.update({ where: { id }, data: { status: AcctStatus.SHUT } })); // case: callback
  }

  @Post(':id/in-tx')
  async inTx(@Param('id') id: string) {
    await this.prisma.$transaction(async () => {
      void this.side.bumpBal(id); // case: in-transaction
    });
  }

  @Post(':id/closure')
  closure(@Param('id') id: string) {
    const bump = async () => {
      await this.prisma.acct.update({ where: { id }, data: { bal: { increment: 1 } } });
    };
    void bump(); // case: closure
  }
}
