import { Injectable } from '@nestjs/common';
import { AcctStatus, CardStatus } from './generated/prisma/enums.js';
import { HELPERS } from './loud.service.js';
import { PrismaService } from './prisma.service.js';

@Injectable()
export class SideService {
  constructor(private readonly prisma: PrismaService) {}

  async bumpBal(id: string) {
    await this.prisma.acct.update({ where: { id }, data: { bal: { increment: 1 } } });
  }

  async audit(id: string) {
    await this.prisma.audit.create({ data: { acctId: id, text: 'seen' } });
    await this.prisma.acct.update({ where: { id }, data: { note: 'seen' } });
  }

  async openAnother() {
    await this.prisma.acct.create({ data: { bal: 0 } });
  }

  async blockCard(id: string) {
    await this.prisma.card.update({ where: { id }, data: { status: CardStatus.BLOCKED } });
  }

  async shutRetrying(id: string, left: number) {
    const acct = await this.prisma.acct.findUnique({ where: { id } });
    if (acct?.note === 'hold' && left > 0) {
      void this.shutRetrying(id, left - 1); // case: inner-retry
      return;
    }
    await this.prisma.acct.update({ where: { id }, data: { status: AcctStatus.SHUT } });
  }

  /** Shuts the account, then has its balance bumped: by `loopB`, which starts this again. */
  async loopA(id: string) {
    await this.prisma.acct.update({ where: { id }, data: { status: AcctStatus.SHUT } });
    void this.loopB(id);
  }

  async loopB(id: string) {
    await this.prisma.acct.update({ where: { id }, data: { bal: { increment: 1 } } });
    void this.loopA(id);
  }

  async ping(id: string) {
    await this.prisma.acct.update({ where: { id }, data: { bal: { increment: 1 } } });
  }

  async runTask(id: string, task: (id: string) => Promise<void>) {
    await this.prisma.audit.create({ data: { acctId: id, text: 'task' } });
    await task(id);
  }

  async runWith(id: string, helper: { shut(id: string): Promise<void> }) {
    await this.prisma.audit.create({ data: { acctId: id, text: 'helper' } });
    await helper.shut(id);
  }

  async dispatch(id: string, action: 'note' | 'shut') {
    const handlers = {
      note: async () => {
        await this.prisma.audit.create({ data: { acctId: id, text: 'note' } });
      },
      shut: async () => {
        await this.prisma.acct.update({ where: { id }, data: { status: AcctStatus.SHUT } });
      },
    };
    const handler = handlers[action];
    await handler();
  }

  async dispatchClass(id: string, action: 'noop' | 'shut') {
    await this.prisma.audit.create({ data: { acctId: id, text: action } });
    await HELPERS[action].shut(id);
  }

  async later(id: string, work: () => Promise<unknown>) {
    await this.prisma.audit.create({ data: { acctId: id, text: 'later' } });
    setTimeout(work, 1_000);
  }

  async run(id: string, work: () => Promise<unknown>) {
    await work();
    await this.prisma.audit.create({ data: { acctId: id, text: 'ran' } });
  }
}
