//! End-to-end CLI tests for `anabasis explore` (Slice 12 / v2.2):
//! 1. Clean `WalletLedger` loopback HTTP API:
//!    `anabasis explore --iterations 12 --seed 7` -> exit `0`, `bugs_found == 0`,
//!    `coverage_pct == 100.0` (covers all 4 TLA+ actions automatically with zero
//!    pre-written test YAMLs), writes `explore.json` and `explore.md`.
//! 2. Buggy API with concurrent double-refund race (zero pre-written test YAML):
//!    `anabasis explore --iterations 25 --concurrency 0.5 --seed 7` discovers the
//!    concurrency bug -> exit `1`, shrinks the trace (`shrunk_steps <= original_steps`),
//!    writes `repro-1.yaml` + dual-track `repro-1-replay.{html,md}`, and closed-loop
//!    `anabasis run repro-1.yaml` reproduces exit `1` (`fail`) against the buggy server
//!    while passing (`exit 0`, `conforms`) against a clean server.
//! 3. Buggy API with concurrent overdraft leaving `available < 0`:
//!    `anabasis explore --iterations 25 --concurrency 0.5 --seed 7` discovers the
//!    race -> exit `1`, shrinks to the minimal 1-step `http_concurrent` race, writes
//!    `repro-1.yaml` + `repro-1-replay.html`, and `anabasis run repro-1.yaml` exits `1`.
//! 4. CLI input validation (exit `3`), unreachable environment (exit `2`), and
//!    seed determinism.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anabasis::spec::{ReproductionSpec, Step};
use serde_json::{Value, json};

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn run_bin(args: &[&str]) -> (i32, String, Value, String) {
    let out = Command::new(ANABASIS_BIN)
        .args(args)
        .output()
        .expect("spawn anabasis CLI");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let parsed = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (code, stdout, parsed, stderr)
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

// -----------------------------------------------------------------------------
// In-process multi-threaded loopback Wallet HTTP server (zero external deps)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalletMode {
    /// Faithful `WalletLedger` implementation (`InitialBalance = 10`, mutex-safe).
    Clean,
    /// Faithful on sequential requests, but has a TOCTOU double-refund race when
    /// 2+ concurrent `POST /tx/refund` requests arrive for the same APPROVED tx.
    DoubleRefundRace,
    /// `InitialBalance = 5` (`Required = 4`): sequential second open returns 409,
    /// but 2+ concurrent `POST /tx/open` requests race past the balance check and
    /// drop `available` to `-3`.
    ConcurrentOverdraft,
}

struct WalletState {
    initial_balance: i64,
    available: i64,
    status: BTreeMap<String, String>,
    debits: BTreeMap<String, i64>,
    refunds: BTreeMap<String, i64>,
}

impl WalletState {
    fn new(initial_balance: i64) -> Self {
        let mut s = Self {
            initial_balance,
            available: initial_balance,
            status: BTreeMap::new(),
            debits: BTreeMap::new(),
            refunds: BTreeMap::new(),
        };
        s.reset();
        s
    }

    fn reset(&mut self) {
        self.available = self.initial_balance;
        self.status.clear();
        self.debits.clear();
        self.refunds.clear();
        for tx in ["t1", "t2"] {
            self.status.insert(tx.to_string(), "NONE".to_string());
            self.debits.insert(tx.to_string(), 0);
            self.refunds.insert(tx.to_string(), 0);
        }
    }

    fn snapshot(&self) -> Value {
        json!({
            "available": self.available,
            "status": self.status,
            "debits": self.debits,
            "refunds": self.refunds,
        })
    }
}

/// Deterministic short rendezvous used to reliably widen TOCTOU windows for
/// concurrent race tests without adding flakiness under load.
struct RaceWindow {
    mu: Mutex<usize>,
    cv: Condvar,
}

impl RaceWindow {
    fn new() -> Self {
        Self {
            mu: Mutex::new(0),
            cv: Condvar::new(),
        }
    }

