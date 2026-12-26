#![allow(dead_code)]

use std::path::{Path, PathBuf};

use crate::cli::{fixtures_formal_dir, git_commit_all, git_ok};
use crate::ports;

/// Writes cross-platform Node lifecycle hooks (`build.mjs`, `up.mjs`, `down.mjs`) that launch
/// `<ANABASIS_WORKTREE>/<server_rel_path>` and stop any stale or active process via PID file.
pub fn write_node_hooks(hooks_dir: &Path, server_rel_path: &str) {
    std::fs::create_dir_all(hooks_dir).unwrap();

    std::fs::write(
        hooks_dir.join("build.mjs"),
        r#"
import fs from 'node:fs';
import path from 'node:path';
const logPath = path.join(process.env.ANABASIS_WORKDIR, 'build-invocations.log');
fs.appendFileSync(logPath, `${process.env.ANABASIS_WORKTREE}\n`);
"#,
    )
    .unwrap();

    std::fs::write(
        hooks_dir.join("up.mjs"),
        format!(
            r#"
import {{ spawn }} from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const sleepMs = (ms) => {{
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}};
const isAlive = (pid) => {{
  try {{ process.kill(pid, 0); return true; }} catch (_) {{ return false; }}
}};
const stopPid = (pid) => {{
  if (!Number.isInteger(pid) || pid <= 0) return;
  try {{ process.kill(pid, 'SIGTERM'); }} catch (_) {{ return; }}
  const deadline = Date.now() + 3000;
  while (Date.now() < deadline && isAlive(pid)) sleepMs(15);
  if (isAlive(pid)) {{
    try {{ process.kill(pid, 'SIGKILL'); }} catch (_) {{}}
    const killDeadline = Date.now() + 2000;
    while (Date.now() < killDeadline && isAlive(pid)) sleepMs(15);
  }}
}};

const pidFile = process.env.API_PID_FILE;
if (pidFile && fs.existsSync(pidFile)) {{
  const prevPid = Number(fs.readFileSync(pidFile, 'utf8').trim());
  stopPid(prevPid);
  try {{ fs.unlinkSync(pidFile); }} catch (_) {{}}
}}

const script = path.join(process.env.ANABASIS_WORKTREE, '{server_rel_path}');
const child = spawn(process.execPath, [script], {{
  cwd: process.env.ANABASIS_WORKTREE,
  env: process.env,
  detached: true,
  stdio: 'ignore',
}});
child.unref();
fs.mkdirSync(path.dirname(pidFile), {{ recursive: true }});
fs.writeFileSync(pidFile, String(child.pid));
"#
        ),
    )
    .unwrap();

    std::fs::write(
        hooks_dir.join("down.mjs"),
        r#"
import fs from 'node:fs';

const sleepMs = (ms) => {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
};
const isAlive = (pid) => {
  try { process.kill(pid, 0); return true; } catch (_) { return false; }
};

const pidFile = process.env.API_PID_FILE;
if (pidFile && fs.existsSync(pidFile)) {
  const pid = Number(fs.readFileSync(pidFile, 'utf8').trim());
  if (Number.isInteger(pid) && pid > 0) {
    try { process.kill(pid, 'SIGTERM'); } catch (_) {}
    const deadline = Date.now() + 3000;
    while (Date.now() < deadline && isAlive(pid)) {
      sleepMs(15);
    }
    if (isAlive(pid)) {
      try { process.kill(pid, 'SIGKILL'); } catch (_) {}
      const killDeadline = Date.now() + 2000;
      while (Date.now() < killDeadline && isAlive(pid)) {
        sleepMs(15);
      }
    }
  }
  try { fs.unlinkSync(pidFile); } catch (_) {}
}
"#,
    )
    .unwrap();
}

pub const CLEAN_WALLET_SERVER: &str = r#"import http from 'node:http';

const port = Number(process.env.API_PORT);
let availableCents = 500;
const status = { t1: 'NONE', t2: 'NONE' };
const debits = { t1: 0, t2: 0 };

const srv = http.createServer((req, res) => {
  const send = (code, body) => {
    res.writeHead(code, { 'content-type': 'application/json' });
    res.end(JSON.stringify(body));
  };
  if (req.url === '/health') {
    return send(200, { ok: true });
  }
  if (req.method === 'GET' && req.url === '/wallet') {
    return send(200, { availableCents, t1Status: status.t1, t1Debits: debits.t1 });
  }
  if (req.method === 'POST' && req.url === '/tx/t1/open') {
    const openDebit = 200;
    availableCents -= openDebit;
    status.t1 = 'PROCESSING';
    debits.t1 += 1;
    return send(200, { ok: true, availableCents, status: status.t1, debits: debits.t1 });
  }
  if (req.method === 'POST' && req.url === '/tx/t1/approve') {
    const debitExtra = 0;
    availableCents -= debitExtra;
    status.t1 = 'PAID';
    const label = 'approved';
    return send(200, { ok: true, label, availableCents, txStatus: status.t1 });
  }
  return send(404, { error: 'not found' });
});
srv.listen(port, '127.0.0.1');
"#;

pub const PATCH_01_HTTP_ONLY: &str = "\
diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs
--- a/apps/wallet/server.mjs
+++ b/apps/wallet/server.mjs
@@ -29,3 +29,3 @@
     status.t1 = 'PAID';
-    const label = 'approved';
+    const label = 'wrong-label';
     return send(200, { ok: true, label, availableCents, txStatus: status.t1 });
";

