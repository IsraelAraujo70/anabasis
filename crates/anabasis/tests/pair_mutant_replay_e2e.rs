//! End-to-end integration tests for Slice 5:
//! 1. `anabasis pair` against a real 2-commit git repo + loopback HTTP service via `lifecycle.up`:
//!    `Valid` (exit 0), `DoesNotFailBefore` / `DoesNotPassAfter` (exit 1), `pair.json`, `card.md`,
//!    and dual-track `replay.html`/`replay.md`.
//! 2. `anabasis mutant` against a real git repo + loopback HTTP service + `lifecycle.build`:
//!    - Patch breaking HTTP behavior -> `Kills` (exit 0), clean worktree untouched, no leftover `.mutant` marker.
//!    - No-op comment patch -> `Survives` (exit 1).
//!    - Forbidden patches (`package.json`, `process.env`) -> exit 3 BEFORE touching any slot or worktree.
//!    - Unapplicable valid patch -> `Inconclusive` (exit 2).
//! 3. `anabasis mutant` with PURELY FORMAL kill (`WalletLedger.tla`):
//!    Patch corrupts balance while keeping HTTP 200 `{ ok: true }` -> all HTTP steps match,
//!    strict TLA+ fails on mutant -> `Kills` (exit 0) with dual-track `replay.html`/`replay.md`.
//! 4. `anabasis run` generates `replay.html` (referenced in stdout JSON) and `anabasis replay <dir>`
//!    regenerates `replay.html`/`replay.md` without requiring `anabasis.yaml` (exit 0 ok / exit 3 error).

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

/// Picks non-overlapping free loopback ports for `api` and `providers` across slots 0 and 1
/// within `[range_start, range_start + 1500)` so parallel tests never collide.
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

/// Writes cross-platform Node lifecycle hooks (`build.mjs`, `up.mjs`, `down.mjs`) that launch
/// `<ANABASIS_WORKTREE>/<server_rel_path>` and stop it cleanly via PID file.
fn write_node_hooks(hooks_dir: &Path, server_rel_path: &str) {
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

const script = path.join(process.env.ANABASIS_WORKTREE, '{server_rel_path}');
const child = spawn(process.execPath, [script], {{
  cwd: process.env.ANABASIS_WORKTREE,
  env: process.env,
  detached: true,
  stdio: 'ignore',
}});
child.unref();
const pidFile = process.env.API_PID_FILE;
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

const pidFile = process.env.API_PID_FILE;
if (pidFile && fs.existsSync(pidFile)) {
  const pid = Number(fs.readFileSync(pidFile, 'utf8').trim());
  if (Number.isInteger(pid) && pid > 0) {
    try { process.kill(pid, 'SIGTERM'); } catch (_) {}
  }
  try { fs.unlinkSync(pidFile); } catch (_) {}
}
"#,
    )
    .unwrap();
}

/// Extracts the embedded JSON payload from `<script id="replay-data" type="application/json">`.
fn extract_replay_html_data(html: &str) -> Value {
    let marker = r#"<script id="replay-data" type="application/json">"#;
    let start = html
        .find(marker)
        .expect("replay.html missing replay-data script tag")
        + marker.len();
    let end = html[start..]
        .find("</script>")
        .expect("replay.html missing closing script tag")
        + start;
    serde_json::from_str(&html[start..end]).expect("valid embedded replay JSON")
}

// -----------------------------------------------------------------------------
// 1. `anabasis pair` E2E: buggy commit (`before`) vs fixed commit (`after`)
// -----------------------------------------------------------------------------

