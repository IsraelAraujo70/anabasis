import { Controller } from '@nestjs/common';
import { EventPattern, Payload } from '@nestjs/microservices';
import { lockAccount } from '../accounts/account-lock.js';
import { AccountStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';

/** Published by the risk engine on the `risk.decisions` Kafka topic. */
export interface RiskDecision {
  accountId: string;
  verdict: 'fraud' | 'clear';
}

@Controller()
export class RiskDecisionsConsumer {
  constructor(private readonly prisma: PrismaService) {}

  /** A fraud verdict suspends the account until support reviews it. */
  @EventPattern('risk.decisions')
  async onDecision(@Payload() decision: RiskDecision): Promise<void> {
    if (decision.verdict !== 'fraud') return;
    await this.prisma.$transaction(async (tx) => {
      await lockAccount(tx, decision.accountId);
      const account = await tx.account.findUniqueOrThrow({ where: { id: decision.accountId } });
      if (account.status === AccountStatus.SUSPENDED) return;
      await tx.account.update({ where: { id: decision.accountId }, data: { status: AccountStatus.SUSPENDED } });
    });
  }
}