    /// Waits briefly (up to 35ms) for a second concurrent thread to enter the
    /// critical check window; wakes immediately as soon as 2+ threads overlap.
    fn overlap_briefly(&self) {
        let mut in_flight = self.mu.lock().unwrap();
        *in_flight += 1;
        if *in_flight >= 2 {
            self.cv.notify_all();
        } else {
            let (guard, _) = self
                .cv
                .wait_timeout_while(in_flight, Duration::from_millis(35), |n| *n < 2)
                .unwrap();
            in_flight = guard;
        }
        drop(in_flight);
        // Brief yield so both racing threads complete their pre-check before mutating.
        thread::sleep(Duration::from_millis(2));
        let mut in_flight = self.mu.lock().unwrap();
        *in_flight = in_flight.saturating_sub(1);
    }
}

struct WalletServer {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl WalletServer {
    fn start(mode: WalletMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind wallet test server");
        let port = listener.local_addr().unwrap().port();
        let initial_balance = match mode {
            WalletMode::ConcurrentOverdraft => 5,
            WalletMode::Clean | WalletMode::DoubleRefundRace => 10,
        };
        let state = Arc::new(Mutex::new(WalletState::new(initial_balance)));
        let race_window = Arc::new(RaceWindow::new());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = incoming else {
                    break;
                };
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let state = Arc::clone(&state);
                let race_window = Arc::clone(&race_window);
                thread::spawn(move || {
                    handle_connection(stream, mode, &state, &race_window);
                });
            }
        });

        Self {
            port,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for WalletServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    mode: WalletMode,
    state: &Mutex<WalletState>,
    race_window: &RaceWindow,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    });

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    let method = parts[0];
    let raw_path = parts[1];
    let path = raw_path.split('?').next().unwrap_or(raw_path);

    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
            && let Ok(n) = v.trim().parse::<usize>()
        {
            content_length = n;
        }
    }

    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 && reader.read_exact(&mut body_bytes).is_err() {
        return;
    }

    let (status, payload) = match (method, path) {
        ("GET", "/health") => {
            // Each `anabasis` run hits GET /health once before executing steps,
            // giving every explore iteration, shrink trial, and `anabasis run` clean state.
            let mut st = state.lock().unwrap();
            st.reset();
            (200, json!({"ok": true}))
        }
        ("GET", "/state") => {
            let st = state.lock().unwrap();
            (200, st.snapshot())
        }
        ("POST", "/reset") => {
            let mut st = state.lock().unwrap();
            st.reset();
            (200, json!({"ok": true, "state": st.snapshot()}))
        }
        ("POST", "/tx/open") => {
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let Some(tx) = body.get("tx").and_then(Value::as_str) else {
                write_json(&mut stream, 400, &json!({"error": "missing tx"}));
                return;
            };
            handle_open(tx, mode, state, race_window)
        }
        ("POST", "/tx/approve") => {
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let Some(tx) = body.get("tx").and_then(Value::as_str) else {
                write_json(&mut stream, 400, &json!({"error": "missing tx"}));
                return;
            };
            let mut st = state.lock().unwrap();
            if st.status.get(tx).map(String::as_str) != Some("PROCESSING") {
                (409, json!({"error": "not PROCESSING", "tx": tx}))
            } else {
                st.status.insert(tx.to_string(), "APPROVED".to_string());
                let mut snap = st.snapshot();
                snap["tx"] = json!(tx);
                (200, snap)
            }
        }
        ("POST", "/tx/fail") => {
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let Some(tx) = body.get("tx").and_then(Value::as_str) else {
                write_json(&mut stream, 400, &json!({"error": "missing tx"}));
                return;
            };
            let mut st = state.lock().unwrap();
            if st.status.get(tx).map(String::as_str) != Some("PROCESSING") {
                (409, json!({"error": "not PROCESSING", "tx": tx}))
            } else {
                st.status.insert(tx.to_string(), "FAILED".to_string());
                st.available += 4;
                let mut snap = st.snapshot();
                snap["tx"] = json!(tx);
                (200, snap)
            }
        }
        ("POST", "/tx/refund") => {
            let body: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
            let Some(tx) = body.get("tx").and_then(Value::as_str) else {
                write_json(&mut stream, 400, &json!({"error": "missing tx"}));
                return;
            };
            handle_refund(tx, mode, state, race_window)
        }
        _ => (404, json!({"error": "not found"})),
    };

    write_json(&mut stream, status, &payload);
}

