//! End-to-end integration tests for Slice 13 (`anabasis mutant` with a folder):
//! 1. Real git repo + real loopback HTTP wallet server + `WalletLedger.tla` with
//!    4 real mutant patches in the same `--mutant` directory:
//!    - `01-breaks-http-only.diff` -> `KilledByConcreteOnly`
//!    - `02-breaks-tla-only.diff`  -> `KilledByFormalOnly`
//!    - `03-breaks-both.diff`      -> `KilledByBoth`
//!    - `04-noop-comment.diff`     -> `Survived`
//!
//!    Verifies exact `combined_score_pct` (75.0), `concrete_score_pct` (50.0),
//!    `formal_score_pct` (50.0), `mutant_suite.json`, `mutant_suite.md`,
//!    `--min-formal-score` / `--min-score` gates (exit 0 when met, exit 1 when above),
//!    clean worktree preservation, and zero leftover `.mutant` markers.
//! 2. Pre-validation refusal (exit 3 before touching any slot) when any `.diff`
//!    violates `MutantPolicy` or score thresholds are out of `0.0..=100.0`.
//! 3. Clean baseline failure (`DoesNotPassClean`, exit 1, skips mutants) and
//!    time budget expiry (`--budget-min 0` -> `NotRun`, exit 2).

use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

fn fixtures_formal_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("formal")
}

fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {} failed in {}: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn git_commit_all(repo: &Path, message: &str) -> String {
    git_ok(repo, &["add", "."]);
    git_ok(
        repo,
        &[
            "-c",
            "user.email=ci@example.test",
            "-c",
            "user.name=ci",
            "commit",
            "-q",
            "-m",
            message,
        ],
    );
    git_ok(repo, &["rev-parse", "HEAD"])
}

fn run_cli(config: &Path, args: &[&str]) -> (i32, String, Value, String) {
    let output = Command::new(ANABASIS_BIN)
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .expect("spawn anabasis CLI");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let parsed = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (code, stdout, parsed, stderr)
}

fn allocate_slot_ports(range_start: u16, offset_base: u16, offset_step: u16) -> (u16, u16) {
    for candidate in range_start..(range_start + 1500) {
        let p0 = candidate;
        let p1 = candidate + offset_base + offset_step;
        let prov0 = candidate + 5;
        let prov1 = prov0 + offset_base + offset_step;
        if [p0, p1, prov0, prov1]
            .into_iter()
            .all(|p| TcpListener::bind((Ipv4Addr::LOCALHOST, p)).is_ok())
        {
            return (p0, prov0);
        }
    }
    panic!("failed to allocate free test ports starting at {range_start}");
}

