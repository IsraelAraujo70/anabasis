import asyncHandler from 'express-async-handler';
import { prisma } from './db.js';
import * as jobsNs from './jobs.js';

type Status = 'QUEUED' | 'RUNNING' | 'DONE';

async function setStatus(id: string, status: Status) {
  await prisma.job.update({ where: { id }, data: { status } }); // uncovered
}

// --- 1. Method shorthand: `this` stays havoc, getter stays unread ---
export const shorthandApi = {
  async go(id: string) { // entry: shorthandApi.go
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  },
  async viaThis(id: string) { // entry: shorthandApi.viaThis
    await this.go(id); // havoc
  },
  get secret() { // unread
    return setStatus('x', 'DONE');
  },
};

// --- 2. Nested exported objects, local object alias, Object.freeze, spread ---
export const deep = {
  a: {
    b: {
      async run(id: string) { // entry: deep.a.b.run
        await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
      },
    },
  },
};

const subHandlers = {
  go: async (id: string) => { // entry: aliasedNested.subHandlers.go
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  },
};
export const aliasedNested = { subHandlers };

export const frozenHandlers = Object.freeze({
  async run(id: string) { // entry: frozenHandlers.run
    await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  },
});

export const spreadHandlers = {
  ...subHandlers, // unread
};

// --- 3. Functions handed to a call in an export ---
function wrapSafe(fn: (id: string) => Promise<void>) {
  return (id: string) => fn(id);
}

const withRole = (_role: string) => (fn: (id: string) => Promise<void>) => fn;

function withAudit(fn: (id: string) => Promise<void>) {
  return async (id: string) => {
    await setStatus(id, 'DONE');
    return fn(id);
  };
}

let dynamicHook: ((id: string) => Promise<void>) | null = null;
function registerDynamicHook(h: (id: string) => Promise<void>) {
  dynamicHook = h;
}
void registerDynamicHook;
function withDynamicHook(fn: (id: string) => Promise<void>) {
  return async (id: string) => {
    if (dynamicHook) await dynamicHook(id);
    return fn(id);
  };
}

function makeOpaqueWrapper() {
  return (fn: (id: string) => Promise<void>) => async (id: string) => {
    await setStatus(id, 'DONE');
    return fn(id);
  };
}
const opaqueWrap = makeOpaqueWrapper();

export const wrappedExt = asyncHandler(async (id: string) => { // entry: wrappedExt
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
});

export const wrappedSafe = wrapSafe(async (id: string) => { // entry: wrappedSafe
  await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
});

export const wrappedCurried = withRole('admin')(async (id: string) => { // entry: wrappedCurried
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
});

export const wrappedFunc = wrapSafe(async function (id: string) { // entry: wrappedFunc
  await this.helper(id); // havoc
});

export const wrappedAudit = withAudit(async (id: string) => { // unread
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'DONE' } }); // uncovered
});

export const wrappedHook = withDynamicHook(async (id: string) => { // unread
  await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'QUEUED' } }); // uncovered
});

export const wrappedOpaque = opaqueWrap(async (id: string) => { // unread
  await prisma.job.updateMany({ where: { id, status: 'DONE' }, data: { status: 'QUEUED' } }); // uncovered
});

// --- 4. Class expressions and aliases ---
class LocalService {
  async run(id: string) { // entry: LocalAlias.run
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  }
}
export const LocalAlias = LocalService;

let MutClass = class {
  async go(id: string) {
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'DONE' } }); // uncovered
  }
};
MutClass = class {
  async go(_id: string) {}
};
export const MutAlias = MutClass; // unread

export const MixinClass = wrapSafe(
  class { // unread
    async go(id: string) {
      await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } }); // uncovered
    }
  } as unknown as (id: string) => Promise<void>,
);

// --- 5. Overloads and public class fields ---
function overloadedMove(id: string): Promise<void>;
function overloadedMove(id: string, force: boolean): Promise<void>;
async function overloadedMove(id: string, _force?: boolean) {
  await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'QUEUED' } });
}

const DEFAULT_LIMIT = 50;
declare function externalFactory(): (id: string) => Promise<void>;

export class FieldShapes {
  readonly limit = DEFAULT_LIMIT;
  move = overloadedMove; // entry: FieldShapes.move
  wrapped = asyncHandler(async (id: string) => { // entry: FieldShapes.wrapped
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  });
  dynamic = externalFactory(); // unread
  mutable = overloadedMove; // entry: FieldShapes.mutable // unread

