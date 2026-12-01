import swc from 'unplugin-swc';
import { defineConfig } from 'vitest/config';

export default defineConfig({
  // NestJS dependency injection reads constructor parameter types from
  // decorator metadata, which esbuild does not emit. SWC does.
  plugins: [
    swc.vite({
      jsc: {
        parser: { syntax: 'typescript', decorators: true },
        transform: { legacyDecorator: true, decoratorMetadata: true },
        target: 'es2023',
      },
    }),
  ],
  // A monorepo case imports its libraries by `paths` aliases, each twin
  // from its own tsconfigs.
  resolve: { tsconfigPaths: true },
  test: {
    include: ['cases/*/scenario.test.ts'],
    globalSetup: ['harness/src/global-setup.ts'],
    // Each scenario owns two databases and drives interleavings by hand;
    // a stuck interleaving must fail fast instead of hanging CI.
    testTimeout: 30_000,
    hookTimeout: 120_000,
  },
});
