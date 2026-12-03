import { ConflictException, Controller, Post } from '@nestjs/common';
import { Prisma } from './generated/prisma/client.js';
import { AccountStatus, OrderStatus } from './generated/prisma/enums.js';
import { PrismaService } from './prisma.service.js';

@Controller('write-shapes')
export class WriteShapesController {
  private readonly condFieldPatch: Record<string, unknown> = process.env.FLAG
    ? { status: OrderStatus.SHIPPED }
    : {};
  private readonly r2Holder: Record<string, any> = {};

  constructor(private readonly prisma: PrismaService) {}

  // ---- Shape 1: conditional spread soundness negatives ----

  // Unknown object in one branch of a conditional spread must collapse to unknown.
  @Post('spread-unknown-branch')
  async spreadUnknownBranch(id: string, cond: boolean, unknownPatch: Record<string, unknown>) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(cond ? unknownPatch : {}),
      },
    });
  }

  // Computed key inside a conditional spread must collapse to unknown.
  @Post('spread-computed-key')
  async spreadComputedKey(id: string, cond: boolean, key: string) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(cond ? { [key]: OrderStatus.SHIPPED } : {}),
      },
    });
  }

  // Unknown status value inside a conditional spread must stay to: "unknown".
  @Post('spread-unknown-status')
  async spreadUnknownStatus(id: string, cond: boolean, nextStatus: OrderStatus) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(cond ? { status: nextStatus } : {}),
      },
    });
  }

  // Nested related-row write inside a conditional spread must not vanish.
  @Post('spread-nested-relation-write')
  async spreadNestedRelationWrite(id: string, cond: boolean) {
    await this.prisma.order.update({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(cond ? { account: { update: { status: AccountStatus.FROZEN } } } : {}),
      },
    });
  }

  // Mutating a conditional object before spreading it must collapse to unknown.
  @Post('spread-mutated-cond-obj')
  async spreadMutatedCondObj(id: string, cond: boolean, nextStatus: OrderStatus) {
    const patch: Record<string, unknown> = cond ? { status: OrderStatus.SHIPPED } : {};
    patch.status = nextStatus;
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...patch,
      },
    });
  }

  // An unknown spread after a conditional spread must override and collapse to unknown.
  @Post('spread-followed-by-unknown')
  async spreadFollowedByUnknown(id: string, cond: boolean, extra: Record<string, unknown>) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(cond ? { status: OrderStatus.SHIPPED } : {}),
        ...extra,
      },
    });
  }

  // Logical OR with an unknown LHS (`a || { status: SHIPPED }`) may spread `a`.
  @Post('spread-logical-or')
  async spreadLogicalOr(id: string, maybePatch: Record<string, unknown> | undefined) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(maybePatch || { status: OrderStatus.SHIPPED }),
      },
    });
  }

  // More than 8 conditional leaves (> MAX_COND_LEAVES) must collapse to unknown.
  @Post('spread-over-budget')
  async spreadOverBudget(id: string, a: boolean, b: boolean, c: boolean, d: boolean) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(a ? { status: OrderStatus.PAID } : {}),
        ...(b ? { status: OrderStatus.SHIPPED } : {}),
        ...(c ? { status: OrderStatus.CANCELLED } : {}),
        ...(d ? { status: OrderStatus.PENDING } : {}),
      },
    });
  }

  // Accessor (getter) inside a conditional spread must collapse to unknown.
  @Post('spread-getter')
  async spreadGetter(id: string, cond: boolean) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(cond
          ? {
              get status() {
                return OrderStatus.SHIPPED;
              },
            }
          : {}),
      },
    });
  }

  // Branch with a side-effecting DB read inside a conditional spread must collapse.
  @Post('spread-db-branch')
  async spreadDbBranch(id: string, cond: boolean) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...(cond ? { status: (await this.prisma.order.findUniqueOrThrow({ where: { id } })).status } : {}),
      },
    });
  }

  // ---- Shape 2: cast / where filter soundness negatives ----

  // Casting an unknown DTO field must NOT fabricate a status filter.
  @Post('cast-unknown-where')
  async castUnknownWhere(id: string, rawStatus: unknown) {
    await this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
      where: { id, status: rawStatus as OrderStatus },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // Mutating a read row's status before a cast CAS must NOT keep the stale read's CAS.
  @Post('cast-mutated-row')
  async castMutatedRow(id: string, rawStatus: OrderStatus) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException('not paid');
    }
    order.status = rawStatus;
    await this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
      where: { id, status: order.status as OrderStatus },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // `OR` containing a CAS or parent filter must NOT be lifted as a required guard.
  @Post('where-or-not-lifted')
  async whereOrNotLifted(id: string, accountId: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException('not paid');
    }
    await this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
      where: {
        id,
        accountId,
        OR: [{ status: order.status as OrderStatus }, { account: { status: AccountStatus.ACTIVE } }],
      },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // Opaque `where` with `AND` followed by an unknown spread must NOT lift `AND`.
  @Post('where-opaque-and-not-lifted')
  async whereOpaqueAndNotLifted(id: string, extraWhere: Record<string, unknown>) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException('not paid');
    }
    await this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
      where: {
        id,
        AND: [{ status: order.status as OrderStatus }],
        ...extraWhere,
      },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // ---- Shape 3: unawaited helper soundness negatives ----

  private async writeShipped(id: string) {
    await this.prisma.order.updateMany({
      where: { id },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  private shipRowsUnawaited(orders: { id: string; status: OrderStatus }[]) {
    for (const order of orders) {
      if (order.status === OrderStatus.PAID) {
        this.prisma.order.updateMany({ // uncovered: only
          where: { id: order.id },
          data: { status: OrderStatus.SHIPPED },
        });
      }
    }
  }

  private async asyncAssertAllPaid(orders: { status: OrderStatus }[]) {
    for (const order of orders) {
      if (order.status !== OrderStatus.PAID) {
        throw new ConflictException('not paid'); // expect: none
      }
    }
  }

  private async asyncAssertPaidSingle(order: { status: OrderStatus }) {
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException('not paid'); // expect: none
    }
  }

  // Unawaited DB-reaching helper must stay havoc + uncovered.
  @Post('unawaited-db-helper')
  async unawaitedDbHelper(id: string) {
    this.writeShipped(id); // uncovered: any
  }

  // Sync helper looping over rows that starts an unawaited DB write inside the loop.
  @Post('sync-helper-with-db-loop')
  async syncHelperWithDbLoop(accountId: string) {
    const orders = await this.prisma.order.findMany({ where: { accountId } });
    this.shipRowsUnawaited(orders); // uncovered: any
  }

  // Unawaited `async` throwing helper turns throws into rejected promises:
  // it must NOT emit a synchronous throw guard in the caller.
  @Post('unawaited-async-throw-helper')
  async unawaitedAsyncThrowHelper(accountId: string) {
    const orders = await this.prisma.order.findMany({ where: { accountId } });
    this.asyncAssertAllPaid(orders);
    for (const order of orders) {
      await this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
        where: { id: order.id },
        data: { status: OrderStatus.SHIPPED },
      });
    }
  }

  // Unawaited `async` single-row guard helper must NOT emit a throw guard either.
  @Post('unawaited-async-single-throw-helper')
  async unawaitedAsyncSingleThrowHelper(id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    this.asyncAssertPaidSingle(order);
    await this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
      where: { id },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // Unknown callback handed a DB-reaching helper must stay havoc + uncovered.
  @Post('unknown-callback-reaching-db')
  async unknownCallbackReachingDb(id: string, run: (fn: () => Promise<void>) => void) {
    run(() => this.writeShipped(id)); // uncovered: any
  }

  // ---- R1 soundness regression tests (#100 R1 #1-#7 + cast-lhs base note) ----

  // R1 #1: DB handle inside an object with a conditional spread must not vanish when spread onto an opaque object.
  @Post('r1-cond-obj-db-drop')
  async r1CondObjDbDrop(
    cond: boolean,
    extra: Record<string, unknown>,
    run: (arg: unknown) => void,
  ) {
    const holder = {
      ...(cond ? { status: OrderStatus.SHIPPED } : {}),
      db: this.prisma,
    };
    const merged = { ...extra, ...holder };
    run(merged); // uncovered: any
  }

  // R1 #1b: DB handle placed BEFORE a conditional spread must not be hidden inside CondObj.
  @Post('r1-db-before-cond-spread')
  async r1DbBeforeCondSpread(cond: boolean, run: (arg: unknown) => void) {
    const holder = {
      db: this.prisma,
      ...(cond ? { status: OrderStatus.SHIPPED } : {}),
    };
    run(holder); // uncovered: any
  }

  // R1 #2a: Non-sensitive conditional spread must not shadow an earlier DB-reaching function property.
  @Post('r1-non-sensitive-shadows-db')
  async r1NonSensitiveShadowsDb(id: string, dryRun: boolean) {
    const ops = {
      save: () =>
        this.prisma.order.updateMany({
          where: { id },
          data: { status: OrderStatus.SHIPPED },
        }),
      ...(dryRun ? { save: undefined } : {}),
    };
    const fn = ops.save;
    await fn?.(); // uncovered: any
  }

  // R1 #2b: Non-sensitive conditional spread must not strip Prisma.raw SQL taint.
  @Post('r1-non-sensitive-drops-sql')
  async r1NonSensitiveDropsSql(cond: boolean) {
    const q = {
      ...(cond ? { part: Prisma.raw(`1; UPDATE "Order" SET status = 'SHIPPED'`) } : {}),
    };
    await this.prisma.$executeRaw`SELECT ${q.part}`; // uncovered: any
  }

  // R1 #3: `(a && obj) ?? fallback` must not drop `fallback` when `a` may be nullish.
  @Post('r1-and-coalesce-spread')
  async r1AndCoalesceSpread(id: string, markShipped?: boolean) {
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: {
        ...((markShipped && { status: OrderStatus.SHIPPED }) ?? { status: OrderStatus.PENDING }),
      },
    });
  }

  private applyPatchWithDefault(id: string, patch = { status: OrderStatus.PENDING }) {
    return this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: { ...patch },
    });
  }

  // R1 #4: Default parameter receiving a CondObj with a Nullish leaf must not drop the default.
  @Post('r1-default-param-cond-obj')
  async r1DefaultParamCondObj(id: string, cond: boolean) {
    await this.applyPatchWithDefault(id, cond ? { status: OrderStatus.SHIPPED } : undefined);
  }

  // R1 #5: Class field initialized to a CondObj must be treated as mutable.
  @Post('r1-mutate-class-field')
  async r1MutateClassField(id: string, nextStatus: OrderStatus) {
    this.condFieldPatch.status = nextStatus;
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id, status: OrderStatus.PAID },
      data: { ...this.condFieldPatch },
    });
  }

  private checkPaidWrapper(order: { status: OrderStatus }) {
    return this.asyncAssertPaidSingle(order);
  }

  // R1 #6: Unawaited sync wrapper returning an `async` throwing helper must NOT emit a sync throw guard.
  @Post('r1-unawaited-async-wrapper')
  async r1UnawaitedAsyncWrapper(id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    this.checkPaidWrapper(order);
    await this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
      where: { id },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // R1 #7: `Promise.all([asyncGuard, dbWrite])` must NOT order the async rejection before the concurrent write.
  @Post('r1-promise-all-async-guard')
  async r1PromiseAllAsyncGuard(id: string) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    await Promise.all([
      this.asyncAssertPaidSingle(order),
      this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
        where: { id },
        data: { status: OrderStatus.SHIPPED },
      }),
    ]);
  }

  // Base note: cast around outer member assignment (`(<any>order.status) = rawStatus`) must invalidate CAS.
  @Post('r1-cast-member-lhs-assign')
  async r1CastMemberLhsAssign(id: string, rawStatus: OrderStatus) {
    const order = await this.prisma.order.findUniqueOrThrow({ where: { id } });
    if (order.status !== OrderStatus.PAID) {
      throw new ConflictException('not paid');
    }
    (<any>order.status) = rawStatus;
    await this.prisma.order.updateMany({ // expect: {"op":"write","where":"any","to":"SHIPPED"}
      where: { id, status: order.status as OrderStatus },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // ---- R2 soundness regression tests (#100 R2 #1, #2, #4) ----

  // R2 #1a: Value::Sql inside an opaque object must not drop a sibling DB handle.
  @Post('r2-opaque-sql-drops-db')
  async r2OpaqueSqlDropsDb(id: string, extra: Record<string, unknown>) {
    const obj: any = {
      db: this.prisma.order,
      part: Prisma.raw(`SELECT 1`),
      ...extra,
    };
    await obj.db.updateMany({ // uncovered: any
      where: { id },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // R2 #1b: Value::Mutable inside an opaque object must not drop a sibling Value::Sql.
  @Post('r2-opaque-mutable-drops-sql')
  async r2OpaqueMutableDropsSql(extra: Record<string, unknown>) {
    const box: Record<string, unknown> = {};
    box.x = 1;
    const obj = {
      ...extra,
      box,
      part: Prisma.raw(`1; UPDATE "Order" SET status = 'SHIPPED'`),
    };
    await this.prisma.$executeRaw`SELECT ${obj.part}`; // uncovered: any
  }

  // R2 #2a: Value::Reaching must not mask Value::Sql in `$executeRaw`.
  @Post('r2-merge-db-masks-sql')
  async r2MergeDbMasksSql(cond: boolean) {
    const q = cond ? this.prisma : Prisma.raw(`1; UPDATE "Order" SET status = 'SHIPPED'`);
    await this.prisma.$executeRaw`SELECT ${q}`; // uncovered: any
  }

  // R2 #2b: Value::Sql must not mask Value::Mutable aliasing across endpoints.
  @Post('r2-merge-sql-masks-mutable-stash')
  async r2MergeSqlMasksMutableStash(cond: boolean) {
    const alias: any = cond ? { q: Prisma.sql`SELECT 1` } : this.r2Holder;
    alias.db = this.prisma.order;
  }

  @Post('r2-merge-sql-masks-mutable-use')
  async r2MergeSqlMasksMutableUse(id: string) {
    await this.r2Holder.db.updateMany({ // uncovered: any
      where: { id },
      data: { status: OrderStatus.SHIPPED },
    });
  }

  // R2 #4: `Value::OneOf` containing `CondObj`s must be wrapped as `Mutable` when mutated.
  @Post('r2-oneof-condobj-mutated')
  async r2OneOfCondObjMutated(id: string, useA: boolean, nextStatus: OrderStatus) {
    const svc = useA ? new PatchA() : new PatchB();
    const p = svc.patch;
    p.status = nextStatus;
    await this.prisma.order.updateMany({ // uncovered: any
      where: { id },
      data: { status: p.status as OrderStatus },
    });
  }
}

class PatchA {
  get patch(): Record<string, unknown> {
    return process.env.A
      ? { status: OrderStatus.PAID, note: 'a' }
      : { status: OrderStatus.PAID };
  }
}

class PatchB {
  get patch(): Record<string, unknown> {
    return process.env.B
      ? { status: OrderStatus.PAID, note: 'b' }
      : { status: OrderStatus.PAID };
  }
}
