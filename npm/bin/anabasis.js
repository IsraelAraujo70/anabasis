#!/usr/bin/env node
// Runs the anabasis binary of this platform, from the optional dependency
// `@israelaraujo70/anabasis-<platform>-<arch>` npm installed next to this package. The model
// checker is built into the binary.
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import { createRequire } from 'node:module';
import path from 'node:path';

const require = createRequire(import.meta.url);
const platform = `${process.platform}-${process.arch}`;
const exe = process.platform === 'win32' ? '.exe' : '';

function fail(message) {
  console.error(`anabasis: ${message}`);
  process.exit(2);
}

function packageDir(name) {
  try {
    return path.dirname(require.resolve(`${name}/package.json`));
  } catch {
    return null;
  }
}

function anabasisBinary() {
  if (process.env.ANABASIS_BINARY) return process.env.ANABASIS_BINARY;
  const supported = Object.keys(require('../platforms.json'));
  if (!supported.includes(platform)) {
    fail(
      `no prebuilt binary for ${platform} (there are: ${supported.join(', ')}). ` +
        'Build it with `cargo install anabasis --locked` and point ANABASIS_BINARY at it.',
    );
  }
  const dir = packageDir(`@israelaraujo70/anabasis-${platform}`);
  const file = dir && path.join(dir, `anabasis${exe}`);
  if (!file || !fs.existsSync(file)) {
    fail(
      `the package @israelaraujo70/anabasis-${platform}, which holds the binary for this platform, is not installed. ` +
        'It is an optional dependency: reinstall without --omit=optional / --no-optional, ' +
        'or point ANABASIS_BINARY at a binary.',
    );
  }
  if (exe === '') {
    try {
      fs.accessSync(file, fs.constants.X_OK);
    } catch {
      fs.chmodSync(file, 0o755);
    }
  }
  return file;
}

const bin = anabasisBinary();
const run = spawnSync(bin, process.argv.slice(2), { stdio: 'inherit' });
if (run.error) fail(`cannot run ${bin}: ${run.error.message}`);
if (run.signal) process.kill(process.pid, run.signal);
process.exit(run.status ?? 2);
