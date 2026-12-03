import { Controller, Inject, Injectable, Module, Param, Post } from '@nestjs/common';
import { createExternalCloser } from 'external-closers';
import { PrismaService } from './prisma.service.js';

export interface OrderCloser {
  close(id: string): Promise<unknown>;
}

@Injectable()
export class ConcreteCloser implements OrderCloser {
  constructor(private readonly prisma: PrismaService) {}
  close(id: string) {
    return this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });
  }
}

@Module({
  providers: [PrismaService, { provide: 'DYNAMIC_CLOSER', useClass: ConcreteCloser }],
  exports: ['DYNAMIC_CLOSER'],
})
export class DynamicOrdersModule {
  static register(flag: boolean) {
    return {
      module: DynamicOrdersModule,
      providers: flag ? [{ provide: 'DYNAMIC_CLOSER', useClass: ConcreteCloser }] : [],
    };
  }
}

@Controller('di-dynamic')
export class DiDynamicController {
  constructor(
    @Inject('DYNAMIC_CLOSER') private readonly dyn: ConcreteCloser,
    @Inject('EXTERNAL_FACTORY') private readonly ext: OrderCloser,
  ) {}

  @Post(':id/dynamic')
  dynamic(@Param('id') id: string) {
    return this.dyn.close(id); // uncovered: any
  }

  @Post(':id/external-factory')
  externalFactory(@Param('id') id: string) {
    return this.ext.close(id); // uncovered: any
  }
}

@Module({
  imports: [DynamicOrdersModule.register(true)],
  controllers: [DiDynamicController],
  providers: [
    PrismaService,
    { provide: 'EXTERNAL_FACTORY', useFactory: () => createExternalCloser() },
  ],
})
export class DiDynamicModule {}
