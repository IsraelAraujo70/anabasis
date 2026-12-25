#!/usr/bin/env node
// Makes the npm tarballs: one `@israelaraujo70/anabasis-<platform>` package per
// binary (scoped: npm's spam filter refuses some unscoped names), and
// the `anabasis` package that depends on them.
//
//   node npm/scripts/pack.mjs --binaries <dir> --out <dir> [--only <platform>]...
//
// <dir>/<rust-target>/anabasis[.exe] is each binary, with
// anabasis[.exe].sha256 next to it as its build wrote it (`<hex>  <name>`).
// A binary that is missing, or whose SHA-256 differs from the recorded one,
// stops the script (exit 1) before anything is packed. `--only` packs just
// those platforms (the `anabasis` package still lists all of them).
import { execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { versions } from './versions.mjs';

const npmDir = path.join(import.meta.dirname, '..');
const root = path.join(npmDir, '..');

function arg(name, all = false) {
  const values = [];
  for (let i = 2; i < process.argv.length; i++) {
    if (process.argv[i] === name) values.push(process.argv[++i]);
  }
  return all ? values : values[0];
}

function fail(message) {
  console.error(`pack: ${message}`);
  process.exit(1);
}

const binaries = arg('--binaries');
const out = arg('--out');
if (!binaries || !out) fail('usage: pack.mjs --binaries <dir> --out <dir> [--only <platform>]...');

const { version, problems } = versions();
if (problems.length) fail(problems.join('; '));
const targets = JSON.parse(fs.readFileSync(path.join(npmDir, 'platforms.json'), 'utf8'));
const only = arg('--only', true);
for (const p of only) if (!(p in targets)) fail(`unknown platform ${p}`);
const platforms = only.length ? only : Object.keys(targets);

// Verify every binary first, so a bad one leaves no partial set behind.
const verified = platforms.map((platform) => {
  const name = platform.startsWith('win32') ? 'anabasis.exe' : 'anabasis';
  const file = path.join(binaries, targets[platform], name);
  if (!fs.existsSync(file)) fail(`no binary for ${platform} at ${file}`);
  const recorded = fs.existsSync(`${file}.sha256`) ? fs.readFileSync(`${file}.sha256`, 'utf8').trim().split(/\s+/)[0] : null;
  if (!recorded || !/^[0-9a-f]{64}$/.test(recorded)) fail(`no SHA-256 recorded for ${file} (${file}.sha256)`);
  const actual = crypto.createHash('sha256').update(fs.readFileSync(file)).digest('hex');
  if (actual !== recorded) fail(`${file} has SHA-256 ${actual}, its build recorded ${recorded}`);
  return { platform, name, file };
});

fs.mkdirSync(out, { recursive: true });
const stage = fs.mkdtempSync(path.join(out, '.stage-'));
const pkg = JSON.parse(fs.readFileSync(path.join(npmDir, 'package.json'), 'utf8'));

function pack(dir) {
  const tarball = execFileSync('npm', ['pack', '--silent', '--pack-destination', path.resolve(out)], {
    cwd: dir,
    encoding: 'utf8',
    shell: process.platform === 'win32',
  }).trim();
  console.log(path.join(out, tarball.split('\n').pop()));
}

for (const { platform, name, file } of verified) {
  const [os, cpu] = platform.split('-');
  const dir = path.join(stage, `anabasis-${platform}`);
  fs.mkdirSync(dir);
  fs.copyFileSync(file, path.join(dir, name));
  fs.chmodSync(path.join(dir, name), 0o755);
  fs.copyFileSync(path.join(root, 'LICENSE'), path.join(dir, 'LICENSE'));
  fs.copyFileSync(path.join(root, 'NOTICE'), path.join(dir, 'NOTICE'));
  fs.writeFileSync(
    path.join(dir, 'README.md'),
    `# @israelaraujo70/anabasis-${platform}\n\nThe \`anabasis\` binary for ${platform} (${targets[platform]}). Install \`anabasis\`, not this package.\n`,
  );
  const manifest = {
    name: `@israelaraujo70/anabasis-${platform}`,
    version,
    description: `The anabasis binary for ${platform}`,
    license: pkg.license,
    repository: pkg.repository,
    homepage: pkg.homepage,
    os: [os],
    cpu: [cpu],
    files: [name, 'NOTICE'],
    preferUnplugged: true,
  };
  fs.writeFileSync(path.join(dir, 'package.json'), `${JSON.stringify(manifest, null, 2)}\n`);
  pack(dir);
}

const main = path.join(stage, 'anabasis');
fs.mkdirSync(path.join(main, 'bin'), { recursive: true });
for (const f of ['package.json', 'platforms.json', 'README.md', 'anabasis.d.ts', 'bin/anabasis.js']) {
  fs.copyFileSync(path.join(npmDir, f), path.join(main, f));
}
fs.copyFileSync(path.join(root, 'LICENSE'), path.join(main, 'LICENSE'));
fs.copyFileSync(path.join(root, 'NOTICE'), path.join(main, 'NOTICE'));
pack(main);

fs.rmSync(stage, { recursive: true, force: true });
