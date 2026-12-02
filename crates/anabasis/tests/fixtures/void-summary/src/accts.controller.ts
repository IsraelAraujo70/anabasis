import { Controller, Param, Post } from '@nestjs/common';
import { AcctStatus } from './generated/prisma/enums.js';
import { ArrowShutter, LoudService, pingWith, Shutter } from './loud.service.js';
import { PrismaService } from './prisma.service.js';
import { SideService } from './side.service.js';

@Controller('accts')
export class AcctsController {
  constructor(
    private readonly prisma: PrismaService,
    private readonly side: SideService,
    private readonly loud: LoudService,
  ) {}

  @Post(':id/either')
  either(@Param('id') id: string) {
    const target = id.startsWith('x') ? this.side : this.loud;
    void target.ping(id); // case: one-of
  }

  @Post(':id/bound')
  bound(@Param('id') id: string) {
    void this.side.runTask(id, pingWith.bind(null, this.loud)); // case: bound
  }

  @Post(':id/class')
  klass(@Param('id') id: string) {
    void this.side.runWith(id, Shutter); // case: class
  }

  @Post(':id/nested-class')
  nestedClass(@Param('id') id: string) {
    void this.side.runWith(id, { shut: (x: string) => this.loud.ping(x) }); // case: nested
  }

  @Post(':id/arrow-field')
  arrowField(@Param('id') id: string) {
    void this.side.runWith(id, new ArrowShutter()); // case: arrow-field
  }

  @Post(':id/later')
  later(@Param('id') id: string) {
    void this.side.later(id, () => this.loud.ping(id)); // case: library-callback
  }

  @Post(':id/class-table')
  classTable(@Param('id') id: string) {
    void this.side.dispatchClass(id, 'noop'); // case: class-table
  }

  @Post(':id/dispatch')
  dispatch(@Param('id') id: string) {
    void this.side.dispatch(id, 'note'); // case: computed-key
  }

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