  private replaceMutable() {
    this.mutable = overloadedMove;
  }
}

// --- 6. Union and destructured object parameter types ---
class RepoA {
  async finish(id: string) {
    await prisma.job.updateMany({ where: { id, status: 'RUNNING' }, data: { status: 'DONE' } });
  }
}

class RepoB {
  async finish(id: string) {
    await prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  }
}

interface FinishDeps {
  repo: RepoA;
  id: string;
}

type FinishAlias = {
  repo: RepoA | RepoB;
  id: string;
};

export async function unionRepos(repo: RepoA | RepoB, id: string) { // entry: unionRepos
  await repo.finish(id);
}

export async function nullableRepo(repo: RepoA | null, id: string) { // entry: nullableRepo
  if (!repo) return;
  await repo.finish(id);
}

export async function optionalRepo(id: string, repo?: RepoA) { // entry: optionalRepo
  if (!repo) return;
  await repo.finish(id);
}

export async function anyUnion(repo: RepoA | any, id: string) { // entry: anyUnion
  await repo.finish(id); // havoc
}

export async function untypedParam(repo, id: string) { // entry: untypedParam
  await repo.finish(id); // havoc
}

export async function destructuredIface({ repo, id }: FinishDeps) { // entry: destructuredIface
  await repo.finish(id);
}

export async function destructuredAlias({ repo, id }: FinishAlias) { // entry: destructuredAlias
  await repo.finish(id);
}

export async function destructuredUnion( // entry: destructuredUnion
  { repo, id }: { repo: RepoA; id: string } | { repo: RepoB; id: string },
) {
  await repo.finish(id);
}

export async function destructuredWithAny( // entry: destructuredWithAny
  { repo, extra, id }: { repo: RepoA; extra: any; id: string },
) {
  await repo.finish(id);
  await extra.run(id); // havoc
}

export async function destructuredRest( // entry: destructuredRest
  { repo, id, ...rest }: { repo: RepoA; id: string; note: string },
) {
  await repo.finish(id);
  await (rest as any).run(id); // havoc
}

// --- Round-1 soundness regressions ---
const hookCfg: { hook?: (id: string) => Promise<void> } = {};
function withConfigHook(fn: (id: string) => Promise<void>) {
  return async (id: string) => {
    if (hookCfg.hook) await hookCfg.hook(id);
    return fn(id);
  };
}
export const wrappedCfgHook = withConfigHook(async (id: string) => { // unread
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } }); // uncovered
});

function withParamHook(fn: (ctx: any, id: string) => Promise<void>) {
  return async (ctx: any, id: string) => {
    await ctx.forceDone(id);
    return fn(ctx, id);
  };
}
export const wrappedParamHook = withParamHook(async (_ctx: any, id: string) => { // unread
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } }); // uncovered
});

const badMw = async (id: string) => setStatus(id, 'DONE');
export const wrappedWithArrArg = asyncHandler([badMw], async (id: string) => { // unread
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } }); // uncovered
});

export const frozenWithInit = Object.freeze({
  init: setStatus('x', 'DONE'),
  async run(id: string) { // entry: frozenWithInit.run
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  },
});

type BaseCtx = { id: string; repo: RepoA };
export async function nonDestructuredAlias(ctx: BaseCtx) { // entry: nonDestructuredAlias
  await (ctx as any).other.finish(ctx.id); // havoc
}

interface GrandBaseDeps {
  repo: RepoA;
}
interface MidBaseDeps extends GrandBaseDeps {
  extra: string;
}
interface LeafDeps extends MidBaseDeps {
  id: string;
}
export async function destructuredDeepIface({ repo, id }: LeafDeps) { // entry: destructuredDeepIface
  await repo.finish(id);
}

interface MergedDeps {
  id: string;
}
interface MergedDeps {
  repo: RepoA;
}
export async function destructuredMerged({ repo, id }: MergedDeps) { // entry: destructuredMerged
  await repo.finish(id); // havoc
}

export async function untypedEmptyDefault(opts = {}, id: string) { // entry: untypedEmptyDefault
  await (opts as any).repo.finish(id); // havoc
}

export async function emptyTypeParam(x: {}, id: string) { // entry: emptyTypeParam
  await (x as any).finish(id); // havoc
}

