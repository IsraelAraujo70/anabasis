//! End-to-end integration tests for:
//! 1. Level 2 git worktree lifecycle (`prepare`/`up`/`down`/`teardown`, deterministic slot
//!    ports, real loopback HTTP service started by `lifecycle.up`, `anabasis run --sha`,
//!    and `anabasis down`).
//! 2. `anabasis run` wired to `formal.rs` (`everystate::conform`) against
//!    `tests/fixtures/formal/WalletLedger.tla`:
//!    - Conforming HTTP trace -> `Pass` (exit 0) + `formal.json` (`status: "conforms"`,
//!      `behavior` populated) + JSON summary.
//!    - Violating HTTP trace (concrete HTTP assertions pass, formal fails) -> `Fail` (exit 1)
//!      in `strict` mode, `Pass` (exit 0) with `--no-formal`, `Pass` (exit 0) in `advisory`
//!      mode (still writing `formal.json`).
//!    - Concrete step failure after collecting formal observations still writes `formal.json`
//!      without masking the concrete failure.
//!    - Formal model load error in `strict` mode -> `Inconclusive` (exit 2).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

fn is_port_open(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok()
}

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
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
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

// -----------------------------------------------------------------------------
// Minimal loopback HTTP server for formal E2E tests
// -----------------------------------------------------------------------------

struct HttpTestServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HttpTestServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &[u8]) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = shutdown.clone();
        let handler = Arc::new(handler);

        let handle = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let h = handler.clone();
                        std::thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let mut reader = BufReader::new(stream.try_clone().unwrap());
                            let mut req_line = String::new();
                            if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
                                return;
                            }
                            let mut parts = req_line.split_whitespace();
                            let method = parts.next().unwrap_or("GET").to_string();
                            let path = parts.next().unwrap_or("/").to_string();

                            let mut content_len = 0usize;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if content_len > 0 {
                                let _ = reader.read_exact(&mut body);
                            }

                            let (status, resp_body) = h(&method, &path, &body);
                            let reason = match status {
                                200 => "OK",
                                400 => "Bad Request",
                                404 => "Not Found",
                                500 => "Internal Server Error",
                                _ => "Status",
                            };
                            let raw = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                                resp_body.len()
                            );
                            let _ = stream.write_all(raw.as_bytes());
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for HttpTestServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// -----------------------------------------------------------------------------
// 1. Level 2 E2E: real 2-commit git repo + hooks + `run --sha` + `down`
// -----------------------------------------------------------------------------