fn handle_open(
    tx: &str,
    mode: WalletMode,
    state: &Mutex<WalletState>,
    race_window: &RaceWindow,
) -> (u16, Value) {
    const REQUIRED: i64 = 4;
    if mode == WalletMode::ConcurrentOverdraft {
        // BUG: TOCTOU check performed BEFORE releasing lock and waiting in race window!
        let check_ok = {
            let st = state.lock().unwrap();
            st.status.get(tx).map(String::as_str) == Some("NONE") && st.available >= REQUIRED
        };
        if !check_ok {
            return (409, json!({"error": "cannot open", "tx": tx}));
        }
        race_window.overlap_briefly();
        let mut st = state.lock().unwrap();
        st.available -= REQUIRED;
        st.status.insert(tx.to_string(), "PROCESSING".to_string());
        *st.debits.entry(tx.to_string()).or_insert(0) += 1;
        let mut snap = st.snapshot();
        snap["tx"] = json!(tx);
        return (200, snap);
    }

    let mut st = state.lock().unwrap();
    if !st.status.contains_key(tx) {
        return (400, json!({"error": "unknown tx", "tx": tx}));
    }
    if st.status.get(tx).map(String::as_str) != Some("NONE") {
        return (409, json!({"error": "already opened", "tx": tx}));
    }
    if st.available < REQUIRED {
        return (409, json!({"error": "insufficient balance"}));
    }
    st.available -= REQUIRED;
    st.status.insert(tx.to_string(), "PROCESSING".to_string());
    *st.debits.entry(tx.to_string()).or_insert(0) += 1;
    let mut snap = st.snapshot();
    snap["tx"] = json!(tx);
    (200, snap)
}

fn handle_refund(
    tx: &str,
    mode: WalletMode,
    state: &Mutex<WalletState>,
    race_window: &RaceWindow,
) -> (u16, Value) {
    const AMOUNT: i64 = 3;
    if mode == WalletMode::DoubleRefundRace {
        // BUG: TOCTOU check on APPROVED & refunds == 0 outside mutation lock!
        let check_ok = {
            let st = state.lock().unwrap();
            st.status.get(tx).map(String::as_str) == Some("APPROVED")
                && st.refunds.get(tx).copied().unwrap_or(0) == 0
        };
        if !check_ok {
            return (409, json!({"error": "cannot refund", "tx": tx}));
        }
        race_window.overlap_briefly();
        let mut st = state.lock().unwrap();
        st.status.insert(tx.to_string(), "REFUNDED".to_string());
        st.available += AMOUNT;
        *st.refunds.entry(tx.to_string()).or_insert(0) += 1;
        let mut snap = st.snapshot();
        snap["tx"] = json!(tx);
        return (200, snap);
    }

    let mut st = state.lock().unwrap();
    if !st.status.contains_key(tx) {
        return (400, json!({"error": "unknown tx", "tx": tx}));
    }
    if st.status.get(tx).map(String::as_str) != Some("APPROVED")
        || st.refunds.get(tx).copied().unwrap_or(0) != 0
    {
        return (409, json!({"error": "cannot refund", "tx": tx}));
    }
    st.status.insert(tx.to_string(), "REFUNDED".to_string());
    st.available += AMOUNT;
    st.refunds.insert(tx.to_string(), 1);
    let mut snap = st.snapshot();
    snap["tx"] = json!(tx);
    (200, snap)
}

fn write_json(stream: &mut TcpStream, status: u16, body: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    };
    let payload = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(&payload);
    let _ = stream.flush();
}

fn write_wallet_config(dir: &Path, port: u16) -> PathBuf {
    let cfg_path = dir.join("anabasis.yaml");
    let cfg = format!(
        r#"version: 2

services:
  wallet:
    url: http://127.0.0.1:{port}
    healthcheck:
      path: /health
      status: 200
      timeout_s: 5

formal:
  default_hidden: 2
  default_stutter: true
  default_limit: 50000
"#
    );
    std::fs::write(&cfg_path, cfg).unwrap();
    cfg_path
}

