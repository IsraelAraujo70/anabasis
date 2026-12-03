import { Controller, Inject, Param, Post } from '@nestjs/common';
import { PrismaService } from './prisma.service.js';
import {
  AbstractWorker,
  ALIAS_WORKER,
  FACTORY_CHOICE,
  FACTORY_CLOSURE,
  FACTORY_NEW,
  SYMBOL_WORKER,
  VALUE_WORKER,
  type JobWorkerPort,
} from './tokens.js';

@Controller('di')
export class DiController {
  constructor(
    @Inject(SYMBOL_WORKER) private readonly symbolWorker: JobWorkerPort,
    @Inject(ALIAS_WORKER) private readonly aliasWorker: JobWorkerPort,
    private readonly abstractWorker: AbstractWorker,
    @Inject(VALUE_WORKER) private readonly valueWorker: JobWorkerPort,
    @Inject(FACTORY_NEW) private readonly factoryNewWorker: JobWorkerPort,
    @Inject(FACTORY_CHOICE) private readonly factoryChoiceWorker: JobWorkerPort,
    @Inject(FACTORY_CLOSURE) private readonly factoryClosureFn: (id: string) => Promise<unknown>,
  ) {}

  @Post(':id/symbol')
  symbolToken(@Param('id') id: string) {
    return this.symbolWorker.finish(id);
  }

  @Post(':id/alias')
  aliasToken(@Param('id') id: string) {
    return this.aliasWorker.finish(id);
  }

  @Post(':id/abstract')
  abstractClass(@Param('id') id: string) {
    return this.abstractWorker.finish(id);
  }

  @Post(':id/value-instance')
  valueInstance(@Param('id') id: string) {
    return this.valueWorker.finish(id);
  }

  @Post(':id/factory-new')
  factoryNew(@Param('id') id: string) {
    return this.factoryNewWorker.finish(id);
  }

  @Post(':id/factory-choice')
  factoryChoice(@Param('id') id: string) {
    return this.factoryChoiceWorker.finish(id);
  }

  @Post(':id/factory-closure')
  factoryClosure(@Param('id') id: string) {
    return this.factoryClosureFn(id);
  }
}