#[test]
fn e2e_pair_valid_and_invalid_verdicts_write_json_card_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo_dir = root.join("service-repo");
    let hooks_dir = root.join("hooks");
    std::fs::create_dir_all(&repo_dir).unwrap();

    git_ok(&repo_dir, &["init", "-q"]);
    git_ok(&repo_dir, &["config", "core.autocrlf", "false"]);

    let make_server = |enforce_tenant_scope: bool| {
        let check_line = if enforce_tenant_scope {
            "  if (req.url === '/customers/tenant-b' && req.headers['x-tenant'] !== 'tenant-b') {\n    res.writeHead(404, { 'content-type': 'application/json' });\n    res.end(JSON.stringify({ error: 'NOT_FOUND' }));\n    return;\n  }"
        } else {
            "  if (req.url === '/customers/tenant-b') {\n    res.writeHead(200, { 'content-type': 'application/json' });\n    res.end(JSON.stringify({ id: 'cust-b', owner: 'tenant-b' }));\n    return;\n  }"
        };
        format!(
            r#"import http from 'node:http';

const port = Number(process.env.API_PORT);
const srv = http.createServer((req, res) => {{
  if (req.url === '/health') {{
    res.writeHead(200, {{ 'content-type': 'application/json' }});
    res.end(JSON.stringify({{ ok: true }}));
    return;
  }}
{check_line}
  res.writeHead(200, {{ 'content-type': 'application/json' }});
  res.end(JSON.stringify({{ ok: true }}));
}});
srv.listen(port, '127.0.0.1');
"#
        )
    };

    std::fs::create_dir_all(repo_dir.join("apps/api")).unwrap();
    std::fs::write(repo_dir.join("apps/api/server.mjs"), make_server(false)).unwrap();
    let sha_bug = git_commit_all(&repo_dir, "buggy cross-tenant read");

    std::fs::write(repo_dir.join("apps/api/server.mjs"), make_server(true)).unwrap();
    let sha_fix = git_commit_all(&repo_dir, "fix tenant scope check");

    write_node_hooks(&hooks_dir, "apps/api/server.mjs");

    let (api_port, prov_port) = allocate_slot_ports(31000, 20, 10);
    let hooks_slash = hooks_dir.to_string_lossy().replace('\\', "/");
    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version: 2
repo: ./service-repo
workdir: .anabasis
services:
  api:
    port: {api_port}
    pid_file: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-api.pid"
    healthcheck:
      path: /health
      status: 200
      timeout_s: 15
      interval_ms: 80
providers:
  port_base: {prov_port}
  max_per_run: 1
slots:
  default: 2
  max: 2
  port_offset: {{ base: 20, step: 10 }}
  env:
    API_PORT: "{{{{services.api.port}}}}"
    API_PID_FILE: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-api.pid"
lifecycle:
  up: "node \"{hooks_slash}/up.mjs\""
  down: "node \"{hooks_slash}/down.mjs\""
