import { ConflictException, Injectable } from '@nestjs/common';
import { AccountStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma/prisma.service.js';
import { lockAccount } from './account-lock.js';

const MAX_FAILED_LOGINS = 5;
const LOCK_MINUTES = 15;

@Injectable()
export class AccountsService {
  constructor(private readonly prisma: PrismaService) {}

  create(email: string) {
    return this.prisma.account.create({ data: { email } });
  }

  /** Called by the login flow on a wrong password. Too many in a row lock the account for a while. */
  recordFailedLogin(id: string) {
    return this.prisma.$transaction(async (tx) => {
      await lockAccount(tx, id);
      const account = await tx.account.findUniqueOrThrow({ where: { id } });
      const failedLogins = account.failedLogins + 1;
      if (account.status === AccountStatus.ACTIVE && failedLogins >= MAX_FAILED_LOGINS) {
        return tx.account.update({
          where: { id },
          data: {
            status: AccountStatus.LOCKED,
            failedLogins,
            lockedUntil: new Date(Date.now() + LOCK_MINUTES * 60_000),
          },
        });
      }
      return tx.account.update({ where: { id }, data: { failedLogins } });
    });
  }

  /** Lifts a login lock whose time is up. Returns whether it did. */
  unlockIfExpired(id: string, now: Date) {
    return this.prisma.$transaction(async (tx) => {
      await lockAccount(tx, id);
      const account = await tx.account.findUniqueOrThrow({ where: { id } });
      if (account.status !== AccountStatus.LOCKED || !account.lockedUntil || account.lockedUntil > now) {
        return false;
      }
      await tx.account.update({
        where: { id },
        data: { status: AccountStatus.ACTIVE, failedLogins: 0, lockedUntil: null },
      });
      return true;
    });
  }

  /** Support decided a suspension was a mistake. */
  reinstate(id: string) {
    return this.prisma.$transaction(async (tx) => {
      await lockAccount(tx, id);
      const account = await tx.account.findUniqueOrThrow({ where: { id } });
      if (account.status !== AccountStatus.SUSPENDED) {
        throw new ConflictException(`account ${id} is ${account.status}, not suspended`);
      }
      return tx.account.update({ where: { id }, data: { status: AccountStatus.ACTIVE, failedLogins: 0 } });
    });
  }
}
