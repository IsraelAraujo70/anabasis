import type { PrismaService } from './prisma.service.js';

export const SYMBOL_WORKER = Symbol('SYMBOL_WORKER');
export const ALIAS_WORKER = 'ALIAS_WORKER';
export const VALUE_WORKER = 'VALUE_WORKER';
export const OBJECT_WORKER = 'OBJECT_WORKER';
export const FACTORY_NEW = 'FACTORY_NEW';
export const FACTORY_CHOICE = 'FACTORY_CHOICE';
export const FACTORY_CLOSURE = 'FACTORY_CLOSURE';

export interface JobWorkerPort {
  finish(id: string): Promise<unknown>;
}

export interface JobOpsPort {
  finish(db: PrismaService, id: string): Promise<unknown>;
}

export abstract class AbstractWorker {
  abstract finish(id: string): Promise<unknown>;
}