fn write_node_hooks(hooks_dir: &Path, server_rel_path: &str) {
    std::fs::create_dir_all(hooks_dir).unwrap();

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

const CLEAN_WALLET_SERVER: &str = r#"import http from 'node:http';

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

const PATCH_01_HTTP_ONLY: &str = "\
diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs
--- a/apps/wallet/server.mjs
+++ b/apps/wallet/server.mjs
@@ -29,3 +29,3 @@
     status.t1 = 'PAID';
-    const label = 'approved';
+    const label = 'wrong-label';
     return send(200, { ok: true, label, availableCents, txStatus: status.t1 });
";

const PATCH_02_TLA_ONLY: &str = "\
diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs
--- a/apps/wallet/server.mjs
+++ b/apps/wallet/server.mjs
@@ -26,3 +26,3 @@
   if (req.method === 'POST' && req.url === '/tx/t1/approve') {
-    const debitExtra = 0;
+    const debitExtra = 400;
     availableCents -= debitExtra;
";

const PATCH_03_BOTH: &str = "\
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

const PATCH_04_NOOP: &str = "\
diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs
--- a/apps/wallet/server.mjs
+++ b/apps/wallet/server.mjs
@@ -13,2 +13,3 @@
   if (req.url === '/health') {
+    // harmless comment that changes no behavior
     return send(200, { ok: true });
";

struct WalletHarness {
    _dir: tempfile::TempDir,
    root: PathBuf,
    cfg_path: PathBuf,
    spec_path: PathBuf,
    mutants_dir: PathBuf,
    sha: String,
}

fn setup_wallet_harness(port_range_start: u16) -> WalletHarness {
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

    let (api_port, prov_port) = allocate_slot_ports(port_range_start, 20, 10);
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

#[test]
fn e2e_mutant_suite_classifies_four_mutants_and_enforces_formal_score_gates() {
    let h = setup_wallet_harness(24100);
    let out_pass = h.root.join("out-pass");

    // 1. Run with thresholds that match exact scores (formal 50%, combined 75%) -> exit 0!
    let (code, _, json_out, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--sha",
            &h.sha,
            "--out",
            out_pass.to_str().unwrap(),
            "--min-formal-score",
            "50",
            "--min-score",
            "75",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nout: {json_out}");
    assert_eq!(json_out["verdict"], "Pass");
    assert_eq!(json_out["clean_status"], "Pass");
    assert_eq!(json_out["has_formal"], true);
    assert_eq!(json_out["total_mutants"], 4);
    assert_eq!(json_out["evaluated_mutants"], 4);
    assert_eq!(json_out["killed_by_both"], 1);
    assert_eq!(json_out["killed_by_formal_only"], 1);
    assert_eq!(json_out["killed_by_concrete_only"], 1);
    assert_eq!(json_out["survived"], 1);
    assert_eq!(json_out["flaky"], 0);
    assert_eq!(json_out["inconclusive"], 0);
    assert_eq!(json_out["not_run"], 0);
    assert_eq!(json_out["combined_score_pct"], 75.0);
    assert_eq!(json_out["concrete_score_pct"], 50.0);
    assert_eq!(json_out["formal_score_pct"], 50.0);

    let mutants = json_out["mutants"].as_array().unwrap();
    assert_eq!(mutants.len(), 4);

    // 01: KilledByConcreteOnly
    assert_eq!(mutants[0]["name"], "01-breaks-http-only.diff");
    assert_eq!(mutants[0]["classification"], "KilledByConcreteOnly");
    assert_eq!(mutants[0]["concrete_killed"], true);
    assert_eq!(mutants[0]["formal_killed"], false);
    assert_eq!(mutants[0]["formal_status"], "conforms");
    assert!(
        mutants[0]["concrete_reason"]
            .as_str()
            .is_some_and(|r| r.contains("approve t1")),
        "expected concrete_reason for 01: {}",
        mutants[0]
    );

    // 02: KilledByFormalOnly
    assert_eq!(mutants[1]["name"], "02-breaks-tla-only.diff");
    assert_eq!(mutants[1]["classification"], "KilledByFormalOnly");
    assert_eq!(mutants[1]["concrete_killed"], false);
    assert_eq!(mutants[1]["formal_killed"], true);
    assert!(
        matches!(
            mutants[1]["formal_status"].as_str(),
            Some("mismatch" | "invariant")
        ),
        "unexpected formal_status for 02: {}",
        mutants[1]
    );
    assert!(
        mutants[1]["formal_reason"].as_str().is_some(),
        "expected formal_reason for 02: {}",
        mutants[1]
    );

    // 03: KilledByBoth
    assert_eq!(mutants[2]["name"], "03-breaks-both.diff");
    assert_eq!(mutants[2]["classification"], "KilledByBoth");
    assert_eq!(mutants[2]["concrete_killed"], true);
    assert_eq!(mutants[2]["formal_killed"], true);
    assert!(
        matches!(
            mutants[2]["formal_status"].as_str(),
            Some("mismatch" | "invariant")
        ),
        "unexpected formal_status for 03: {}",
        mutants[2]
    );
    assert!(
        mutants[2]["concrete_reason"]
            .as_str()
            .is_some_and(|r| r.contains("approve t1")),
        "expected concrete_reason for 03: {}",
        mutants[2]
    );
    assert!(
        mutants[2]["formal_reason"].as_str().is_some(),
        "expected formal_reason for 03: {}",
        mutants[2]
    );

    // 04: Survived
    assert_eq!(mutants[3]["name"], "04-noop-comment.diff");
    assert_eq!(mutants[3]["classification"], "Survived");
    assert_eq!(mutants[3]["concrete_killed"], false);
    assert_eq!(mutants[3]["formal_killed"], false);
    assert_eq!(mutants[3]["formal_status"], "conforms");

    // Verify mutant_suite.json and mutant_suite.md files written on disk.
    let json_path = out_pass.join("mutant_suite.json");
    let md_path = out_pass.join("mutant_suite.md");
    assert!(json_path.is_file());
    assert!(md_path.is_file());

    let disk_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(disk_json["combined_score_pct"], 75.0);
    assert_eq!(disk_json["concrete_score_pct"], 50.0);
    assert_eq!(disk_json["formal_score_pct"], 50.0);

    let md = std::fs::read_to_string(&md_path).unwrap();
    for needle in [
        "75.00%",
        "50.00%",
        "01-breaks-http-only.diff",
        "KilledByConcreteOnly",
        "02-breaks-tla-only.diff",
        "KilledByFormalOnly",
        "03-breaks-both.diff",
        "KilledByBoth",
        "04-noop-comment.diff",
        "Survived",
    ] {
        assert!(
            md.contains(needle),
            "mutant_suite.md missing '{needle}':\n{md}"
        );
    }
    assert!(stderr.contains("KilledByFormalOnly"), "{stderr}");

    // Ensure no leftover `.mutant` slot marker remains after completion.
    let slots_dir = h.root.join(".anabasis").join("slots");
    for entry in std::fs::read_dir(&slots_dir).unwrap() {
        let p = entry.unwrap().path();
        assert!(
            p.extension().and_then(|e| e.to_str()) != Some("mutant"),
            "leftover mutant marker found: {}",
            p.display()
        );
    }

    // 2. Run with --min-formal-score above 50% -> exit 1!
    let out_fail = h.root.join("out-fail-gate");
    let (code, _, json_fail, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--sha",
            &h.sha,
            "--out",
            out_fail.to_str().unwrap(),
            "--min-formal-score",
            "60",
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}\nout: {json_fail}");
    assert_eq!(json_fail["verdict"], "Fail");
    assert_eq!(json_fail["formal_score_pct"], 50.0);
    assert_eq!(json_fail["combined_score_pct"], 75.0);
    let gate_failures = json_fail["gate_failures"].as_array().unwrap();
    assert_eq!(gate_failures.len(), 1);
    assert!(
        gate_failures[0]
            .as_str()
            .unwrap()
            .contains("--min-formal-score"),
        "{gate_failures:?}"
    );
}

#[test]
fn e2e_mutant_suite_prevalidation_refusal_clean_failure_and_budget_expiry() {
    let h = setup_wallet_harness(24600);

    // 1. Out-of-range --min-formal-score -> exit 3 BEFORE creating slots/workdir.
    let (code, _, _, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--min-formal-score",
            "105",
        ],
    );
    assert_eq!(code, 3, "expected exit 3, stderr: {stderr}");
    assert!(!h.root.join(".anabasis").exists());

    // 2. Any single policy-violating patch refuses the whole suite with exit 3 before touching slots!
    let bad_dir = h.root.join("bad-mutants");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(bad_dir.join("01-ok.diff"), PATCH_04_NOOP).unwrap();
    std::fs::write(
        bad_dir.join("02-forbidden.diff"),
        "\
diff --git a/package.json b/package.json
--- a/package.json
+++ b/package.json
@@ -1 +1 @@
-{}
+{\"bad\": true}
",
    )
    .unwrap();
    let (code, _, _, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            bad_dir.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 3, "expected exit 3, stderr: {stderr}");
    assert!(stderr.contains("02-forbidden.diff"), "{stderr}");
    assert!(
        !h.root.join(".anabasis").exists(),
        "workdir must not be touched on exit 3 pre-validation refusal"
    );

    // 3. Clean baseline failure -> DoesNotPassClean (exit 1), mutants skipped as NotRun.
    let failing_clean_spec = h.root.join("failing-clean.yaml");
    std::fs::write(
        &failing_clean_spec,
        r#"id: fails-clean
title: Fails on clean baseline
source: test
steps:
  - type: http
    name: expect impossible status
    role: proof
    service: wallet
    method: GET
    path: /health
    expect:
      status: 418
"#,
    )
    .unwrap();
    let out_clean_fail = h.root.join("out-clean-fail");
    let (code, _, json_clean, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            failing_clean_spec.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--sha",
            &h.sha,
            "--out",
            out_clean_fail.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}\nout: {json_clean}");
    assert_eq!(json_clean["clean_status"], "DoesNotPassClean");
    assert_eq!(json_clean["verdict"], "DoesNotPassClean");
    assert_eq!(json_clean["evaluated_mutants"], 0);
    assert_eq!(json_clean["not_run"], 4);

    // 4. Budget expiry (`--budget-min 0`) -> clean passes, all mutants marked NotRun -> exit 2.
    let out_budget = h.root.join("out-budget");
    let (code, _, json_budget, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--sha",
            &h.sha,
            "--out",
            out_budget.to_str().unwrap(),
            "--budget-min",
            "0",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}\nout: {json_budget}");
    assert_eq!(json_budget["clean_status"], "Pass");
    assert_eq!(json_budget["verdict"], "Inconclusive");
    assert_eq!(json_budget["evaluated_mutants"], 0);
    assert_eq!(json_budget["not_run"], 4);
}

/// One spec and one patch give the verdict; a folder on either side gives the scores.
#[test]
fn e2e_mutant_takes_a_file_or_a_folder_on_either_side() {
    let h = setup_wallet_harness(25400);
    let patch = h.mutants_dir.join("03-breaks-both.diff");
    let (spec, patch) = (h.spec_path.to_str().unwrap(), patch.to_str().unwrap());

    // One and one, with `--out`: verdict, card and replay in that folder.
    let out = h.root.join("out-one");
    let (code, _, json, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            spec,
            "--mutant",
            patch,
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(json["verdict"], "Kills");
    for file in ["mutant.json", "card.md", "replay.html"] {
        assert!(out.join(file).is_file(), "{file}");
    }

    // A score needs a folder.
    let (code, _, _, stderr) = run_cli(
        &h.cfg_path,
        &["mutant", spec, "--mutant", patch, "--min-score", "50"],
    );
    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("need a folder"), "{stderr}");

    // A folder of specs and one patch.
    let specs = h.root.join("only-spec");
    std::fs::create_dir(&specs).unwrap();
    std::fs::copy(&h.spec_path, specs.join("spec.yaml")).unwrap();
    let (code, _, json, stderr) = run_cli(
        &h.cfg_path,
        &["mutant", specs.to_str().unwrap(), "--mutant", patch],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(json["total_mutants"], 1);
    assert_eq!(json["combined_score_pct"], 100.0);
    assert_eq!(json["mutants"][0]["name"], "03-breaks-both.diff");
}