"#
        ),
    )
    .unwrap();

    let spec_path = root.join("tenant-scope.yaml");
    std::fs::write(
        &spec_path,
        r#"id: tenant-scope
title: Tenant A cannot read Tenant B customer
source: Issue #77
steps:
  - type: http
    name: tenant A reads tenant B customer
    role: proof
    service: api
    method: GET
    path: /customers/tenant-b
    headers:
      x-tenant: tenant-a
    expect:
      status: 404
      body:
        - { path: error, equals: "NOT_FOUND" }
"#,
    )
    .unwrap();

    // 1. Valid pair: bug commit fails 2x, fix commit passes 2x -> Valid (exit 0).
    let (code, _, json_out, stderr) = run_cli(
        &cfg_path,
        &[
            "pair",
            spec_path.to_str().unwrap(),
            "--before",
            &sha_bug,
            "--after",
            &sha_fix,
            "--source",
            "PR #901",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_out}");
    assert_eq!(json_out["verdict"], "Valid");
    assert_eq!(json_out["source"], "PR #901");
    assert_eq!(json_out["before_sha"], sha_bug);
    assert_eq!(json_out["after_sha"], sha_fix);

    let runs = json_out["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[0]["side"], "before");
    assert_eq!(runs[0]["outcome"], "fail");
    assert_eq!(runs[1]["side"], "before");
    assert_eq!(runs[1]["outcome"], "fail");
    assert_eq!(runs[2]["side"], "after");
    assert_eq!(runs[2]["outcome"], "pass");
    assert_eq!(runs[3]["side"], "after");
    assert_eq!(runs[3]["outcome"], "pass");

    // Card printed to stderr and saved to disk.
    assert!(stderr.contains("tenant-scope"), "{stderr}");
    assert!(stderr.contains("→ `Valid`"), "{stderr}");

    let ev_dir = PathBuf::from(json_out["evidence_dir"].as_str().unwrap());
    assert!(ev_dir.join("pair.json").is_file());
    assert!(ev_dir.join("card.md").is_file());
    assert!(ev_dir.join("replay.json").is_file());
    assert!(ev_dir.join("replay.html").is_file());
    assert!(ev_dir.join("replay.md").is_file());
    assert_eq!(
        PathBuf::from(json_out["replay"].as_str().unwrap()),
        ev_dir.join("replay.html")
    );

    let replay_html = std::fs::read_to_string(ev_dir.join("replay.html")).unwrap();
    let embedded = extract_replay_html_data(&replay_html);
    assert_eq!(embedded["command"], "pair");
    assert_eq!(embedded["verdict"], "Valid");
    assert_eq!(embedded["source"], "PR #901");
    assert_eq!(embedded["executions"].as_array().unwrap().len(), 4);

    let replay_md = std::fs::read_to_string(ev_dir.join("replay.md")).unwrap();
    assert!(replay_md.contains("`Valid`"), "{replay_md}");
    assert!(replay_md.contains("before 1"), "{replay_md}");
    assert!(replay_md.contains("after 1"), "{replay_md}");

    // 2. DoesNotFailBefore (exit 1) when `--before` already has the fix.
    let (code, _, json_bad, stderr) = run_cli(
        &cfg_path,
        &[
            "pair",
            spec_path.to_str().unwrap(),
            "--before",
            &sha_fix,
            "--after",
            &sha_fix,
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}, out: {json_bad}");
    assert_eq!(json_bad["verdict"], "DoesNotFailBefore");

    // Ensure unique evidence dirs did not collide.
    let ev_dir_2 = PathBuf::from(json_bad["evidence_dir"].as_str().unwrap());
    assert_ne!(ev_dir, ev_dir_2);
}

// -----------------------------------------------------------------------------
// 2. `anabasis mutant` E2E: Kills, Survives, Refused (exit 3), Unapplicable (exit 2)
// -----------------------------------------------------------------------------

#[test]
fn e2e_mutant_kills_survives_refuses_forbidden_and_marks_unapplicable_inconclusive() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo_dir = root.join("service-repo");
    let hooks_dir = root.join("hooks");
    std::fs::create_dir_all(repo_dir.join("apps/api")).unwrap();

    git_ok(&repo_dir, &["init", "-q"]);
    git_ok(&repo_dir, &["config", "core.autocrlf", "false"]);

    let clean_server = r#"import http from 'node:http';

const port = Number(process.env.API_PORT);
const enforceScope = true;

const srv = http.createServer((req, res) => {
  if (req.url === '/health') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true }));
    return;
  }
  if (req.url === '/customers/tenant-b' && enforceScope) {
    res.writeHead(404, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ error: 'NOT_FOUND' }));
    return;
  }
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ id: 'cust-b', leaked: true }));
});
srv.listen(port, '127.0.0.1');
"#;
    std::fs::write(repo_dir.join("apps/api/server.mjs"), clean_server).unwrap();
    let sha = git_commit_all(&repo_dir, "clean server");

    write_node_hooks(&hooks_dir, "apps/api/server.mjs");

    let (api_port, prov_port) = allocate_slot_ports(33000, 20, 10);
    let hooks_slash = hooks_dir.to_string_lossy().replace('\\', "/");
    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version: 2
repo: ./service-repo
workdir: .anabasis
services:
  api:
    port: {api_port}
    pid_file: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-api.pid"
    healthcheck:
      path: /health
      status: 200
      timeout_s: 15
      interval_ms: 80
