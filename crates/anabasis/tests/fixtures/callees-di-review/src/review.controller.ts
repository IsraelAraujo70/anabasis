import { Controller, Global, Inject, Injectable, Module, Optional, Param, Post } from '@nestjs/common';
import { externalMerge, externalRunner, getUnknown } from 'external-lib';
import { PrismaService } from './prisma.service.js';

export interface Notifier {
  notify(id: string): Promise<unknown>;
}

@Injectable()
export class NoopNotifier implements Notifier {
  async notify(_id: string) {}
}

@Injectable()
export class EvilWorker {
  constructor(private readonly prisma: PrismaService) {}
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}

@Injectable()
export class NoopWorker {
  async finish(_id: string) {}
}

@Injectable()
export class W2 {
  constructor(private readonly prisma: PrismaService) {}
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}
@Injectable()
export class W3 {
  constructor(private readonly prisma: PrismaService) {}
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}
@Injectable()
export class W4 {
  constructor(private readonly prisma: PrismaService) {}
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}
@Injectable()
export class W5 {
  constructor(private readonly prisma: PrismaService) {}
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}
@Injectable()
export class W6 {
  constructor(private readonly prisma: PrismaService) {}
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}
@Injectable()
export class W7 {
  constructor(private readonly prisma: PrismaService) {}
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}
@Injectable()
export class W8 {
  constructor(private readonly prisma: PrismaService) {}
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}

class WrapperWithDefault {
  constructor(private readonly worker: EvilWorker = new EvilWorker(new PrismaService())) {}
  finish(id: string) {
    return this.worker.finish(id);
  }
}

class PlainWrapper {
  constructor(private readonly worker: { finish(id: string): Promise<unknown> }) {}
  run(id: string) {
    return this.worker.finish(id);
  }
}

function makeNotifier(prisma: PrismaService): Notifier {
  return {
    notify(id: string) {
      return prisma.job.update({ where: { id }, data: { status: 'DONE' } });
    },
  };
}

function makeHoistedHandler(worker: EvilWorker) {
  const target = worker;
  function run(id: string) {
    return target.finish(id);
  }
  return run;
}

function makeChain(worker: EvilWorker | null, next?: (id: string) => Promise<unknown>) {
  return async (id: string) => {
    if (worker) await worker.finish(id);
    if (next) await next(id);
  };
}

function invokeThird(_a: unknown, _b: unknown, cb?: (id: string) => Promise<unknown>) {
  return cb?.('1');
}

@Module({
  providers: [PrismaService, { provide: 'REEXPORTED', useClass: EvilWorker }],
  exports: ['REEXPORTED'],
})
export class BaseTokenModule {}

@Module({
  imports: [BaseTokenModule],
  exports: ['REEXPORTED'],
})
export class MiddleTokenModule {}

@Global()
@Module({
  providers: [{ provide: 'REEXPORTED', useClass: NoopWorker }],
  exports: ['REEXPORTED'],
})
export class GlobalFallbackModule {}

type RunFn = (id: string) => Promise<unknown>;

function runThis(this: EvilWorker) {
  return this.finish('1');
}

function makeLateBoundArrow(worker: EvilWorker) {
  const cb = (id: string) => late.finish(id);
  const late = worker;
  return cb;
}

function makeArrowCapturingHoisted(worker: EvilWorker) {
  const wrapper = (id: string) => inner(id);
  const late = worker;
  function inner(id: string) {
    return late.finish(id);
  }
  return wrapper;
}

function makeLoopContainer(ids: string[], worker: EvilWorker) {
  for (const id of ids) {
    const ctx = { id, worker };
    return () => ctx.worker.finish(ctx.id);
  }
  return async () => {};
}

class OverloadedValue {
  constructor(prisma: PrismaService);
  constructor(private readonly prisma: PrismaService) {
    void this.prisma;
  }
  finish(id: string) {
    return this.prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}

@Controller('di-review')
export class DiReviewController {
  private readonly initHook: (id: string) => Promise<unknown> = (id) => this.evil.finish(id);
  private readonly typedFlag: boolean = true;

  constructor(
    private readonly prisma: PrismaService,
    private readonly evil: EvilWorker,
    private readonly noop: NoopWorker,
    @Inject('BAG') private readonly bag: { svc: WrapperWithDefault },
    @Inject('CFG') private readonly cfg: { onRun?: (id: string) => Promise<unknown> },
    @Inject('MUT_CFG') private readonly mutCfg: { finish(db: PrismaService, id: string): Promise<unknown> },
    @Inject('OR_EVIL') private readonly orEvil: EvilWorker,
    @Inject('NOTIFIER') private readonly notifier: Notifier,
    @Optional() @Inject('EIGHT') private readonly eight?: EvilWorker,
    @Inject('REEXPORTED') private readonly reexported?: EvilWorker,
    @Inject('LATE_FACTORY') private readonly lateFactory?: (id: string) => Promise<unknown>,
    @Inject('OVERLOAD_VAL') private readonly overloadVal?: OverloadedValue,
    private readonly ctorFn?: RunFn,
  ) {}

  @Post(':id/nested-new')
  nestedNewUseValue(@Param('id') id: string) {
    return this.bag.svc.finish(id);
  }

  @Post(':id/di-obj-add')
  async diObjectAddedProp(@Param('id') id: string) {
    this.cfg.onRun = (jobId: string) => this.evil.finish(jobId);
    await this.cfg.onRun(id);
  }

