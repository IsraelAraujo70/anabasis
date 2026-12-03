import { Module } from '@nestjs/common';
import { DiController } from './di.controller.js';
import { ReexportModule } from './infra.module.js';
import { PrismaModule } from './prisma.module.js';
import { PrismaService } from './prisma.service.js';
import {
  AbstractWorker,
  FACTORY_CHOICE,
  FACTORY_CLOSURE,
  FACTORY_NEW,
  VALUE_WORKER,
} from './tokens.js';
import {
  DoneWorker,
  FactoryDoneWorker,
  FailWorker,
  valueWorkerInstance,
} from './workers.js';

@Module({
  imports: [ReexportModule],
  controllers: [DiController],
  providers: [
    DoneWorker,
    FailWorker,
    { provide: 'INNER', useClass: DoneWorker },
    { provide: AbstractWorker, useClass: DoneWorker },
    { provide: VALUE_WORKER, useValue: valueWorkerInstance },
    {
      provide: FACTORY_NEW,
      useFactory: (prisma: PrismaService) => new FactoryDoneWorker(prisma),
      inject: [PrismaService],
    },
    {
      provide: FACTORY_CHOICE,
      useFactory: (done: DoneWorker, fail: FailWorker) => (process.env.FAIL ? fail : done),
      inject: [DoneWorker, FailWorker],
    },
    {
      provide: FACTORY_CLOSURE,
      useFactory: (done: DoneWorker) => (id: string) => done.finish(id),
      inject: [DoneWorker],
    },
  ],
})
export class DiModule {}

@Module({
  imports: [PrismaModule, DiModule],
})
export class AppModule {}