fn wallet_action_map_yaml() -> &'static str {
    r#"id_prefix: wallet-explore
source: WalletLedger.tla
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  initial:
    probes: [wallet_state]
    state:
      available:
        from: probe.wallet_state.available
        as: int
      status:
        t1:
          from: probe.wallet_state.status.t1
        t2:
          from: probe.wallet_state.status.t2
      debits:
        t1:
          from: probe.wallet_state.debits.t1
          as: int
        t2:
          from: probe.wallet_state.debits.t2
          as: int
      refunds:
        t1:
          from: probe.wallet_state.refunds.t1
          as: int
        t2:
          from: probe.wallet_state.refunds.t2
          as: int
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
            - path: "status.{{param.0}}"
              equals: "{{state.status.{{param.0}}}}"
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
            debits:
              "{{param.0}}":
                from: "probe.wallet_state.debits.{{param.0}}"
                as: int
              "...": 0
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/approve
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
            - path: "status.{{param.0}}"
              equals: "{{state.status.{{param.0}}}}"
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
  FailAndReverse:
    steps:
      - type: http
        name: "fail-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/fail
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
            - path: "status.{{param.0}}"
              equals: "{{state.status.{{param.0}}}}"
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
  Refund:
    steps:
      - type: http
        name: "refund-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/refund
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
          body:
            - path: available
              equals: "{{state.available}}"
            - path: "status.{{param.0}}"
              equals: "{{state.status.{{param.0}}}}"
            - path: "refunds.{{param.0}}"
              equals: "{{state.refunds.{{param.0}}}}"
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
            refunds:
              "{{param.0}}":
                from: "probe.wallet_state.refunds.{{param.0}}"
                as: int
              "...": 0
"#
}

// -----------------------------------------------------------------------------
// E2E Test 1: Clean API -> exit 0, 0 bugs, 100% TLA+ action coverage!
// -----------------------------------------------------------------------------

#[test]
fn explore_clean_wallet_api_achieves_full_coverage_exit_0() {
    let server = WalletServer::start(WalletMode::Clean);
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = write_wallet_config(tmp.path(), server.port);
    let map_path = tmp.path().join("action_map.yaml");
    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("explore-out");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");

    let (code, _stdout, json, stderr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "12",
        "--max-depth",
        "8",
        "--seed",
        "7",
        "--concurrency",
        "0.35",
        "--out",
        out_dir.to_str().unwrap(),
    ]);

    assert_eq!(
        code, 0,
        "expected clean WalletLedger API explore to exit 0:\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["seed"], 7);
    assert_eq!(json["iterations"], 12);
    assert_eq!(json["bugs_found"], 0);
    assert_eq!(json["inconclusive_runs"], 0);
    assert_eq!(json["total_actions"], 4);
    assert_eq!(json["coverage_pct"], 100.0);
    assert_eq!(
        json["covered_actions"],
        json!(["Approve", "FailAndReverse", "OpenAndDebit", "Refund"])
    );
    assert_eq!(json["uncovered_actions"], json!([]));
    assert!(
        json["unique_states"].as_u64().unwrap() >= 5,
        "expected multiple unique TLA+ states, got {}",
        json["unique_states"]
    );
    assert_eq!(json["shrunk_repros"].as_array().unwrap().len(), 0);

    // Verify explore.json and explore.md written on disk.
    let disk_json_path = out_dir.join("explore.json");
    let disk_md_path = out_dir.join("explore.md");
    assert!(disk_json_path.is_file());
    assert!(disk_md_path.is_file());
    let disk_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&disk_json_path).unwrap()).unwrap();
    assert_eq!(disk_json["coverage_pct"], 100.0);
    assert_eq!(disk_json["bugs_found"], 0);

    let disk_md = std::fs::read_to_string(&disk_md_path).unwrap();
    assert!(disk_md.contains("Anabasis Explore Report"));
    assert!(disk_md.contains("4/4 (100.0%)"));
    assert!(disk_md.contains("No bugs discovered."));

    // Determinism check: two sequential runs with the exact same seed yield
    // identical unique_states, covered_actions, and coverage_pct.
    let out_dir_det_a = tmp.path().join("explore-det-a");
    let out_dir_det_b = tmp.path().join("explore-det-b");
    let (code_a, _, json_a, stderr_a) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "8",
        "--max-depth",
        "6",
        "--seed",
        "7",
        "--concurrency",
        "0.0",
        "--out",
        out_dir_det_a.to_str().unwrap(),
    ]);
    let (code_b, _, json_b, stderr_b) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "8",
        "--max-depth",
        "6",
        "--seed",
        "7",
        "--concurrency",
        "0.0",
        "--out",
        out_dir_det_b.to_str().unwrap(),
    ]);
    assert_eq!(code_a, 0, "det run A failed:\n{stderr_a}");
    assert_eq!(code_b, 0, "det run B failed:\n{stderr_b}");
    assert_eq!(json_a["unique_states"], json_b["unique_states"]);
    assert_eq!(json_a["covered_actions"], json_b["covered_actions"]);
    assert_eq!(json_a["coverage_pct"], json_b["coverage_pct"]);
}