#[test]
fn e2e_level2_git_worktree_hooks_run_sha_and_down() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo_dir = root.join("service-repo");
    let hooks_dir = root.join("hooks");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&hooks_dir).unwrap();

    // Initialize a real git repository with two distinct commits serving different versions.
    git_ok(&repo_dir, &["init", "-q"]);

    let make_server_js = |version_tag: &str| {
        format!(
            r#"
import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';

const port = Number(process.env.API_PORT);
const pidFile = process.env.API_PID_FILE;
const logFile = process.env.API_LOG_FILE;
fs.mkdirSync(path.dirname(pidFile), {{ recursive: true }});
fs.mkdirSync(path.dirname(logFile), {{ recursive: true }});
fs.writeFileSync(pidFile, String(process.pid));

const srv = http.createServer((req, res) => {{
  if (req.url === '/health') {{
    res.writeHead(200, {{ 'content-type': 'application/json' }});
    res.end(JSON.stringify({{ ok: true, version: '{version_tag}' }}));
    return;
  }}
  if (req.url === '/info') {{
    const payload = {{
      version: '{version_tag}',
      slot: process.env.SLOT_NUM,
      flag: process.env.VERIFY_MODE ?? null,
      proxy: process.env.HTTPS_PROXY ?? null,
    }};
    fs.appendFileSync(logFile, JSON.stringify({{ event: 'served_info', version: '{version_tag}' }}) + '\n');
    res.writeHead(200, {{ 'content-type': 'application/json' }});
    res.end(JSON.stringify(payload));
    return;
  }}
  res.writeHead(404);
  res.end('{{}}');
}});
srv.listen(port, '127.0.0.1');
"#
        )
    };

    std::fs::write(repo_dir.join("server.mjs"), make_server_js("v1")).unwrap();
    git_ok(&repo_dir, &["add", "."]);
    git_ok(
        &repo_dir,
        &[
            "-c",
            "user.email=ci@example.test",
            "-c",
            "user.name=ci",
            "commit",
            "-q",
            "-m",
            "v1 server",
        ],
    );
    let sha_v1 = git_ok(&repo_dir, &["rev-parse", "HEAD"]);

    std::fs::write(repo_dir.join("server.mjs"), make_server_js("v2")).unwrap();
    git_ok(&repo_dir, &["add", "."]);
    git_ok(
        &repo_dir,
        &[
            "-c",
            "user.email=ci@example.test",
            "-c",
            "user.name=ci",
            "commit",
            "-q",
            "-m",
            "v2 server",
        ],
    );
    let sha_v2 = git_ok(&repo_dir, &["rev-parse", "HEAD"]);

    // Cross-platform Node lifecycle hooks (prepare, up, down, teardown).
    std::fs::write(
        hooks_dir.join("prepare.mjs"),
        r#"
import fs from 'node:fs';
import path from 'node:path';
const marker = path.join(process.env.ANABASIS_WORKDIR, `prepare-${process.env.ANABASIS_SHA.slice(0, 7)}.log`);
fs.appendFileSync(marker, `prepared ${process.env.ANABASIS_SHA}\n`);
"#,
    )
    .unwrap();

    std::fs::write(
        hooks_dir.join("up.mjs"),
        r#"
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const envFile = process.env.ANABASIS_ENV_FILE;
if (!envFile || !fs.existsSync(envFile)) {
  console.error('missing env_file:', envFile);
  process.exit(1);
}
const child = spawn(process.execPath, [path.join(process.env.ANABASIS_WORKTREE, 'server.mjs')], {
  cwd: process.env.ANABASIS_WORKTREE,
  env: process.env,
  detached: true,
  stdio: 'ignore',
});
child.unref();
const pidFile = process.env.API_PID_FILE;
fs.mkdirSync(path.dirname(pidFile), { recursive: true });
fs.writeFileSync(pidFile, String(child.pid));
"#,
    )
    .unwrap();

    std::fs::write(
        hooks_dir.join("down.mjs"),
        r#"
import fs from 'node:fs';
import path from 'node:path';

const pidFile = process.env.API_PID_FILE;
if (pidFile && fs.existsSync(pidFile)) {
  const pid = Number(fs.readFileSync(pidFile, 'utf8').trim());
  if (Number.isInteger(pid) && pid > 0) {
    try { process.kill(pid, 'SIGTERM'); } catch (_) {}
  }
  try { fs.unlinkSync(pidFile); } catch (_) {}
}
fs.appendFileSync(
  path.join(process.env.ANABASIS_WORKDIR, `down-slot-${process.env.ANABASIS_SLOT}.log`),
  'down\n'
);
"#,
    )
    .unwrap();

    std::fs::write(
        hooks_dir.join("teardown.mjs"),
        r#"
import fs from 'node:fs';
import path from 'node:path';
fs.appendFileSync(
  path.join(process.env.ANABASIS_WORKDIR, `teardown-slot-${process.env.ANABASIS_SLOT}.log`),
  `teardown ${process.env.ANABASIS_SLOT}\n`
);
"#,
    )
    .unwrap();

    // Find deterministic, non-overlapping free base ports whose slot-0 and slot-1 ports
    // (with offset base=20, step=10) are all free and well below 65535.
    let offset_base: u16 = 20;
    let offset_step: u16 = 10;
    let mut api_base_port = 0u16;
    let mut provider_base_port = 0u16;
    for candidate in 22000u16..30000 {
        let p0 = candidate;
        let p1 = candidate + offset_base + offset_step;
        let prov0 = candidate + 5;
        let prov1 = prov0 + offset_base + offset_step;
        if [p0, p1, prov0, prov1]
            .into_iter()
            .all(|p| TcpListener::bind((Ipv4Addr::LOCALHOST, p)).is_ok())
        {
            api_base_port = p0;
            provider_base_port = prov0;
            break;
        }
    }
    assert_ne!(api_base_port, 0, "failed to find free test ports");
    let cfg_path = root.join("anabasis.yaml");
    let hooks_slash = hooks_dir.to_string_lossy().replace('\\', "/");

    std::fs::write(
        &cfg_path,
        format!(
            r#"
version: 2
repo: ./service-repo
workdir: .anabasis
services:
  api:
    port: {api_base_port}
    log_file: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-api.log"
    pid_file: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-api.pid"
    healthcheck:
      path: /health
      status: 200
      timeout_s: 15
      interval_ms: 100
env_guard:
  dead_proxy: http://127.0.0.1:9
  flag_prefix: VERIFY_
providers:
  port_base: {provider_base_port}
  max_per_run: 1
slots:
  default: 2
  max: 2
  port_offset: {{ base: {offset_base}, step: {offset_step} }}
  env:
    SLOT_NUM: "{{{{slot}}}}"
    API_PORT: "{{{{services.api.port}}}}"
    API_PID_FILE: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-api.pid"
    API_LOG_FILE: "{{{{workdir}}}}/slots/slot-{{{{slot}}}}-api.log"
lifecycle:
  prepare: "node \"{hooks_slash}/prepare.mjs\""
  up: "node \"{hooks_slash}/up.mjs\" {{{{services}}}} \"{{{{env_file}}}}\""
  down: "node \"{hooks_slash}/down.mjs\""
  teardown: "node \"{hooks_slash}/teardown.mjs\""
"#
        ),
    )
    .unwrap();

    let write_version_spec = |name: &str, expected_ver: &str| -> PathBuf {
        let p = root.join(name);
        std::fs::write(
            &p,
            format!(
                r#"
id: level2-{expected_ver}
title: Verify commit serves {expected_ver} via Level 2 lifecycle hooks
source: level2-e2e
requires:
  services: [api]
  flags:
    VERIFY_MODE: "isolated"
steps:
  - type: http
    name: fetch service info
    service: api
    method: GET
    path: /info
    expect:
      status: 200
      body:
        - {{ path: version, equals: "{expected_ver}" }}
        - {{ path: flag, equals: "isolated" }}
        - {{ path: proxy, equals: "http://127.0.0.1:9" }}
  - type: log
    name: confirm audit log line
    service: api
    contains: "served_info"
"#
            ),
        )
        .unwrap();
        p
    };

    let spec_v1 = write_version_spec("spec-v1.yaml", "v1");
    let spec_v2 = write_version_spec("spec-v2.yaml", "v2");

    // 1. Run against commit v1 via `--sha`.
    let out1 = root.join("out-v1");
    let (code, _, json1, stderr) = run_cli(
        &cfg_path,
        &[
            "run",
            spec_v1.to_str().unwrap(),
            "--sha",
            &sha_v1,
            "--out",
            out1.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json1}");
    assert_eq!(json1["outcome"], "pass");
    assert!(out1.join("steps.jsonl").exists());

    // Worktree for sha_v1 exists and remains clean; service was stopped by `down`.
    let wt_v1 = root.join(".anabasis/worktrees").join(&sha_v1[..7]);
    assert!(wt_v1.join(".git").exists());
    assert_eq!(
        git_ok(&wt_v1, &["status", "--porcelain", "--untracked-files=all"]),
        ""
    );
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !is_port_open(api_base_port),
        "slot 0 service stayed open after run"
    );

    // 2. Run against commit v2 via `--sha`.
    let out2 = root.join("out-v2");
    let (code, _, json2, stderr) = run_cli(
        &cfg_path,
        &[
            "run",
            spec_v2.to_str().unwrap(),
            "--sha",
            &sha_v2,
            "--out",
            out2.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json2}");
    assert_eq!(json2["outcome"], "pass");

    // 3. Re-running v2 reuses the prepared worktree (prepare hook runs only once per SHA).
    let out2b = root.join("out-v2-again");
    let (code, _, json2b, stderr) = run_cli(
        &cfg_path,
        &[
            "run",
            spec_v2.to_str().unwrap(),
            "--sha",
            &sha_v2,
            "--out",
            out2b.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json2b}");
    let prep_v2 = std::fs::read_to_string(
        root.join(".anabasis")
            .join(format!("prepare-{}.log", &sha_v2[..7])),
    )
    .unwrap();
    assert_eq!(
        prep_v2.lines().count(),
        1,
        "prepare hook should run once per SHA, got:\n{prep_v2}"
    );

    // 4. `anabasis down` tears down both allocated slots and runs `lifecycle.teardown`.
    let (code, stdout, _, stderr) = run_cli(&cfg_path, &["down"]);
    assert_eq!(code, 0, "stderr: {stderr}, stdout: {stdout}");
    assert!(stdout.contains("torn down"), "stdout: {stdout}");
    assert!(root.join(".anabasis/teardown-slot-0.log").exists());
    assert!(root.join(".anabasis/teardown-slot-1.log").exists());
    assert!(!root.join(".anabasis/slots/slot-0.json").exists());
    assert!(!root.join(".anabasis/slots/slot-1.json").exists());
}

// -----------------------------------------------------------------------------
// 2. Formal E2E: `anabasis run` + WalletLedger.tla (conforms, mismatch/invariant,
//    strict vs advisory vs `--no-formal`, concrete failure, and load error)
// -----------------------------------------------------------------------------

#[derive(Clone)]
struct WalletState {
    available_cents: i64,
    status: BTreeMap<String, String>,
    debits: BTreeMap<String, i64>,
}

impl WalletState {
    fn new(initial_cents: i64) -> Self {
        Self {
            available_cents: initial_cents,
            status: BTreeMap::from([("t1".into(), "NONE".into()), ("t2".into(), "NONE".into())]),
            debits: BTreeMap::from([("t1".into(), 0), ("t2".into(), 0)]),
        }
    }
}

fn start_wallet_server(initial_cents: i64, buggy_skip_debit: bool) -> HttpTestServer {
    let state = Arc::new(Mutex::new(WalletState::new(initial_cents)));
    HttpTestServer::start(move |method, path, _body| {
        let mut st = state.lock().unwrap();
        match (method, path) {
            ("GET", "/wallet") => (
                200,
                json!({
                    "availableCents": st.available_cents,
                    "t1Status": st.status["t1"],
                    "t1Debits": st.debits["t1"],
                })
                .to_string(),
            ),
            ("POST", "/tx/t1/open") => {
                // Required = Amount(1) + Fee(1) = 2 units = 200 cents.
                st.available_cents -= 200;
                st.status.insert("t1".into(), "PROCESSING".into());
                *st.debits.entry("t1".into()).or_insert(0) += 1;
                (
                    200,
                    json!({
                        "ok": true,
                        "availableCents": st.available_cents,
                        "status": "PROCESSING",
                        "debits": st.debits["t1"],
                    })
                    .to_string(),
                )
            }
            ("POST", "/tx/t1/approve") => {
                if buggy_skip_debit {
                    // Bug: transitions straight to APPROVED (or corrupts balance) without
                    // following the TLA+ transition / invariant, while returning HTTP 200 OK.
                    st.available_cents = -100;
                    st.status.insert("t1".into(), "PAID".into());
                } else {
                    st.status.insert("t1".into(), "PAID".into());
                }
                (
                    200,
                    json!({
                        "ok": true,
                        "availableCents": st.available_cents,
                        "txStatus": st.status["t1"],
                    })
                    .to_string(),
                )
            }
            _ => (404, json!({ "error": "not found" }).to_string()),
        }
    })
}

fn write_wallet_config(dir: &Path, port: u16) -> PathBuf {
    let formal_dir = fixtures_formal_dir();
    let lib_dir = formal_dir.join("lib");
    let cfg_path = dir.join("anabasis.yaml");
    let lib_str = lib_dir.to_string_lossy().replace('\\', "/");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
version: 2
services:
  wallet: {{ url: "http://127.0.0.1:{port}" }}
formal:
  library_paths: ["{lib_str}"]
  default_hidden: 0
  default_stutter: true
  default_limit: 50000
"#
        ),
    )
    .unwrap();
    cfg_path
}

