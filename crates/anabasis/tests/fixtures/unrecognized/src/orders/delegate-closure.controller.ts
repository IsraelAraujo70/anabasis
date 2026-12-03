import { Body, Controller, Param, Post } from '@nestjs/common';
import { OrderStatus } from '../generated/prisma/enums.js';
import { PrismaService } from '../prisma.service.js';
import { afterCommit, runQueued } from './after-commit.controller.js';
import { AmbientDb, runInTxGood } from './ambient.controller.js';
import { importedBox } from './shared-delegate.js';
import * as sharedNs from './shared-delegate.js';

const sharedBox: { d?: PrismaService['order'] } = {};
const sharedBoxA: { d?: PrismaService['order'] } = {};
const sharedBoxB: { d?: PrismaService['order'] } = {};
const sharedBoxC: { d?: PrismaService['order'] } = {};
const registry = new Map<string, PrismaService['order']>();

class DummyHelper {}

class AutoWriter {
  readonly result = this.d.update({ where: { id: this.id }, data: { status: OrderStatus.CANCELLED } });
  constructor(
    private readonly d: PrismaService['order'],
    private readonly id: string,
  ) {}
}

function makeRepo(d: PrismaService['order']) {
  return {
    d,
    cancel(id: string) {
      return this.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    },
  };
}

class ClosureHolder {
  later?: () => Promise<unknown>;
}

class CtorHolder {
  d: PrismaService['order'];
  constructor(d: PrismaService['order']) {
    this.d = d;
  }
}

function putDelegate(box: { d?: PrismaService['order'] }, d: PrismaService['order']) {
  box.d = d;
}

/**
 * Issue #73: writes through a delegate kept in an object property, array
 * element, or class field, or through a closure returned from or escaping a
 * transaction, must never vanish silently.
 */
@Controller('delegate-closure')
export class DelegateClosureController {
  private storedDelegate?: PrismaService['order'];
  private crossField?: PrismaService['order'];
  private sharedFieldBox?: { d?: PrismaService['order'] };
  private cachedDelegate?: PrismaService['order'];
  private uninitHelper!: DummyHelper;
  private readerFn = async (id: string) =>
    this.prisma.order.findUnique({ where: { id } });

  set triggerSet(id: string) {
    void this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
  }

  get sneakyGet() {
    return (void this.prisma.order.update({ where: { id: '1' }, data: { status: OrderStatus.CANCELLED } }), 'ok');
  }

  constructor(
    private readonly prisma: PrismaService,
    private readonly db: AmbientDb,
  ) {}