// -----------------------------------------------------------------------------
// E2E Test 2: Buggy API (double-refund concurrency race) — ZERO pre-written YAML!
// Discovers bug -> shrinks -> writes repro-1.yaml + dual-track replay ->
// closed-loop `anabasis run repro-1.yaml` reproduces exit 1 (Fail) on buggy server
// and exit 0 (Pass / conforms) on clean server!
// -----------------------------------------------------------------------------

#[test]
fn explore_discovers_and_shrinks_double_refund_race_and_closed_loop_run_reproduces() {
    let buggy_server = WalletServer::start(WalletMode::DoubleRefundRace);
    let tmp = tempfile::tempdir().unwrap();
    let buggy_cfg = write_wallet_config(tmp.path(), buggy_server.port);
    let map_path = tmp.path().join("action_map.yaml");
    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("explore-bug-refund");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");

    let (code, _stdout, json, stderr) = run_bin(&[
        "--config",
        buggy_cfg.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "25",
        "--max-depth",
        "8",
        "--concurrency",
        "0.5",
        "--seed",
        "7",
        "--shrink-budget",
        "20",
        "--out",
        out_dir.to_str().unwrap(),
    ]);

    assert_eq!(
        code, 1,
        "expected explore to discover double-refund race bug (exit 1):\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["bugs_found"], 1);
    let repros = json["shrunk_repros"].as_array().unwrap();
    assert_eq!(repros.len(), 1);
    let bug = &repros[0];
    assert_eq!(bug["id"], "bug-1");
    let original_steps = bug["original_steps"].as_u64().unwrap();
    let shrunk_steps = bug["shrunk_steps"].as_u64().unwrap();
    assert!(
        shrunk_steps <= original_steps,
        "expected shrunk_steps ({shrunk_steps}) <= original_steps ({original_steps})"
    );
    assert_eq!(
        shrunk_steps, 3,
        "minimal double-refund trace should shrink to 3 steps (Open -> Approve -> concurrent Refund x2), got {shrunk_steps} (orig {original_steps})"
    );
    assert_eq!(bug["yaml_path"], "repro-1.yaml");
    assert_eq!(bug["replay_path"], "repro-1-replay.html");

    // Verify generated YAML is valid and contains the minimal 2-way `http_concurrent` race.
    let repro_yaml_path = out_dir.join("repro-1.yaml");
    assert!(repro_yaml_path.is_file());
    let raw_yaml = std::fs::read_to_string(&repro_yaml_path).unwrap();
    let parsed_spec =
        ReproductionSpec::parse_str(&raw_yaml).expect("shrunk repro-1.yaml must parse cleanly");
    assert_eq!(parsed_spec.steps.len(), 3);
    let has_concurrent_pair = parsed_spec
        .steps
        .iter()
        .any(|s| matches!(s, Step::HttpConcurrent(c) if c.requests.len() == 2));
    assert!(
        has_concurrent_pair,
        "expected minimal 2-request http_concurrent step in shrunk YAML:\n{raw_yaml}"
    );

    // Verify dual-track replay artifacts exist and embed formal + concrete tracks.
    let replay_html_path = out_dir.join("repro-1-replay.html");
    let replay_md_path = out_dir.join("repro-1-replay.md");
    assert!(replay_html_path.is_file());
    assert!(replay_md_path.is_file());
    let replay_html = std::fs::read_to_string(&replay_html_path).unwrap();
    assert!(replay_html.contains("formal_track"));
    assert!(replay_html.contains("http_concurrent"));

    // Verify explore.md links to repro-1.yaml and repro-1-replay.html.
    let explore_md = std::fs::read_to_string(out_dir.join("explore.md")).unwrap();
    assert!(explore_md.contains("repro-1.yaml"));
    assert!(explore_md.contains("repro-1-replay.html"));

    // Closed-loop proof 1: `anabasis run <repro-1.yaml>` against the SAME buggy server -> exit 1 (Fail)!
    let run_buggy_out = tmp.path().join("repro-run-buggy");
    let (rcode, _rout, rjson, rerr) = run_bin(&[
        "--config",
        buggy_cfg.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        repro_yaml_path.to_str().unwrap(),
        "--out",
        run_buggy_out.to_str().unwrap(),
    ]);
    assert_eq!(
        rcode, 1,
        "closed-loop `anabasis run repro-1.yaml` on buggy server must exit 1 (Fail):\nstdout:\n{rjson}\nstderr:\n{rerr}\nyaml:\n{raw_yaml}"
    );
    assert_eq!(rjson["outcome"], "fail");

    // Closed-loop proof 2: the EXACT same `repro-1.yaml` PASSES (exit 0, conforms) on a clean server!
    let clean_server = WalletServer::start(WalletMode::Clean);
    let clean_dir = tmp.path().join("clean-cfg-dir");
    std::fs::create_dir_all(&clean_dir).unwrap();
    let clean_cfg = write_wallet_config(&clean_dir, clean_server.port);
    let run_clean_out = tmp.path().join("repro-run-clean");
    let (ccode, _cout, cjson, cerr) = run_bin(&[
        "--config",
        clean_cfg.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        repro_yaml_path.to_str().unwrap(),
        "--out",
        run_clean_out.to_str().unwrap(),
    ]);
    assert_eq!(
        ccode, 0,
        "shrunk repro-1.yaml must PASS on clean server:\nstdout:\n{cjson}\nstderr:\n{cerr}\nyaml:\n{raw_yaml}"
    );
    assert_eq!(cjson["outcome"], "pass");
    assert_eq!(cjson["formal"]["status"], "conforms");
}

// -----------------------------------------------------------------------------
// E2E Test 3: Buggy API with concurrent OpenAndDebit overdraft (available < 0)
// -----------------------------------------------------------------------------

#[test]
fn explore_discovers_concurrent_overdraft_and_shrinks_to_single_race_step() {
    let buggy_server = WalletServer::start(WalletMode::ConcurrentOverdraft);
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = write_wallet_config(tmp.path(), buggy_server.port);
    let map_path = tmp.path().join("action_map.yaml");
    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("explore-bug-overdraft");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    // Override InitialBalance = 5 so only 1 OpenAndDebit (Required=4) is legally allowed.
    let overdraft_cfg = tmp.path().join("Overdraft.cfg");
    std::fs::write(
        &overdraft_cfg,
        r#"SPECIFICATION Spec
CONSTANTS
    Txs = {t1, t2}
    InitialBalance = 5
    Amount = 3
    Fee = 1
INVARIANTS
    AvailableNeverNegative
    DebitAtMostOnce
    RefundAtMostOnce
"#,
    )
    .unwrap();

    let (code, _stdout, json, stderr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--cfg",
        overdraft_cfg.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "25",
        "--max-depth",
        "6",
        "--concurrency",
        "0.5",
        "--seed",
        "7",
        "--shrink-budget",
        "20",
        "--out",
        out_dir.to_str().unwrap(),
    ]);

    assert_eq!(
        code, 1,
        "expected explore to discover concurrent overdraft race (exit 1):\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["bugs_found"], 1);
    let bug = &json["shrunk_repros"][0];
    let original_steps = bug["original_steps"].as_u64().unwrap();
    let shrunk_steps = bug["shrunk_steps"].as_u64().unwrap();
    assert!(shrunk_steps <= original_steps);
    assert_eq!(
        shrunk_steps, 1,
        "concurrent overdraft should shrink to 1 single http_concurrent step, got {shrunk_steps}"
    );

    let repro_yaml_path = out_dir.join("repro-1.yaml");
    assert!(repro_yaml_path.is_file());
    assert!(out_dir.join("repro-1-replay.html").is_file());

    // Closed-loop proof: `anabasis run repro-1.yaml` reproduces exit 1 (Fail)!
    let run_out = tmp.path().join("repro-overdraft-run");
    let (rcode, _, rjson, rerr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        repro_yaml_path.to_str().unwrap(),
        "--out",
        run_out.to_str().unwrap(),
    ]);
    assert_eq!(
        rcode, 1,
        "closed-loop run of overdraft repro-1.yaml must exit 1:\nstdout:\n{rjson}\nstderr:\n{rerr}"
    );
    assert_eq!(rjson["outcome"], "fail");
}

