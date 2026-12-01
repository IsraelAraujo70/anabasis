import 'reflect-metadata';
import type { ModuleMetadata, Type } from '@nestjs/common';
import { Test } from '@nestjs/testing';

export interface App {
  get<T>(type: Type<T>): T;
  close(): Promise<void>;
}

/**
 * Compiles the corpus project's real Nest modules, with the Prisma service
 * swapped for a client the scenario controls (pointed at the project's own
 * database, optionally extended by an `Interleaver`) and with the outside
 * world (payment providers, queues) replaced where the scenario says so.
 */
export async function compile(
  metadata: ModuleMetadata,
  prismaService: Type,
  prisma: { $disconnect(): Promise<void> },
  outsideWorld: ReadonlyArray<readonly [Type | string, unknown]> = [],
): Promise<App> {
  let builder = Test.createTestingModule(metadata).overrideProvider(prismaService).useValue(prisma);
  for (const [token, value] of outsideWorld) builder = builder.overrideProvider(token).useValue(value);
  const app = await builder.compile();
  return {
    get: (type) => app.get(type),
    close: async () => {
      await app.close();
      await prisma.$disconnect();
    },
  };
}