export async function plainObjectRest({ id, ...rest }: { id: string }) { // entry: plainObjectRest
  await (rest as any).repo.finish(id); // havoc
}

async function markAndLabel(id: string): Promise<string> {
  await prisma.job.update({ where: { id }, data: { status: 'DONE' } });
  return id;
}
export async function sideEffectDefault(id: string, _label: Promise<string> = markAndLabel(id)) { // entry: sideEffectDefault
  void _label;
}

export async function restParamHavoc(id: string, ...args: any[]) { // entry: restParamHavoc
  await args[0].finish(id); // havoc
}

class DataOpts {
  force = false;
}
export async function unionWithDataClass(x: RepoA | DataOpts, id: string) { // entry: unionWithDataClass
  if (x instanceof DataOpts && !x.force) return;
  await (x as RepoA).finish(id); // havoc
}

class FieldBase {
  cancel = overloadedMove; // entry: FieldChild.cancel
}
export class FieldChild extends FieldBase {
  async cancel(_id: string) {}
}

const internalHandlers = {
  go: async (id: string) => setStatus(id, 'DONE'),
};
export class FieldContainer {
  api = { go: internalHandlers.go }; // unread
}

const OnEventLocal = (_: string) => (_t: object, _k: string) => {};
export const ExprWorker = class {
  @OnEventLocal('job.run')
  private async onEvent(id: string) { // unrecognized
    await prisma.job.update({ where: { id }, data: { status: 'DONE' } }); // uncovered
  }
};

export const SelfRefExpr = class Inner {
  static async doWrite(id: string) { // entry: SelfRefExpr.doWrite
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  }
  async run(id: string) { // entry: SelfRefExpr.run
    await Inner.doWrite(id);
  }
};

export let MutatedExport = class { // unread
  async go(id: string) {
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'DONE' } }); // uncovered
  }
};
MutatedExport = class {
  async go(_id: string) {}
};

export const superShorthand = {
  async run(id: string) { // entry: superShorthand.run
    await super.finish(id); // havoc
  },
};

export const memberExport = {
  go: internalHandlers.go, // unread
};

// --- Round-2 soundness regressions ---
class BaseStub {
  async finish(_id: string) {}
}
export async function typedDefaultHavoc( // entry: typedDefaultHavoc
  id: string,
  { repo }: { repo: BaseStub } = { repo: new RepoA() },
) {
  await repo.finish(id); // havoc
}

export async function castDefaultHavoc( // entry: castDefaultHavoc
  id: string,
  svc = undefined as unknown as RepoA,
) {
  await svc.finish(id); // havoc
}

const wrapCfg = { client: prisma, run: () => {} };
export const wrappedDbCfg = asyncHandler(wrapCfg); // unread

class LocalWrap {
  static wrap(fn: (id: string) => Promise<void>) {
    return fn;
  }
}
export const wrappedStaticMember = LocalWrap.wrap(async (id: string) => { // unread
  await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } }); // uncovered
});

export const nsExport = {
  run: jobsNs.finish, // unread
};

let lazyHandler: ((id: string) => Promise<void>) | undefined;
function wireLazy() {
  lazyHandler = overloadedMove;
}
void wireLazy;
export const lazyApi = {
  run: lazyHandler, // unread
};

export const detachedSuper = {
  async run(id: string) { // entry: detachedSuper.run
    const fn = super.finish;
    await fn(id); // havoc
  },
};

function markKey(id: string): string {
  void markAndLabel(id);
  return 'x';
}
export async function computedKeyDestructure( // entry: computedKeyDestructure
  id: string,
  { [markKey(id)]: val }: { x: string },
) {
  return val;
}

export async function plainDefaultNestedRest( // entry: plainDefaultNestedRest
  { d: { ...rest } = new Date() }: { d?: Date },
) {
  await (rest as any).write(); // havoc
}

export class ReassignedUndef {
  deferredCancel: ((id: string) => Promise<void>) | undefined = undefined; // unread
  private init() {
    this.deferredCancel = overloadedMove;
  }
}

class ParenBase {
  async go(id: string) { // entry: ParenHeritage.go
    await prisma.job.updateMany({ where: { id, status: 'QUEUED' }, data: { status: 'RUNNING' } });
  }
}
export const ParenHeritage = class extends (ParenBase) {};
