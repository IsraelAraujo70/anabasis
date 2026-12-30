import path from 'node:path';
import starlight from '@astrojs/starlight';
import { defineConfig } from 'astro/config';

const repository = 'https://github.com/IsraelAraujo70/anabasis';

export default defineConfig({
  // The address of the deploy. Without one there is no sitemap and no canonical link.
  site: process.env.SITE_URL || undefined,
  trailingSlash: 'always',
  // The code on the pages is read from the examples of the repository, which its tests run.
  vite: {
    resolve: { alias: { '@examples': path.resolve(import.meta.dirname, '../../examples') } },
    server: { fs: { allow: [path.resolve(import.meta.dirname, '../..')] } },
  },
  integrations: [
    starlight({
      title: 'anabasis',
      disable404Route: true,
      description: 'Check the design of a backend in every order of events, and hold the running service to it.',
      favicon: '/favicon.svg',
      social: [{ icon: 'github', label: 'GitHub', href: repository }],
      editLink: { baseUrl: `${repository}/edit/main/marketing/site/` },
      customCss: ['./src/styles/fonts.css', './src/styles/tokens.css', './src/styles/docs.css'],
      components: {
        Header: './src/components/docs/Header.astro',
        PageTitle: './src/components/docs/PageTitle.astro',
      },
      expressiveCode: {
        themes: ['github-dark-default', 'github-light-default'],
        styleOverrides: {
          borderRadius: '10px',
          borderColor: 'var(--line)',
          codeFontFamily: 'var(--font-mono)',
          codeFontSize: '0.8125rem',
          codeLineHeight: '1.7',
          uiFontFamily: 'var(--font-text)',
          codeBackground: 'var(--code-ground)',
          frames: {
            shadowColor: 'transparent',
            editorTabBarBackground: 'var(--code-bar)',
            editorActiveTabBackground: 'var(--code-ground)',
            editorActiveTabIndicatorTopColor: 'transparent',
            editorActiveTabIndicatorBottomColor: 'var(--link)',
            editorTabBarBorderBottomColor: 'var(--line)',
            terminalBackground: 'var(--code-ground)',
            terminalTitlebarBackground: 'var(--code-bar)',
            terminalTitlebarBorderBottomColor: 'var(--line)',
          },
        },
      },
      sidebar: [
        {
          label: 'Start here',
          items: [
            { label: 'Introduction', slug: 'docs' },
            { label: 'Quickstart', slug: 'docs/quickstart' },
            { label: 'Add it to your repository', slug: 'docs/install' },
          ],
        },
        {
          label: 'Concepts',
          items: [
            { label: 'Three layers of tests', slug: 'docs/concepts/layers' },
            { label: 'What a green does not prove', slug: 'docs/concepts/green' },
          ],
        },
        {
          label: 'Flow files',
          items: [
            { label: 'Write a flow', slug: 'docs/flows' },
            { label: 'Rules, mutants and findings', slug: 'docs/flows/checks' },
            { label: 'Scenarios', slug: 'docs/flows/scenarios' },
            { label: 'Run against the service', slug: 'docs/flows/run' },
            { label: 'Providers, queues, time', slug: 'docs/flows/providers' },
            { label: 'Modules, folders, covers()', slug: 'docs/flows/modules' },
          ],
        },
        {
          label: 'Tests and concurrency',
          items: [
            { label: 'API tests', slug: 'docs/tests' },
            { label: 'Interleaving', slug: 'docs/interleave' },
            { label: 'MySQL', slug: 'docs/mysql' },
          ],
        },
        {
          label: 'TLA+ and YAML',
          items: [
            { label: 'Models and action maps', slug: 'docs/tla/models' },
            { label: 'explore', slug: 'docs/tla/explore' },
            { label: 'Reproduction specs', slug: 'docs/tla/specs' },
            { label: 'pair, mutant, compare', slug: 'docs/tla/compare' },
          ],
        },
        {
          label: 'Configuration',
          items: [
            { label: 'anabasis.yaml', slug: 'docs/configuration' },
            { label: 'Isolation, level 1 and 2', slug: 'docs/configuration/isolation' },
            { label: 'env_guard', slug: 'docs/configuration/env-guard' },
            { label: 'Evidence and replays', slug: 'docs/configuration/evidence' },
          ],
        },
        {
          label: 'Reference',
          items: [
            { label: 'Commands', slug: 'docs/reference/cli' },
            { label: 'Exit codes and causes', slug: 'docs/reference/exit-codes' },
            { label: 'CI and the GitHub Action', slug: 'docs/reference/ci' },
            { label: 'MCP server', slug: 'docs/reference/mcp' },
          ],
        },
      ],
    }),
  ],
});