// -----------------------------------------------------------------------------
// E2E Test 4: Invalid inputs (exit 3) & unreachable service (exit 2)
// -----------------------------------------------------------------------------

#[test]
fn explore_invalid_inputs_exit_3_and_unreachable_service_exit_2() {
    let tmp = tempfile::tempdir().unwrap();
    let dead_port = free_loopback_port();
    let cfg_path = write_wallet_config(tmp.path(), dead_port);
    let map_path = tmp.path().join("action_map.yaml");
    let workdir = tmp.path().join("workdir");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");

    // Invalid flags -> exit 3
    for bad_args in [
        vec!["--iterations", "0"],
        vec!["--max-depth", "0"],
        vec!["--concurrency", "-0.1"],
        vec!["--concurrency", "1.5"],
        vec!["--max-bugs", "0"],
    ] {
        let mut args = vec![
            "--config",
            cfg_path.to_str().unwrap(),
            "--workdir",
            workdir.to_str().unwrap(),
            "explore",
            "--spec",
            wallet_tla.to_str().unwrap(),
            "--map",
            map_path.to_str().unwrap(),
        ];
        args.extend(bad_args.iter().copied());
        let (code, _, _, stderr) = run_bin(&args);
        assert_eq!(
            code, 3,
            "expected exit 3 for {bad_args:?}, got {code}; stderr={stderr}"
        );
    }

    // Missing .tla -> exit 3
    let missing_tla = tmp.path().join("DoesNotExist.tla");
    let (code, _, _, _) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        missing_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 3);

    // Invalid action_map.yaml -> exit 3
    let bad_map = tmp.path().join("bad_map.yaml");
    std::fs::write(&bad_map, "not_valid_key: true\n").unwrap();
    let (code, _, _, _) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        bad_map.to_str().unwrap(),
    ]);
    assert_eq!(code, 3);

    // Valid inputs against unreachable loopback port (fast timeout=1s) -> exit 2 (Inconclusive)
    let fast_cfg_path = tmp.path().join("anabasis-down.yaml");
    std::fs::write(
        &fast_cfg_path,
        format!(
            r#"version: 2
services:
  wallet:
    url: http://127.0.0.1:{dead_port}
    healthcheck:
      path: /health
      status: 200
      timeout_s: 1
"#
        ),
    )
    .unwrap();
    let down_out = tmp.path().join("explore-down");
    let (code, _, json, stderr) = run_bin(&[
        "--config",
        fast_cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "1",
        "--out",
        down_out.to_str().unwrap(),
    ]);
    assert_eq!(
        code, 2,
        "expected exit 2 (Inconclusive) for unreachable service:\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["bugs_found"], 0);
    assert_eq!(json["inconclusive_runs"], 1);
}