fn wallet_spec_yaml(tla_path: &Path, mode: &str, include_bad_step: bool) -> String {
    let tla_str = tla_path.to_string_lossy().replace('\\', "/");
    let extra_failing_step = if include_bad_step {
        r#"
  - type: http
    name: concrete failing proof
    role: proof
    service: wallet
    method: GET
    path: /does-not-exist
    expect:
      status: 200
"#
    } else {
        ""
    };
    format!(
        r#"
id: wallet-formal-{mode}
title: Wallet HTTP trace checked against WalletLedger.tla ({mode})
source: WalletLedger.tla
formal:
  spec: "{tla_str}"
  mode: {mode}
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
          "...": 0{extra_failing_step}
"#
    )
}

#[test]
fn e2e_run_formal_conforms_strict_writes_report_and_summary() {
    let srv = start_wallet_server(500, false);
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = write_wallet_config(dir.path(), srv.port);
    let tla_path = fixtures_formal_dir().join("WalletLedger.tla");

    let spec_path = dir.path().join("wallet-ok.yaml");
    std::fs::write(&spec_path, wallet_spec_yaml(&tla_path, "strict", false)).unwrap();

    let out_dir = dir.path().join("out-conforms");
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

    let formal_summary = &json_out["formal"];
    assert_eq!(formal_summary["status"], "conforms");
    assert_eq!(formal_summary["mode"], "strict");
    assert_eq!(formal_summary["matched"], 3);
    assert_eq!(formal_summary["observations"], 3);
    assert_eq!(formal_summary["covered_actions"], 2);
    assert!(
        formal_summary["total_actions"].as_u64().unwrap() >= 5,
        "{formal_summary}"
    );
    let report_path = PathBuf::from(formal_summary["report_path"].as_str().unwrap());
    assert_eq!(report_path, out_dir.join("formal.json"));
    assert!(report_path.exists());

    let formal_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_eq!(formal_json["status"], "conforms");
    let behavior = formal_json["behavior"].as_array().unwrap();
    assert_eq!(
        behavior.len(),
        3,
        "expected Init + OpenAndDebit + Approve: {formal_json}"
    );
    assert_eq!(behavior[1]["action"], "OpenAndDebit");
    assert_eq!(behavior[1]["step_index"], 1);
    assert_eq!(behavior[1]["step_name"], "open and debit t1");
    assert_eq!(behavior[2]["action"], "Approve");
    assert_eq!(behavior[2]["step_index"], 2);
    assert_eq!(behavior[2]["step_name"], "approve t1");
}