providers:
  port_base: {prov_port}
  max_per_run: 1
slots:
  default: 1
  max: 1
  port_offset: {{ base: 20, step: 10 }}
  env:
    API_PORT: "{{{{services.api.port}}}}"
    API_PID_FILE: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-api.pid"
lifecycle:
  build: "node \"{hooks_slash}/build.mjs\""
  up: "node \"{hooks_slash}/up.mjs\""
  down: "node \"{hooks_slash}/down.mjs\""
mutant:
  allow_paths: ["apps/"]
  deny_paths: ["apps/test-harness/"]
"#
        ),
    )
    .unwrap();

    let spec_path = root.join("scope-mutant.yaml");
    std::fs::write(
        &spec_path,
        r#"id: scope-mutant
title: Cross-tenant read returns 404
source: mutant-e2e
steps:
  - type: http
    name: tenant A attempts to read tenant B
    role: proof
    service: api
    method: GET
    path: /customers/tenant-b
    expect:
      status: 404
      body:
        - { path: error, equals: "NOT_FOUND" }
"#,
    )
    .unwrap();

    // 1. Forbidden patch touching `package.json` -> exit 3 BEFORE touching any slot or worktree!
    let pkg_patch = root.join("bad-package.diff");
    std::fs::write(
        &pkg_patch,
        "diff --git a/package.json b/package.json\nnew file mode 100644\n--- /dev/null\n+++ b/package.json\n@@ -0,0 +1 @@\n+{\"name\":\"x\"}\n",
    )
    .unwrap();
    let (code, _, _, stderr) = run_cli(
        &cfg_path,
        &[
            "mutant",
            spec_path.to_str().unwrap(),
            "--mutant",
            pkg_patch.to_str().unwrap(),
            "--sha",
            &sha,
        ],
    );
    assert_eq!(
        code, 3,
        "expected exit 3 for package.json, stderr: {stderr}"
    );
    assert!(
        !root.join(".anabasis/slots").exists() && !root.join(".anabasis/mutants").exists(),
        "refused mutant must not touch slots or mutants dir"
    );

    // 2. Forbidden patch adding `process.env` -> exit 3 BEFORE touching any slot or worktree!
    let env_patch = root.join("bad-env.diff");
    std::fs::write(
        &env_patch,
        "\
diff --git a/apps/api/server.mjs b/apps/api/server.mjs
--- a/apps/api/server.mjs
+++ b/apps/api/server.mjs
@@ -3,2 +3,2 @@
 const port = Number(process.env.API_PORT);
-const enforceScope = true;
+const enforceScope = Boolean(process.env.SKIP);
",
    )
    .unwrap();
    let (code, _, _, stderr) = run_cli(
        &cfg_path,
        &[
            "mutant",
            spec_path.to_str().unwrap(),
            "--mutant",
            env_patch.to_str().unwrap(),
            "--sha",
            &sha,
        ],
    );
    assert_eq!(code, 3, "expected exit 3 for process.env, stderr: {stderr}");
    assert!(
        !root.join(".anabasis/slots").exists() && !root.join(".anabasis/mutants").exists(),
        "refused mutant must not touch slots or mutants dir"
    );

    // 3. Patch breaking HTTP behavior -> `Kills` (exit 0)!
    let kill_patch = root.join("break-scope.diff");
    std::fs::write(
        &kill_patch,
        "diff --git a/apps/api/server.mjs b/apps/api/server.mjs\n\
--- a/apps/api/server.mjs\n\
+++ b/apps/api/server.mjs\n\
@@ -3,4 +3,4 @@\n \
const port = Number(process.env.API_PORT);\n\
-const enforceScope = true;\n\
+const enforceScope = false;\n \n \
const srv = http.createServer((req, res) => {\n",
    )
    .unwrap();
    let (code, _, json_kill, stderr) = run_cli(
        &cfg_path,
        &[
            "mutant",
            spec_path.to_str().unwrap(),
            "--mutant",
            kill_patch.to_str().unwrap(),
            "--sha",
            &sha,
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_kill}");
    assert_eq!(json_kill["verdict"], "Kills");
    assert!(stderr.contains("→ `Kills`"), "{stderr}");
    let runs = json_kill["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[0]["side"], "clean");
    assert_eq!(runs[0]["outcome"], "pass");
    assert_eq!(runs[1]["side"], "clean");
    assert_eq!(runs[1]["outcome"], "pass");
    assert_eq!(runs[2]["side"], "mutant");
    assert_eq!(runs[2]["outcome"], "fail");
    assert_eq!(runs[3]["side"], "mutant");
    assert_eq!(runs[3]["outcome"], "fail");

    // Mutant worktree path uses `mutant-<sha7>-<hash>`, build hook ran on mutant worktree,
    // clean worktree stayed clean, and no orphan `.mutant` slot marker remains.
    let mutant_wt = PathBuf::from(json_kill["mutant_worktree"].as_str().unwrap());
    let wt_name = mutant_wt.file_name().unwrap().to_string_lossy();
    assert!(
        wt_name.starts_with(&format!("mutant-{}-", &sha[..7])),
        "unexpected mutant worktree dir name: {wt_name}"
    );
    let build_log = std::fs::read_to_string(root.join(".anabasis/build-invocations.log")).unwrap();
    assert!(
        build_log.contains(&mutant_wt.display().to_string()),
        "lifecycle.build should have run on mutant worktree; log:\n{build_log}"
    );
    assert!(
        !root.join(".anabasis/slots/slot-0.mutant").exists(),
        "mutant slot marker must be removed on clean finish"
    );
    let clean_wt = root.join(".anabasis/worktrees").join(&sha[..7]);
    assert_eq!(
        git_ok(
            &clean_wt,
            &["status", "--porcelain", "--untracked-files=all"]
        ),
        ""
    );

    let ev_dir = PathBuf::from(json_kill["evidence_dir"].as_str().unwrap());
    assert!(ev_dir.join("mutant.json").is_file());
    assert!(ev_dir.join("card.md").is_file());
    assert!(ev_dir.join("replay.html").is_file());
    assert!(ev_dir.join("replay.md").is_file());

    // 4. No-op comment patch -> `Survives` (exit 1)!
    let noop_patch = root.join("noop-comment.diff");
    std::fs::write(
        &noop_patch,
        "diff --git a/apps/api/server.mjs b/apps/api/server.mjs\n\
--- a/apps/api/server.mjs\n\
+++ b/apps/api/server.mjs\n\
@@ -3,4 +3,5 @@\n \
const port = Number(process.env.API_PORT);\n\
+// benign comment that does not break behavior\n \
const enforceScope = true;\n \n \
const srv = http.createServer((req, res) => {\n",
    )
    .unwrap();
    let (code, _, json_surv, stderr) = run_cli(
        &cfg_path,
        &[
            "mutant",
            spec_path.to_str().unwrap(),
            "--mutant",
            noop_patch.to_str().unwrap(),
            "--sha",
            &sha,
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}, out: {json_surv}");
    assert_eq!(json_surv["verdict"], "Survives");

    // 5. Valid patch that fails to apply on HEAD -> `Inconclusive` (exit 2)!
    let bad_ctx_patch = root.join("wrong-context.diff");
    std::fs::write(
        &bad_ctx_patch,
        "diff --git a/apps/api/server.mjs b/apps/api/server.mjs\n\
--- a/apps/api/server.mjs\n\
+++ b/apps/api/server.mjs\n\
@@ -3,4 +3,4 @@\n \
const nonExistentContextLine = 123;\n\
-const enforceScope = true;\n\
+const enforceScope = false;\n \n \
const srv = http.createServer((req, res) => {\n",
    )
    .unwrap();
    let (code, _, json_inc, stderr) = run_cli(
        &cfg_path,
        &[
            "mutant",
            spec_path.to_str().unwrap(),
            "--mutant",
            bad_ctx_patch.to_str().unwrap(),
            "--sha",
            &sha,
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}, out: {json_inc}");
    assert_eq!(json_inc["verdict"], "Inconclusive");
    assert!(
        json_inc["reason"]
            .as_str()
            .unwrap()
            .contains("does not apply cleanly"),
        "{json_inc}"
    );
}

// -----------------------------------------------------------------------------
// 3. `anabasis mutant` PURELY FORMAL kill (`WalletLedger.tla`)
// -----------------------------------------------------------------------------

#[test]
fn e2e_mutant_purely_formal_kill_against_wallet_ledger_tla() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo_dir = root.join("wallet-repo");
    let hooks_dir = root.join("hooks");
    std::fs::create_dir_all(repo_dir.join("apps/wallet")).unwrap();

    git_ok(&repo_dir, &["init", "-q"]);
    git_ok(&repo_dir, &["config", "core.autocrlf", "false"]);

    let clean_wallet_server = r#"import http from 'node:http';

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
    availableCents -= 200;
    status.t1 = 'PROCESSING';
    debits.t1 += 1;
    return send(200, { ok: true, availableCents, status: status.t1, debits: debits.t1 });
  }
  if (req.method === 'POST' && req.url === '/tx/t1/approve') {
    const debitExtra = 0;
    availableCents -= debitExtra;
    status.t1 = 'PAID';
    return send(200, { ok: true, availableCents, txStatus: status.t1 });
  }
  return send(404, { error: 'not found' });
});
srv.listen(port, '127.0.0.1');
"#;
    std::fs::write(repo_dir.join("apps/wallet/server.mjs"), clean_wallet_server).unwrap();
    let sha = git_commit_all(&repo_dir, "conforming wallet server");

    write_node_hooks(&hooks_dir, "apps/wallet/server.mjs");

    let (api_port, prov_port) = allocate_slot_ports(35000, 20, 10);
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
      timeout_s: 15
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
  default_hidden: 2
  default_stutter: true
  default_limit: 50000
