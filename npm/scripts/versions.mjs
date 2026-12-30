#!/usr/bin/env node
// Checks that the crates, the npm package, its platform packages and (with
// `--tag vX.Y.Z`) the release tag all carry one version, and prints it.
// Exits 1, naming each mismatch, when they do not.
import fs from 'node:fs';
import path from 'node:path';

const root = path.join(import.meta.dirname, '..', '..');

// The dependencies of [workspace.dependencies] that are crates of this workspace: the model
// checker (named `everystate` for its library) and the crates that `anabasis` is split into.
const INTERNAL_CRATES = [
  'everystate',
  'anabasis-core',
  'anabasis-flow',
  'anabasis-formal',
  'anabasis-interleave',
  'anabasis-env',
  'anabasis-runner',
];

export function versions() {
  const cargo = fs.readFileSync(path.join(root, 'Cargo.toml'), 'utf8');
  const section = cargo.split(/^\[workspace\.package\]$/m)[1]?.split(/^\[/m)[0] ?? '';
  const crate = section.match(/^version\s*=\s*"([^"]+)"/m)?.[1];
  const pkg = JSON.parse(fs.readFileSync(path.join(root, 'npm', 'package.json'), 'utf8'));
  const platforms = Object.keys(JSON.parse(fs.readFileSync(path.join(root, 'npm', 'platforms.json'), 'utf8')));

  const problems = [];
  if (!crate) problems.push('Cargo.toml: no version in [workspace.package]');
  if (pkg.version !== crate) problems.push(`npm/package.json is ${pkg.version}, Cargo.toml is ${crate}`);
  // The other crates of the workspace are published with anabasis, at its version, and each one
  // is pinned (`=`) where the workspace names it.
  for (const name of INTERNAL_CRATES) {
    const pinned = cargo.match(new RegExp(`^${name}\\s*=\\s*\\{[^}]*version\\s*=\\s*"=([^"]+)"`, 'm'))?.[1];
    if (pinned !== crate) problems.push(`Cargo.toml: the ${name} dependency is =${pinned}, the version is ${crate}`);
  }
  const optional = pkg.optionalDependencies ?? {};
  const expected = platforms.map((p) => `@israelaraujo70/anabasis-${p}`).sort();
  const listed = Object.keys(optional).sort();
  if (expected.join() !== listed.join()) {
    problems.push(`npm optionalDependencies are [${listed}], npm/platforms.json asks for [${expected}]`);
  }
  for (const [name, version] of Object.entries(optional)) {
    if (version !== pkg.version) problems.push(`npm optional dependency ${name} is ${version}, the package is ${pkg.version}`);
  }
  return { version: crate, platforms, problems };
}

if (process.argv[1] && path.resolve(process.argv[1]) === import.meta.filename) {
  const { version, problems } = versions();
  const tagAt = process.argv.indexOf('--tag');
  if (tagAt !== -1) {
    const tag = process.argv[tagAt + 1] ?? '';
    if (tag !== `v${version}`) problems.push(`the tag is ${tag || '(none)'}, the version is ${version} (expected v${version})`);
  }
  if (problems.length) {
    for (const p of problems) console.error(`versions: ${p}`);
    process.exit(1);
  }
  console.log(version);
}