#[test]
fn e2e_run_formal_violation_strict_fails_while_no_formal_and_advisory_pass() {
    let dir = tempfile::tempdir().unwrap();
    let tla_path = fixtures_formal_dir().join("WalletLedger.tla");

    // 1. Strict mode: HTTP assertions pass (200 ok:true), but WalletLedger transition/invariant fails -> exit 1!
    let srv_strict = start_wallet_server(500, true);
    let cfg_strict = write_wallet_config(dir.path(), srv_strict.port);
    let spec_strict = dir.path().join("wallet-strict-bug.yaml");
    std::fs::write(&spec_strict, wallet_spec_yaml(&tla_path, "strict", false)).unwrap();

    let out_strict = dir.path().join("out-strict-bug");
    let (code, _, json_strict, stderr) = run_cli(
        &cfg_strict,
        &[
            "run",
            spec_strict.to_str().unwrap(),
            "--out",
            out_strict.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}, out: {json_strict}");
    assert_eq!(json_strict["outcome"], "fail");
    assert!(
        matches!(
            json_strict["formal"]["status"].as_str(),
            Some("mismatch" | "invariant")
        ),
        "expected mismatch/invariant in formal summary: {json_strict}"
    );
    assert_eq!(json_strict["formal"]["mode"], "strict");
    assert!(out_strict.join("formal.json").exists());
    let formal_json: Value =
        serde_json::from_str(&std::fs::read_to_string(out_strict.join("formal.json")).unwrap())
            .unwrap();
    assert_eq!(formal_json["verdict_effect"], "fail");
    assert!(formal_json["diagnostics"].is_object());

    // 2. Same strict spec with `--no-formal` -> Pass (exit 0), no formal.json written.
    let srv_nof = start_wallet_server(500, true);
    let cfg_nof = write_wallet_config(dir.path(), srv_nof.port);
    let out_nof = dir.path().join("out-no-formal");
    let (code, _, json_nof, stderr) = run_cli(
        &cfg_nof,
        &[
            "run",
            spec_strict.to_str().unwrap(),
            "--no-formal",
            "--out",
            out_nof.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_nof}");
    assert_eq!(json_nof["outcome"], "pass");
    assert!(json_nof.get("formal").is_none());
    assert!(!out_nof.join("formal.json").exists());

    // 3. Same violation in `advisory` mode -> Pass (exit 0), formal.json still written!
    let srv_adv = start_wallet_server(500, true);
    let cfg_adv = write_wallet_config(dir.path(), srv_adv.port);
    let spec_adv = dir.path().join("wallet-advisory-bug.yaml");
    std::fs::write(&spec_adv, wallet_spec_yaml(&tla_path, "advisory", false)).unwrap();
    let out_adv = dir.path().join("out-advisory-bug");
    let (code, _, json_adv, stderr) = run_cli(
        &cfg_adv,
        &[
            "run",
            spec_adv.to_str().unwrap(),
            "--out",
            out_adv.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_adv}");
    assert_eq!(json_adv["outcome"], "pass");
    assert_eq!(json_adv["formal"]["mode"], "advisory");
    assert!(matches!(
        json_adv["formal"]["status"].as_str(),
        Some("mismatch" | "invariant")
    ));
    assert!(out_adv.join("formal.json").exists());

    // 4. Concrete step fails after collecting formal observations -> preserves concrete failure
    //    while still writing formal.json for replay!
    let srv_concrete = start_wallet_server(500, false);
    let cfg_concrete = write_wallet_config(dir.path(), srv_concrete.port);
    let spec_concrete = dir.path().join("wallet-concrete-fail.yaml");
    std::fs::write(&spec_concrete, wallet_spec_yaml(&tla_path, "strict", true)).unwrap();
    let out_concrete = dir.path().join("out-concrete-fail");
    let (code, _, json_concrete, stderr) = run_cli(
        &cfg_concrete,
        &[
            "run",
            spec_concrete.to_str().unwrap(),
            "--out",
            out_concrete.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}, out: {json_concrete}");
    assert_eq!(json_concrete["outcome"], "fail");
    assert!(
        json_concrete["summary"]
            .as_str()
            .unwrap()
            .contains("concrete failing proof"),
        "concrete failure must not be masked: {json_concrete}"
    );
    assert_eq!(json_concrete["formal"]["status"], "conforms");
    assert!(out_concrete.join("formal.json").exists());

    // 5. Missing TLA+ spec in strict mode -> Inconclusive (exit 2) + formal.json with status "error".
    let srv_err = start_wallet_server(500, false);
    let cfg_err = write_wallet_config(dir.path(), srv_err.port);
    let spec_missing_tla = dir.path().join("wallet-missing-tla.yaml");
    std::fs::write(
        &spec_missing_tla,
        wallet_spec_yaml(Path::new("NonExistentModel.tla"), "strict", false),
    )
    .unwrap();
    let out_err = dir.path().join("out-missing-tla");
    let (code, _, json_err, stderr) = run_cli(
        &cfg_err,
        &[
            "run",
            spec_missing_tla.to_str().unwrap(),
            "--out",
            out_err.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}, out: {json_err}");
    assert_eq!(json_err["outcome"], "inconclusive");
    assert_eq!(json_err["formal"]["status"], "error");
    assert!(out_err.join("formal.json").exists());
}