pub const PATCH_02_TLA_ONLY: &str = "\
diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs
--- a/apps/wallet/server.mjs
+++ b/apps/wallet/server.mjs
@@ -26,3 +26,3 @@
   if (req.method === 'POST' && req.url === '/tx/t1/approve') {
-    const debitExtra = 0;
+    const debitExtra = 400;
     availableCents -= debitExtra;
";

pub const PATCH_03_BOTH: &str = "\
diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs
--- a/apps/wallet/server.mjs
+++ b/apps/wallet/server.mjs
@@ -19,3 +19,3 @@
   if (req.method === 'POST' && req.url === '/tx/t1/open') {
-    const openDebit = 200;
+    const openDebit = 600;
     availableCents -= openDebit;
@@ -29,3 +29,3 @@
     status.t1 = 'PAID';
-    const label = 'approved';
+    const label = 'corrupted-label';
     return send(200, { ok: true, label, availableCents, txStatus: status.t1 });
";

pub const PATCH_04_NOOP: &str = "\
diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs
--- a/apps/wallet/server.mjs
+++ b/apps/wallet/server.mjs
@@ -13,2 +13,3 @@
   if (req.url === '/health') {
+    // harmless comment that changes no behavior
     return send(200, { ok: true });
";

pub struct WalletHarness {
    _dir: tempfile::TempDir,
    pub root: PathBuf,
    pub cfg_path: PathBuf,
    pub spec_path: PathBuf,
    pub mutants_dir: PathBuf,
    pub sha: String,
}

pub fn setup_wallet_harness() -> WalletHarness {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo_dir = root.join("wallet-repo");
    let hooks_dir = root.join("hooks");
    std::fs::create_dir_all(repo_dir.join("apps/wallet")).unwrap();

    git_ok(&repo_dir, &["init", "-q"]);
    git_ok(&repo_dir, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo_dir.join("apps/wallet/server.mjs"), CLEAN_WALLET_SERVER).unwrap();
    let sha = git_commit_all(&repo_dir, "conforming wallet server");

    write_node_hooks(&hooks_dir, "apps/wallet/server.mjs");

    let (api_port, prov_port) = ports::slot_ports();
    let hooks_slash = hooks_dir.to_string_lossy().replace('\\', "/");
    let formal_dir = fixtures_formal_dir();
    let lib_slash = formal_dir.join("lib").to_string_lossy().replace('\\', "/");
    let tla_slash = formal_dir
        .join("WalletLedger.tla")
        .to_string_lossy()
        .replace('\\', "/");

    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version: 2
repo: ./wallet-repo
workdir: .anabasis
services:
  wallet:
    port: {api_port}
    pid_file: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-wallet.pid"
    healthcheck:
      path: /health
      status: 200
      timeout_s: 30
      interval_ms: 80
providers:
  port_base: {prov_port}
  max_per_run: 1
slots:
  default: 1
  max: 1
  port_offset: {{ base: 20, step: 10 }}
  env:
    API_PORT: "{{{{services.wallet.port}}}}"
    API_PID_FILE: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-wallet.pid"
lifecycle:
  up: "node \"{hooks_slash}/up.mjs\""
  down: "node \"{hooks_slash}/down.mjs\""
mutant:
  allow_paths: ["apps/"]
formal:
  library_paths: ["{lib_slash}"]
  default_hidden: 0
  default_stutter: true
  default_limit: 50000
"#
        ),
    )
    .unwrap();

    let spec_path = root.join("wallet-ledger.yaml");
    std::fs::write(
        &spec_path,
        format!(
            r#"id: wallet-ledger-mutation
title: Wallet open+approve enforces HTTP contract and WalletLedger.tla invariants
source: WalletLedger.tla
formal:
  spec: "{tla_slash}"
  mode: strict
  probes:
    wallet:
      type: http
      service: wallet
      method: GET
      path: /wallet
  initial:
    probes: [wallet]
    state:
      available:
        from: probe.wallet.availableCents
        as: int
        divide_by: 100
      status:
        t1:
          from: probe.wallet.t1Status
          default: "NONE"
        "...": 0
      debits:
        t1:
          from: probe.wallet.t1Debits
          as: int
        "...": 0
steps:
  - type: http
    name: open and debit t1
    role: proof
    service: wallet
    method: POST
    path: /tx/t1/open
    expect:
      status: 200
      body:
        - {{ path: ok, equals: true }}
    observe:
      action: OpenAndDebit
      params: ["t1"]
      state:
        available:
          from: step.availableCents
          as: int
          divide_by: 100
        status:
          t1:
            from: step.status
          "...": 0
        debits:
          t1:
            from: step.debits
            as: int
          "...": 0
  - type: http
    name: approve t1
    role: proof
    service: wallet
    method: POST
    path: /tx/t1/approve
    expect:
      status: 200
      body:
        - {{ path: ok, equals: true }}
        - {{ path: label, equals: "approved" }}
    observe:
      action: Approve
      params: ["t1"]
      state:
        available:
          from: step.availableCents
          as: int
          divide_by: 100
        status:
          t1:
            from: step.txStatus
            map:
              PAID: APPROVED
          "...": 0
"#
        ),
    )
    .unwrap();

    let mutants_dir = root.join("mutants");
    std::fs::create_dir_all(&mutants_dir).unwrap();
    std::fs::write(
        mutants_dir.join("01-breaks-http-only.diff"),
        PATCH_01_HTTP_ONLY,
    )
    .unwrap();
    std::fs::write(
        mutants_dir.join("02-breaks-tla-only.diff"),
        PATCH_02_TLA_ONLY,
    )
    .unwrap();
    std::fs::write(mutants_dir.join("03-breaks-both.diff"), PATCH_03_BOTH).unwrap();
    std::fs::write(mutants_dir.join("04-noop-comment.diff"), PATCH_04_NOOP).unwrap();

    WalletHarness {
        _dir: dir,
        root,
        cfg_path,
        spec_path,
        mutants_dir,
        sha,
    }
}
