import { spawnSync } from 'node:child_process';
import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { expect } from 'vitest';
import { tracePath } from './trace.js';

const repo = resolve(import.meta.dirname, '../../..');

/** The anabasis binary: `$ANABASIS_BIN`, else the debug build of this repository. */
function binary(): string {
  const bin = process.env.ANABASIS_BIN ?? join(repo, 'target/debug/anabasis');
  if (!existsSync(bin)) throw new Error(`${bin} does not exist: run \`cargo build\` at the repository root, or set ANABASIS_BIN`);
  return bin;
}

interface Report {
  outside: unknown[];
  rows: { model: string; leaves: unknown; untold?: unknown[] }[];
  unchecked: string[];
}

/** `anabasis conform` on the project `caseName/project` with the trace in `file`. */
function conform(caseName: string, project: string, file: string): { status: number; report: Report; text: string } {
  const run = spawnSync(binary(), ['conform', join(repo, 'corpus/cases', caseName, project), file, '--format', 'json'], {
    encoding: 'utf8',
  });
  if (run.status !== 0 && run.status !== 1) {
    throw new Error(`anabasis conform failed (${run.status}):\n${run.stderr}`);
  }
  return { status: run.status, report: JSON.parse(run.stdout) as Report, text: run.stdout };
}

/**
 * How the buggy twin's run reads against the fixed twin's model: it leaves
 * the model at some step, it has writes the fixed IR has no statement for
 * (the fix moved them), a step cannot be placed on its row (the fix finds
 * the row by a field the trace never showed for it: inconclusive, never a
 * pass), or it is also a run of the fixed model.
 */
export type Negative = 'leaves' | 'outside' | 'inconclusive' | 'conforms';

/**
 * The gate of M5: both twins' traces conform to the models of their own
 * project, and the buggy trace, moved to the fixed twin's paths, reads
 * against the fixed model as `negative` says.
 */
export function expectConformance(caseName: string, negative: Negative): void {
  for (const variant of ['buggy', 'fixed']) {
    const own = conform(caseName, variant, tracePath(caseName, variant));
    expect({ variant, status: own.status, outside: own.report.outside }, own.text).toEqual({
      variant,
      status: 0,
      outside: [],
    });
  }
  const moved = `${tracePath(caseName, 'buggy')}.at-fixed`;
  writeFileSync(moved, readFileSync(tracePath(caseName, 'buggy'), 'utf8').replaceAll('/buggy/', '/fixed/'));
  const against = conform(caseName, 'fixed', moved);
  const seen: Negative = against.report.rows.some((r) => r.leaves !== null)
    ? 'leaves'
    : against.report.outside.length > 0
      ? 'outside'
      : against.report.rows.some((r) => (r.untold ?? []).length > 0)
        ? 'inconclusive'
        : 'conforms';
  expect({ seen, status: against.status }, against.text).toEqual({ seen: negative, status: negative === 'conforms' ? 0 : 1 });
}