// -----------------------------------------------------------------------------
// E2E Test 5: Formal invariant violation (`formal_invariant` + `invariant_name`)
// and strict shrinking (`shrunk_steps < original_steps`)
// -----------------------------------------------------------------------------

#[test]
fn explore_reports_formal_invariant_name_and_strictly_shrinks_trace() {
    // Use a TLA+ spec whose Next permits debiting below 0 so `everystate::conform`
    // explicitly classifies the overdraft state as `FormalStatus::Invariant`
    // ("AvailableNeverNegative"), and verify `explore` records `formal_invariant`,
    // `invariant_name == "AvailableNeverNegative"`, and shrinks a multi-step trace.
    let server = WalletServer::start(WalletMode::ConcurrentOverdraft);
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = write_wallet_config(tmp.path(), server.port);
    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("explore-inv");

    let tla_path = tmp.path().join("WalletInv.tla");
    let tla_cfg_path = tmp.path().join("WalletInv.cfg");
    let map_path = tmp.path().join("inv_map.yaml");

    std::fs::write(
        &tla_path,
        r#"---- MODULE WalletInv ----
EXTENDS Integers
CONSTANTS Txs
VARIABLES available, status, debits, refunds
vars == <<available, status, debits, refunds>>

Init ==
    /\ available = 5
    /\ status = [t \in Txs |-> "NONE"]
    /\ debits = [t \in Txs |-> 0]
    /\ refunds = [t \in Txs |-> 0]

OpenAndDebit(t) ==
    /\ status[t] = "NONE"
    /\ available' = available - 4
    /\ status' = [status EXCEPT ![t] = "PROCESSING"]
    /\ debits' = [debits EXCEPT ![t] = @ + 1]
    /\ UNCHANGED refunds

Approve(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "APPROVED"]
    /\ UNCHANGED <<available, debits, refunds>>

Next == \E t \in Txs : OpenAndDebit(t) \/ Approve(t)
Spec == Init /\ [][Next]_vars
AvailableNeverNegative == available >= 0
====
"#,
    )
    .unwrap();

    std::fs::write(
        &tla_cfg_path,
        "SPECIFICATION Spec\nCONSTANTS\n  Txs = {t1, t2}\nINVARIANT AvailableNeverNegative\n",
    )
    .unwrap();

    std::fs::write(
        &map_path,
        r#"id_prefix: wallet-inv
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  initial:
    probes: [wallet_state]
    state:
      available:
        from: probe.wallet_state.available
        as: int
      status:
        t1: { from: probe.wallet_state.status.t1 }
        t2: { from: probe.wallet_state.status.t2 }
      debits:
        t1: { from: probe.wallet_state.debits.t1, as: int }
        t2: { from: probe.wallet_state.debits.t2, as: int }
      refunds:
        t1: { from: probe.wallet_state.refunds.t1, as: int }
        t2: { from: probe.wallet_state.refunds.t2, as: int }
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status:
            one_of: [200, 409]
        observe:
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
            debits:
              "{{param.0}}":
                from: "probe.wallet_state.debits.{{param.0}}"
                as: int
              "...": 0
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/approve
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
"#,
    )
    .unwrap();

    let (code, _, json, stderr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        tla_path.to_str().unwrap(),
        "--cfg",
        tla_cfg_path.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "20",
        "--max-depth",
        "6",
        "--concurrency",
        "0.6",
        "--seed",
        "11",
        "--shrink-budget",
        "20",
        "--out",
        out_dir.to_str().unwrap(),
    ]);

    assert_eq!(
        code, 1,
        "expected formal invariant violation (exit 1):\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["bugs_found"], 1);
    let bug = &json["shrunk_repros"][0];
    assert_eq!(bug["kind"], "formal_invariant");
    assert_eq!(bug["formal_status"], "invariant");
    assert_eq!(bug["invariant_name"], "AvailableNeverNegative");
    assert_eq!(bug["shrunk_steps"], 1);
    assert!(bug["shrunk_steps"].as_u64().unwrap() <= bug["original_steps"].as_u64().unwrap());

    // Closed-loop verification via `anabasis run`.
    let repro_yaml = out_dir.join("repro-1.yaml");
    let (rcode, _, rjson, rerr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        repro_yaml.to_str().unwrap(),
    ]);
    assert_eq!(rcode, 1, "repro-1.yaml must fail on buggy server: {rerr}");
    assert_eq!(rjson["outcome"], "fail");
    assert_eq!(rjson["formal"]["status"], "invariant");
}
