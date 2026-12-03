import { Module } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

const db = new PrismaService();

function dbWrite() {
  return db.job.updateMany({ where: {}, data: { status: 'DONE' } });
}

class DestructuredDefault {
  constructor({ a = dbWrite() }: { a?: unknown; client?: PrismaService }) {
    void a;
  }
}

class SetterBase {
  set val(_v: PrismaService) {
    void dbWrite();
  }
}

class SetterSub extends SetterBase {
  constructor(public val: PrismaService) {
    super();
  }
}

class OverloadedCtor {
  constructor(client: PrismaService);
  constructor(private readonly client: PrismaService) {
    void this.client.job.updateMany({ where: {}, data: { status: 'DONE' } });
  }
}

function bootFactory(prisma: PrismaService) {
  void prisma.job.updateMany({ where: {}, data: { status: 'DONE' } });
  return 'v1';
}

const META = {
  get providers() {
    void dbWrite();
    return [];
  },
};

export const bad1 = new DestructuredDefault({ client: db }); // uncovered: only
export const bad2 = new SetterSub(db); // uncovered: only
export const bad3 = new OverloadedCtor(db); // uncovered: only

@Module({
  get providers() {
    void dbWrite();
    return [];
  },
})
export class GetterModule {} // uncovered: only

@Module({
  providers: [
    PrismaService,
    { provide: 'BOOT_FN', inject: [PrismaService], useFactory: bootFactory },
  ],
})
export class BootFnModule {} // uncovered: only

@Module({
  providers: [
    PrismaService,
    {
      provide: 'BOOT_INLINE',
      inject: [PrismaService],
      useFactory: (prisma: PrismaService) => {
        void prisma.job.updateMany({ where: {}, data: { status: 'DONE' } });
        return 'v1';
      },
    },
  ],
})
export class BootInlineModule {} // uncovered: only

@Module(META)
export class MetaRefModule {} // uncovered: only