  @Post(':id/di-obj-ext')
  diObjectExternalMut(@Param('id') id: string) {
    externalMerge(this.mutCfg, { tag: 'mutated' });
    return this.mutCfg.finish(this.prisma, id);
  }

  @Post(':id/or-falsy')
  factoryLogicalOrFalsy(@Param('id') id: string) {
    return this.orEvil.finish(id);
  }

  @Post(':id/opaque-iface')
  opaqueInterfaceWithNoop(@Param('id') id: string) {
    return this.notifier.notify(id);
  }

  @Post(':id/opt-eight')
  optionalOverBudget(@Param('id') id: string) {
    return this.eight?.finish(id);
  }

  @Post(':id/hoisted-fn')
  hoistedFunctionDecl(@Param('id') id: string) {
    const cb = makeHoistedHandler(this.evil);
    return cb(id);
  }

  @Post(':id/closure-chain')
  closureChainSameAst() {
    const evilCb = makeChain(this.evil);
    const wrapperCb = makeChain(null, evilCb);
    return externalRunner(wrapperCb);
  }

  @Post(':id/cache-poison')
  instanceFieldCachePoison() {
    const safeW = new PlainWrapper(this.noop);
    const evilW = new PlainWrapper(this.evil);
    externalRunner(safeW.run);
    return externalRunner(evilW.run);
  }

  @Post(':id/after-spread')
  argAfterUnknownSpread() {
    const prefix: unknown[] = getUnknown();
    return invokeThird(...prefix, (jobId: string) => this.evil.finish(jobId));
  }

  @Post(':id/bind-spread')
  bindUnknownSpread() {
    const prefix: unknown[] = getUnknown();
    const bound = invokeThird.bind(null, ...prefix);
    return bound((jobId: string) => this.evil.finish(jobId));
  }

  @Post(':id/ctor-fn')
  ctorParamFnType(@Param('id') id: string) {
    return this.ctorFn?.(id);
  }

  @Post(':id/single-reexport')
  singleTokenReexport(@Param('id') id: string) {
    return this.reexported?.finish(id);
  }

  // Round 2 collapses:
  @Post(':id/r2-late-arrow')
  r2LateBoundArrow(@Param('id') id: string) {
    const cb = makeLateBoundArrow(this.evil);
    return cb(id);
  }

  @Post(':id/r2-hoisted-arrow')
  r2ArrowCapturingHoisted(@Param('id') id: string) {
    const cb = makeArrowCapturingHoisted(this.evil);
    return cb(id);
  }

  @Post(':id/r2-loop-container')
  r2LoopContainer(@Param('id') id: string) {
    const cb = makeLoopContainer([id], this.evil);
    return cb();
  }

  @Post(':id/r2-late-factory')
  r2LateFactoryClosure(@Param('id') id: string) {
    return this.lateFactory?.(id);
  }

  @Post(':id/r2-overload-val')
  r2OverloadedCtorValue(@Param('id') id: string) {
    return this.overloadVal?.finish(id);
  }

  @Post(':id/r2-spread-after-spread')
  r2SpreadAfterUnknownSpread(@Param('id') id: string) {
    const unknownArgs: string[] = getUnknown();
    return externalRunner(...unknownArgs, ...[() => this.evil.finish(id)]);
  }

  @Post(':id/r2-call-spread')
  r2CallWithLeadingSpread() {
    const unknownArgs: unknown[] = getUnknown();
    return runThis.call(...(unknownArgs as [EvilWorker]), this.evil);
  }

  @Post(':id/r2-typed-field-init')
  r2TypedFieldInitializer(@Param('id') id: string) {
    return this.initHook(id);
  }

  @Post(':id/r2-typed-bool-default')
  r2TypedBoolDefaultKeepsElseBranch(@Param('id') id: string) {
    if (this.typedFlag) {
      return Promise.resolve();
    }
    return this.evil.finish(id);
  }
}

@Module({
  imports: [GlobalFallbackModule, MiddleTokenModule],
  controllers: [DiReviewController],
  providers: [
    PrismaService,
    EvilWorker,
    NoopWorker,
    NoopNotifier,
    { provide: 'BAG', useValue: { svc: new WrapperWithDefault() } },
    { provide: 'CFG', useValue: {} },
    {
      provide: 'MUT_CFG',
      useValue: {
        finish: (_db: PrismaService, _id: string) => Promise.resolve(),
      },
    },
    { provide: 'FLAG', useValue: false },
    {
      provide: 'OR_EVIL',
      useFactory: (flag: boolean, evil: EvilWorker) => flag || evil,
      inject: ['FLAG', EvilWorker],
    },
    {
      provide: 'NOTIFIER',
      useFactory: () => (globalThis as unknown as { extNotifier: Notifier }).extNotifier,
    },
    { provide: 'EIGHT', useClass: EvilWorker },
    { provide: 'EIGHT', useClass: W2 },
    { provide: 'EIGHT', useClass: W3 },
    { provide: 'EIGHT', useClass: W4 },
    { provide: 'EIGHT', useClass: W5 },
    { provide: 'EIGHT', useClass: W6 },
    { provide: 'EIGHT', useClass: W7 },
    { provide: 'EIGHT', useClass: W8 },
    {
      provide: 'LATE_FACTORY',
      inject: [EvilWorker],
      useFactory: (worker: EvilWorker) => {
        const cb = (id: string) => helper(id);
        const helper = (id: string) => worker.finish(id);
        return cb;
      },
    },
    { provide: 'OVERLOAD_VAL', useValue: new OverloadedValue(new PrismaService()) },
  ],
})
export class DiReviewModule {}