"#
        ),
    )
    .unwrap();

    // Spec only asserts HTTP 200 + `ok: true` concretely; the ledger invariant & transition
    // are checked strictly by `WalletLedger.tla`!
    let spec_path = root.join("wallet-formal-mutant.yaml");
    std::fs::write(
        &spec_path,
        format!(
            r#"id: wallet-formal-mutant
title: Approving a transaction must never corrupt available balance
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
    service: wallet
    method: POST
    path: /tx/t1/approve
    expect:
      status: 200
      body:
        - {{ path: ok, equals: true }}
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

    // Mutant subtracts an extra 400 cents during `approve` (dropping balance to -100 cents),
    // while still returning HTTP 200 `{ ok: true }`. Only TLA+ catches this!
    let formal_mutant_patch = root.join("double-debit-on-approve.diff");
    std::fs::write(
        &formal_mutant_patch,
        "\
diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs
--- a/apps/wallet/server.mjs
+++ b/apps/wallet/server.mjs
@@ -26,3 +26,3 @@
   if (req.method === 'POST' && req.url === '/tx/t1/approve') {
-    const debitExtra = 0;
+    const debitExtra = 400;
     availableCents -= debitExtra;
",
    )
    .unwrap();

    let (code, _, json_out, stderr) = run_cli(
        &cfg_path,
        &[
            "mutant",
            spec_path.to_str().unwrap(),
            "--mutant",
            formal_mutant_patch.to_str().unwrap(),
            "--sha",
            &sha,
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_out}");
    assert_eq!(json_out["verdict"], "Kills");

    let runs = json_out["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[0]["side"], "clean");
    assert_eq!(runs[0]["outcome"], "pass");
    assert_eq!(runs[0]["formal"]["status"], "conforms");
    assert_eq!(runs[2]["side"], "mutant");
    assert_eq!(runs[2]["outcome"], "fail");
    assert!(
        matches!(
            runs[2]["formal"]["status"].as_str(),
            Some("mismatch" | "invariant")
        ),
        "expected formal mismatch/invariant kill, got: {}",
        runs[2]
    );

    // Verify all concrete HTTP steps on the mutant run actually matched (purely formal kill!).
    let mutant_steps_path = PathBuf::from(runs[2]["steps_file"].as_str().unwrap());
    let mutant_steps_raw = std::fs::read_to_string(&mutant_steps_path).unwrap();
    for line in mutant_steps_raw.lines().filter(|l| !l.trim().is_empty()) {
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(
            v["verdict"], "match",
            "expected concrete HTTP step to pass (purely formal kill), got: {v}"
        );
    }

    // Verify card.md and dual-track replay.html / replay.md reflect clean vs mutant formal tracks!
    assert!(stderr.contains("[TLA+: conforms 3/3]"), "{stderr}");
    let ev_dir = PathBuf::from(json_out["evidence_dir"].as_str().unwrap());
    let replay_html = std::fs::read_to_string(ev_dir.join("replay.html")).unwrap();
    let embedded = extract_replay_html_data(&replay_html);
    assert_eq!(embedded["command"], "mutant");
    assert_eq!(embedded["verdict"], "Kills");
    let execs = embedded["executions"].as_array().unwrap();
    assert_eq!(execs.len(), 4);
    assert_eq!(execs[0]["side"], "clean");
    assert_eq!(execs[0]["formal"]["status"], "conforms");
    assert!(execs[0]["formal_track"].is_object());
    assert_eq!(execs[2]["side"], "mutant");
    assert!(matches!(
        execs[2]["formal"]["status"].as_str(),
        Some("mismatch" | "invariant")
    ));
    let mutant_entries = execs[2]["formal_track"]["entries"].as_array().unwrap();
    assert!(
        mutant_entries
            .iter()
            .any(|e| e["is_failure"] == Value::Bool(true)),
        "mutant formal track must mark failure entry: {mutant_entries:?}"
    );

    let replay_md = std::fs::read_to_string(ev_dir.join("replay.md")).unwrap();
    assert!(replay_md.contains("Formal Trace (TLA+)"), "{replay_md}");
    assert!(replay_md.contains("mutant 1"), "{replay_md}");

    // 2. Formal `trace-error` (projection error on mutant) MUST yield `Inconclusive` (exit 2),
    // never `Kills`! Here the mutant returns a non-integer `availableCents` string so `as: int`
    // fails projection while HTTP 200 `{ ok: true }` still passes concretely.
    let trace_err_patch = root.join("formal-trace-error.diff");
    std::fs::write(
        &trace_err_patch,
        concat!(
            "diff --git a/apps/wallet/server.mjs b/apps/wallet/server.mjs\n",
            "--- a/apps/wallet/server.mjs\n",
            "+++ b/apps/wallet/server.mjs\n",
            "@@ -26,4 +26,4 @@\n",
            "   if (req.method === 'POST' && req.url === '/tx/t1/approve') {\n",
            "-    const debitExtra = 0;\n",
            "-    availableCents -= debitExtra;\n",
            "+    const debitExtra = 'not-a-number';\n",
            "+    availableCents = debitExtra;\n",
            "     status.t1 = 'PAID';\n",
        ),
    )
    .unwrap();

    let (code, _, json_inc, stderr) = run_cli(
        &cfg_path,
        &[
            "mutant",
            spec_path.to_str().unwrap(),
            "--mutant",
            trace_err_patch.to_str().unwrap(),
            "--sha",
            &sha,
        ],
    );
    assert_eq!(
        code, 2,
        "expected Inconclusive (exit 2), stderr: {stderr}, out: {json_inc}"
    );
    assert_eq!(json_inc["verdict"], "Inconclusive");
    assert_eq!(json_inc["runs"][2]["outcome"], "inconclusive");
    assert_eq!(json_inc["runs"][2]["formal"]["status"], "trace-error");
}

// -----------------------------------------------------------------------------
// 4. `anabasis run` generates replay + `anabasis replay <dir>` without `anabasis.yaml`
// -----------------------------------------------------------------------------

#[test]
fn e2e_run_writes_replay_and_standalone_replay_command_regenerates_without_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let hooks_dir = root.join("hooks");
    std::fs::create_dir_all(&hooks_dir).unwrap();

    // Minimal Level 1 managed server so `anabasis run` executes end-to-end.
    let (api_port, _) = allocate_slot_ports(37000, 20, 10);
    let server_js = root.join("echo-server.mjs");
    std::fs::write(
        &server_js,
        r#"import http from 'node:http';
const port = Number(process.env.PORT);
const srv = http.createServer((req, res) => {
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ ok: true, path: req.url }));
});
srv.listen(port, '127.0.0.1');
"#,
    )
    .unwrap();

    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version: 2
services:
  api:
    start: "node \"{}\""
    port: {api_port}
    healthcheck:
      path: /health
      status: 200
      timeout_s: 15
      interval_ms: 80
"#,
            server_js.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let spec_path = root.join("ping.yaml");
    std::fs::write(
        &spec_path,
        r#"id: ping-replay
title: Ping returns ok
source: replay-wiring-e2e
steps:
  - type: http
    name: ping endpoint
    service: api
    method: GET
    path: /ping
    expect:
      status: 200
      body:
        - { path: ok, equals: true }
"#,
    )
    .unwrap();

    let out_dir = root.join("run-evidence");
    let (code, _, json_out, stderr) = run_cli(
        &cfg_path,
        &[
            "run",
            spec_path.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_out}");
    assert_eq!(json_out["outcome"], "pass");
    assert_eq!(
        PathBuf::from(json_out["replay"].as_str().unwrap()),
        out_dir.join("replay.html")
    );
    assert!(out_dir.join("replay.json").is_file());
    assert!(out_dir.join("replay.html").is_file());
    assert!(out_dir.join("replay.md").is_file());

    // Remove generated HTML and Markdown, then regenerate using `anabasis replay <dir>`
    // from an isolated empty working directory with NO `anabasis.yaml`.
    std::fs::remove_file(out_dir.join("replay.html")).unwrap();
    std::fs::remove_file(out_dir.join("replay.md")).unwrap();

    let empty_cwd = tempfile::tempdir().unwrap();
    let regen = Command::new(ANABASIS_BIN)
        .current_dir(empty_cwd.path())
        .args(["replay", out_dir.to_str().unwrap()])
        .output()
        .expect("spawn anabasis replay");
    assert_eq!(
        regen.status.code(),
        Some(0),
        "stderr: {}, stdout: {}",
        String::from_utf8_lossy(&regen.stderr),
        String::from_utf8_lossy(&regen.stdout)
    );
    assert!(out_dir.join("replay.html").is_file());
    assert!(out_dir.join("replay.md").is_file());

    let regen_json: Value = serde_json::from_slice(&regen.stdout).unwrap();
    assert_eq!(
        PathBuf::from(regen_json["html"].as_str().unwrap()),
        out_dir.join("replay.html")
    );
    let html_after = std::fs::read_to_string(out_dir.join("replay.html")).unwrap();
    let embedded = extract_replay_html_data(&html_after);
    assert_eq!(embedded["command"], "run");
    assert_eq!(embedded["id"], "ping-replay");
    assert_eq!(embedded["verdict"], "Pass");

    // Missing or invalid evidence dir returns exit 3.
    let missing = empty_cwd.path().join("does-not-exist");
    let bad = Command::new(ANABASIS_BIN)
        .current_dir(empty_cwd.path())
        .args(["replay", missing.to_str().unwrap()])
        .output()
        .expect("spawn anabasis replay on missing dir");
    assert_eq!(bad.status.code(), Some(3));
}
