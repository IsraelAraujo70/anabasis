import { Controller, Inject, Injectable, Module, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';

export interface OrderCloser {
  close(id: string): Promise<unknown>;
}

@Injectable()
export class Closer1 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Injectable()
export class Closer2 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Injectable()
export class Closer3 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Injectable()
export class Closer4 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Injectable()
export class Closer5 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Injectable()
export class Closer6 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Injectable()
export class Closer7 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Injectable()
export class Closer8 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Injectable()
export class Closer9 implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

/** Non-trivial constructor body: `useValue` must not assume fields are pure params. */
export class CustomInitCloser implements OrderCloser {
  private readonly db: PrismaService;
  constructor(prisma: PrismaService) {
    this.db = prisma;
  }
  close(id: string) {
    return this.db.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

const customInit = new CustomInitCloser(new PrismaService());

@Controller('di-budget')
export class DiBudgetController {
  constructor(
    @Inject('OVER_BUDGET') private readonly overBudget: Closer1,
    @Inject('CYCLE_A') private readonly cyclic: OrderCloser,
    @Inject('OPAQUE_FACTORY') private readonly opaqueFactory: OrderCloser,
    @Inject('CUSTOM_VALUE') private readonly customValue: OrderCloser,
    @Inject('OBJECT_VALUE') private readonly objectValue: { close(db: PrismaService, id: string): Promise<unknown> },
    @Inject('MISSING_FN') private readonly missingFn: (id: string) => Promise<unknown>,
    private readonly prisma: PrismaService,
  ) {}

  @Post(':id/over-budget')
  over(@Param('id') id: string) {
    return this.overBudget.close(id); // uncovered: any
  }

  @Post(':id/cycle')
  cycle(@Param('id') id: string) {
    return this.cyclic.close(id); // uncovered: any
  }

  @Post(':id/opaque-factory')
  opaque(@Param('id') id: string) {
    return this.opaqueFactory.close(id); // uncovered: any
  }

  @Post(':id/custom-value')
  value(@Param('id') id: string) {
    return this.customValue.close(id); // uncovered: any
  }

  @Post(':id/object-value')
  objectVal(@Param('id') id: string) {
    return this.objectValue.close(this.prisma, id); // uncovered: any
  }

  @Post(':id/missing-fn')
  missing(@Param('id') id: string) {
    return this.missingFn(id); // uncovered: any
  }
}

@Module({
  controllers: [DiBudgetController],
  providers: [
    PrismaService,
    { provide: 'OVER_BUDGET', useClass: Closer1 },
    { provide: 'OVER_BUDGET', useClass: Closer2 },
    { provide: 'OVER_BUDGET', useClass: Closer3 },
    { provide: 'OVER_BUDGET', useClass: Closer4 },
    { provide: 'OVER_BUDGET', useClass: Closer5 },
    { provide: 'OVER_BUDGET', useClass: Closer6 },
    { provide: 'OVER_BUDGET', useClass: Closer7 },
    { provide: 'OVER_BUDGET', useClass: Closer8 },
    { provide: 'OVER_BUDGET', useClass: Closer9 },
    { provide: 'CYCLE_A', useExisting: 'CYCLE_B' },
    { provide: 'CYCLE_B', useExisting: 'CYCLE_A' },
    {
      provide: 'OPAQUE_FACTORY',
      useFactory: () => (globalThis as unknown as { externalCloser: OrderCloser }).externalCloser,
    },
    { provide: 'CUSTOM_VALUE', useValue: customInit },
    {
      provide: 'OBJECT_VALUE',
      useValue: {
        close: (_db: PrismaService, _id: string) => Promise.resolve(),
      },
    },
  ],
})
export class DiBudgetModule {}
