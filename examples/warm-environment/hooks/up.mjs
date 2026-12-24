// `lifecycle.up`: starts the service in the background and records every start, so a run can
// show how many times the environment was really brought up.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const workdir = process.env.ANABASIS_WORKDIR;
fs.mkdirSync(workdir, { recursive: true });

// Test hook: `fail-up` holds a number of attempts that must fail like a busy port would.
const gate = path.join(workdir, 'fail-up');
if (fs.existsSync(gate)) {
  const left = Number(fs.readFileSync(gate, 'utf8'));
  if (left > 0) {
    fs.writeFileSync(gate, String(left - 1));
    console.error('Error: listen EADDRINUSE: address already in use 127.0.0.1');
    process.exit(1);
  }
}

// The broker, unless it is already there.
if (!fs.existsSync(process.env.QUEUE_PID_FILE)) {
  const queue = spawn(
    process.execPath,
    [path.join(process.env.ANABASIS_WORKTREE, 'service', 'queue.mjs')],
    { env: process.env, detached: true, stdio: 'ignore' },
  );
  queue.unref();
  fs.mkdirSync(path.dirname(process.env.QUEUE_PID_FILE), { recursive: true });
  fs.writeFileSync(process.env.QUEUE_PID_FILE, String(queue.pid));
}

const child = spawn(
  process.execPath,
  [path.join(process.env.ANABASIS_WORKTREE, 'service', 'server.mjs')],
  { env: process.env, detached: true, stdio: 'ignore' },
);
child.unref();
fs.mkdirSync(path.dirname(process.env.API_PID_FILE), { recursive: true });
fs.writeFileSync(process.env.API_PID_FILE, String(child.pid));
fs.appendFileSync(path.join(workdir, 'starts.log'), `start pid=${child.pid}\n`);