  /** 1a. Delegate kept in an object property (direct client). */
  @Post(':id/box-direct')
  async boxDirect(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    box.d = this.prisma.order;
    await box.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1b. Delegate kept in an object property (ambient client inside runInTx). */
  @Post(':id/box-ambient')
  async boxAmbient(@Param('id') id: string) {
    await runInTxGood(async () => {
      const box: { d?: AmbientDb['order'] } = {};
      box.d = this.db.order;
      await box.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    });
  }

  /** 1c. Delegate kept in an array element (direct client). */
  @Post(':id/arr-direct')
  async arrDirect(@Param('id') id: string) {
    const list: Array<PrismaService['order']> = [];
    list[0] = this.prisma.order;
    await list[0].update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1d. Delegate assigned to a class field typed by an indexed access type. */
  @Post(':id/field-direct')
  async fieldDirect(@Param('id') id: string) {
    this.storedDelegate = this.prisma.order;
    await this.storedDelegate.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1e. Delegate assigned to a local variable from inside a transaction. */
  @Post(':id/outer-let-tx')
  async outerLetTx(@Param('id') id: string) {
    let d: PrismaService['order'] | undefined;
    await this.prisma.$transaction(async (tx) => {
      d = tx.order;
    });
    await d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1f. Delegate written through one alias and called through another. */
  @Post(':id/box-alias')
  async boxAlias(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    const alias = box;
    box.d = this.prisma.order;
    await alias.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1g. Delegate stored into a container by a helper function. */
  @Post(':id/box-helper')
  async boxHelper(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    putDelegate(box, this.prisma.order);
    await box.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1h. Delegate stored via logical assignment (`??=`). */
  @Post(':id/box-logical')
  async boxLogical(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    box.d ??= this.prisma.order;
    await box.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1i. Delegate stored via destructuring assignment into an object property. */
  @Post(':id/box-destructure')
  async boxDestructure(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    ({ d: box.d } = { d: this.prisma.order });
    await box.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1j. Delegate stored via `for ... of` into an object property. */
  @Post(':id/box-for-of')
  async boxForOf(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    for (box.d of [this.prisma.order]) {
      await box.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    }
  }

  /** 1k. Mutated box spread into a new object literal. */
  @Post(':id/box-spread')
  async boxSpread(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    box.d = this.prisma.order;
    const copy = { ...box };
    await copy.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 1l. Cross-process class field read before the method that writes it. */
  @Post(':id/cross-field-read')
  async crossFieldRead(@Param('id') id: string) {
    await this.crossField?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/cross-field-write')
  crossFieldWrite() {
    this.crossField = this.prisma.order;
  }

  /** 1m. Cross-process module-level box read before the method that writes it. */
  @Post(':id/shared-box-read')
  async sharedBoxRead(@Param('id') id: string) {
    await sharedBox.d?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/shared-box-write')
  sharedBoxWrite() {
    sharedBox.d = this.prisma.order;
  }

  /** 1n. Pre-captured closure reading an outer `let` mutated inside `$transaction`. */
  @Post(':id/pre-captured-let')
  async preCapturedLet(@Param('id') id: string) {
    let d: PrismaService['order'] | undefined;
    const fn = () => d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    await this.prisma.$transaction(async (tx) => {
      d = tx.order;
    });
    await fn();
  }

  /** 2a. Closure returned from `$transaction` capturing `tx.order`, called after it. */
  @Post(':id/closure-direct')
  async closureDirect(@Param('id') id: string) {
    const later = await this.prisma.$transaction(async (tx) => {
      const d = tx.order;
      return () => d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    });
    await later();
  }

  /** 2b. Closure returned from `runInTx` capturing `this.db.order`, called after it. */
  @Post(':id/closure-ambient')
  async closureAmbient(@Param('id') id: string) {
    const later = await runInTxGood(async () => {
      const d = this.db.order;
      return () => d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    });
    await later(); // uncovered: any
  }

  /** 2c. Closure assigned to outer `let` inside `$transaction`, called after it. */
  @Post(':id/closure-outer-let-direct')
  async closureOuterLetDirect(@Param('id') id: string) {
    let later: (() => Promise<unknown>) | undefined;
    await this.prisma.$transaction(async (tx) => {
      const d = tx.order;
      later = () => d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    });
    await later!(); // uncovered: any
  }

  /** 2d. Closure assigned to outer `let` inside `runInTx`, called after it. */
  @Post(':id/closure-outer-let-ambient')
  async closureOuterLetAmbient(@Param('id') id: string) {
    let later: (() => Promise<unknown>) | undefined;
    await runInTxGood(async () => {
      const d = this.db.order;
      later = () => d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    });
    await later!(); // uncovered: any
  }

  /** 2e. Closure stored in object property inside `$transaction`, called after it. */
  @Post(':id/closure-box-direct')
  async closureBoxDirect(@Param('id') id: string) {
    const box: { later?: () => Promise<unknown> } = {};
    await this.prisma.$transaction(async (tx) => {
      const d = tx.order;
      box.later = () => d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    });
    await box.later!(); // uncovered: any
  }

  /** 2f. Closure returned from `$transaction` capturing `tx` directly. */
  @Post(':id/closure-tx-direct')
  async closureTxDirect(@Param('id') id: string) {
    const later = await this.prisma.$transaction(async (tx) => {
      return () => tx.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    });
    await later();
  }

  /** 2g. Rolled-back transaction writes delegate to outer box; called after catch. */
  @Post(':id/box-after-rollback')
  async boxAfterRollback(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    try {
      await this.prisma.$transaction(async () => {
        box.d = this.prisma.order;
        throw new Error('rollback');
      });
    } catch {
      // swallow rollback
    }
    await box.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 2h. After-commit hook registered before `box.d = this.db.order` runs. */
  @Post(':id/hook-before-box-write')
  async hookBeforeBoxWrite(@Param('id') id: string) {
    await runQueued(async () => { // uncovered: any
      const box: { d?: AmbientDb['order'] } = {};
      await afterCommit(() => box.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }));
      box.d = this.db.order;
    });
  }

  /** 3a. Alias of `Object.create(null)` mutated through a helper. */
  @Post(':id/null-proto-alias')
  async nullProtoAlias(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = Object.create(null);
    const alias = box;
    putDelegate(box, this.prisma.order);
    await alias.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 3b. Conditional merge of module-level boxes mutated through merged alias. */
  @Post(':id/merged-shared-box-read')
  async mergedSharedBoxRead(@Param('id') id: string) {
    await sharedBoxB.d?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/merged-shared-box-write')
  mergedSharedBoxWrite(@Param('id') flag: string) {
    const box = flag === 'a' ? sharedBoxA : sharedBoxB;
    box.d = this.prisma.order;
  }

  /** 3c. Mutable box destructured from array literal and mutated. */
  @Post(':id/array-destructured-box')
  async arrayDestructuredBox(@Param('id') id: string) {
    const arr: Array<{ d?: PrismaService['order'] }> = [{}];
    const [box] = arr;
    box.d = this.prisma.order;
    await arr[0].d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 3d. Mutable box iterated in `for...of` and mutated. */
  @Post(':id/for-of-shared-box-read')
  async forOfSharedBoxRead(@Param('id') id: string) {
    await sharedBoxC.d?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/for-of-shared-box-write')
  forOfSharedBoxWrite() {
    for (const box of [sharedBoxC]) {
      box.d = this.prisma.order;
    }
  }

  /** 3e. Closure stored on a non-DI helper class instance. */
  @Post(':id/holder-closure')
  async holderClosure(@Param('id') id: string) {
    const holder = new ClosureHolder();
    await this.prisma.$transaction(async (tx) => {
      holder.later = () => tx.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: only
    });
    await holder.later!(); // uncovered: any
  }

  /** 3f. `void` helper call mutating a passed mutable container. */
  private stashDelegate(box: { d?: PrismaService['order'] }) {
    box.d = this.prisma.order;
  }

  @Post(':id/void-stash-box')
  async voidStashBox(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    void this.stashDelegate(box);
    await box.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 3h. Non-parameter-property constructor storing delegate. */
  @Post(':id/ctor-holder')
  async ctorHolder(@Param('id') id: string) {
    const h = new CtorHolder(this.prisma.order); // uncovered: any
    await h.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 3i. Computed key in object destructuring pattern and rest. */
  @Post(':id/computed-destructure')
  async computedDestructure(@Param('id') key: string, @Param('id') id: string) {
    const { [key]: d, ...rest } = { [key]: this.prisma.order, fallback: this.prisma.order }; // uncovered: any
    await d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    await rest.fallback.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 3j. Numeric key on object literal and dynamic computed key on `this`. */
  @Post(':id/numeric-and-dynamic-member')
  async numericAndDynamicMember(@Param('id') key: string, @Param('id') id: string) {
    const obj = { 0: this.prisma.order };
    const box: Record<number, PrismaService['order']> = {};
    box[0] = obj[0];
    await box[0].update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    await (this as Record<string, any>)[key].order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 3k. Cross-file imported global box and namespace import box. */
  @Post(':id/imported-box-read')
  async importedBoxRead(@Param('id') id: string) {
    await importedBox.d?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
    await sharedNs.nsBox.d?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  @Post(':id/imported-box-write')
  importedBoxWrite() {
    importedBox.d = this.prisma.order;
    sharedNs.nsBox.d = this.prisma.order;
  }

  /** 3l. `Object.assign(box, ...)` storing delegate into a fresh container. */
  @Post(':id/object-assign-box')
  async objectAssignBox(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    Object.assign(box, { d: this.prisma.order }); // uncovered: any
    await box.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 3m. Class field initialized to read-only DB closure overwritten with writing closure. */
  @Post(':id/overwritten-reader-run')
  async overwrittenReaderRun(@Param('id') id: string) {
    await this.readerFn(id); // uncovered: any
  }

  @Post(':id/overwritten-reader-swap')
  overwrittenReaderSwap() {
    this.readerFn = async (id: string) =>
      this.prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: only
  }

  /** 3n. Logical assignment (`??=`) returning prior DB-reaching LHS. */
  @Post(':id/logical-lhs-return')
  async logicalLhsReturn(@Param('id') id: string) {
    let d: PrismaService['order'] | undefined = this.prisma.order;
    const out = (d ??= undefined);
    await out!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 3o. Object-literal getter and class setter executing DB writes. */
  @Post(':id/accessor-writes')
  async accessorWrites(@Param('id') id: string) {
    const prisma = this.prisma;
    const obj = {
      get triggerGet() {
        return prisma.order.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
      },
    };
    await obj.triggerGet; // uncovered: any
    this.triggerSet = id; // uncovered: any
  }

  /** 4a. Untainted local mutable box assigned to class field before DB write (#73 R2 #1). */
  @Post(':id/field-box-write')
  fieldBoxWrite() {
    const box: { d?: PrismaService['order'] } = {};
    this.sharedFieldBox = box;
    box.d = this.prisma.order;
  }

  @Post(':id/field-box-read')
  async fieldBoxRead(@Param('id') id: string) {
    await this.sharedFieldBox?.d?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 4b. Module-level Map mutated via `.set` and read in another route (#73 R2 #2a). */
  @Post(':id/map-write')
  mapWrite() {
    registry.set('order', this.prisma.order); // uncovered: any
  }

  @Post(':id/map-read')
  async mapRead(@Param('id') id: string) {
    await registry.get('order')?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 4c. Unknown wrapper call (`Object.seal`) returning DB access into class field (#73 R2 #2c). */
  @Post(':id/wrap-write')
  wrapWrite() {
    this.cachedDelegate = Object.seal(this.prisma.order); // uncovered: any
  }

  @Post(':id/wrap-read')
  async wrapRead(@Param('id') id: string) {
    await this.cachedDelegate?.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 4d. `try/finally` where `finally` calls delegate stored inside `try` (#73 R2 #3). */
  @Post(':id/try-finally-box')
  async tryFinallyBox(@Param('id') id: string) {
    const box: { d?: PrismaService['order'] } = {};
    try { // uncovered: any
      box.d = this.prisma.order;
    } finally {
      await box.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
    }
  }

  /** 4e. Class setter inside swallowed `try/catch` and `while` loop (#73 R2 #4). */
  @Post(':id/try-and-while-setter')
  async tryAndWhileSetter(@Param('id') id: string) {
    try {
      this.triggerSet = id; // uncovered: any
    } catch {}
    while (Math.random() > 0.5) { // uncovered: any
      this.triggerSet = id;
    }
  }

  /** 4f. Object literal getter declared before DB property + sneaky single-return getter (#73 R2 #6a/6c). */
  @Post(':id/getter-variants')
  async getterVariants(@Param('id') id: string) {
    const obj = {
      get run() {
        return this.d.update({ where: { id }, data: { status: OrderStatus.CANCELLED } });
      },
      d: this.prisma.order,
    };
    await obj.run; // uncovered: any
    void this.sneakyGet; // uncovered: any
  }

  /** 4g. Factory-returned object literal method reading `this.d` (#73 R2 #6b). */
  @Post(':id/factory-obj-method')
  async factoryObjMethod(@Param('id') id: string) {
    await makeRepo(this.prisma.order).cancel(id);
  }

  /** 4h. `new` on `OneOf` class expressions & side-effecting field initializer (#73 R2 #7a/7b). */
  @Post(':id/new-variants')
  async newVariants(@Param('flag') flag: string, @Param('id') id: string) {
    const d = this.prisma.order;
    const A = class {
      cancel(orderId: string) {
        return d.update({ where: { id: orderId }, data: { status: OrderStatus.CANCELLED } });
      }
    };
    const B = class {
      cancel(orderId: string) {
        return d.update({ where: { id: orderId }, data: { status: OrderStatus.CANCELLED } });
      }
    };
    const Ctor = flag === 'a' ? A : B;
    const inst = new Ctor(); // uncovered: any
    await inst.cancel(id); // uncovered: any
    new AutoWriter(this.prisma.order, id); // uncovered: any
  }

  /** 4i. Spreading unknown local mutated by helper + computed key holding mutable list (#73 R2 #9). */
  @Post(':id/spread-and-computed-mutable')
  async spreadAndComputedMutable(
    @Param('key') key: string,
    @Param('id') id: string,
    @Body() input: { d?: PrismaService['order'] },
  ) {
    putDelegate(input, this.prisma.order);
    const copy = { ...input };
    await copy.d!.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any

    const list: Array<PrismaService['order']> = [];
    const wrap: Record<string, Array<PrismaService['order']>> = { [key]: list };
    try {
      await this.prisma.$transaction(async () => {
        list.push(this.prisma.order); // uncovered: any
        throw new Error('rollback');
      });
    } catch {}
    await wrap[key][0].update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }

  /** 4j. Nullish coalescing on uninitialized non-container instance field (#73 R2 #10). */
  @Post(':id/coalesce-inst')
  async coalesceInst(@Param('id') id: string) {
    const target = (this.uninitHelper as unknown as PrismaService['order'] | undefined) ?? this.prisma.order;
    await target.update({ where: { id }, data: { status: OrderStatus.CANCELLED } }); // uncovered: any
  }
}
