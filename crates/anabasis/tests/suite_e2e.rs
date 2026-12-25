//! End-to-end CLI integration tests for Slice 6B (`anabasis run <DIR>`):
//! 1. Level 1 suite with 3 specs (`Pass`, persistent `Fail`, `Flaky`) + `forged_ip: true`
//!    against a real loopback HTTP server -> exit `1`, `suite.json` + `suite.md`,
//!    `replays/<fail>.{html,md}` & `replays/<flaky>.{html,md}` copied, `Pass` has no replay,
//!    and `failed_step` populated.
//! 2. Suite linked to `WalletLedger.tla` covering a subset of actions (`OpenAndDebit`,
//!    `Approve`, `Cancel`) -> `suite.json` & `suite.md` include `formal_coverage` with
//!    `covered_actions`, `uncovered_actions`, `coverage_pct`, and minimal witnesses
//!    (`Init -> ... -> UncoveredAction`), plus formal-violation `failed_step` and `--no-formal`.
//! 3. Level 2 parallel suite (`--parallel 2 --slots 2 --sha <commit>`) executing 2 concurrent
//!    specs on distinct slots against a real temporary git repo + Node hooks -> exit `0`,
//!    proving both slots ran concurrently.
//! 4. Time budget (`--budget-min 0`) marking unstarted specs as `NotRun` -> exit `2`,
//!    plus pre-validation refusal (exit `3`) before making any HTTP call.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

fn fixtures_formal_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("formal")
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

// -----------------------------------------------------------------------------
// Minimal loopback HTTP test server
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
// 1. Level 1 E2E: Pass + persistent Fail + Flaky + forged_ip + replays + failed_step
// -----------------------------------------------------------------------------

#[test]
fn e2e_suite_level1_pass_fail_flaky_replays_and_failed_step() {
    let flaky_hits = Arc::new(AtomicUsize::new(0));
    let flaky_hits_srv = flaky_hits.clone();

    let server = HttpTestServer::start(move |_method, path, _body| match path {
        "/pass" => (200, json!({"ok": true}).to_string()),
        "/fail" => (500, json!({"error": "persistent_bug"}).to_string()),
        "/flaky" => {
            let n = flaky_hits_srv.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                (500, json!({"error": "transient_once"}).to_string())
            } else {
                (200, json!({"ok": true}).to_string())
            }
        }
        _ => (404, json!({"error": "not_found"}).to_string()),
    });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version: 2
workdir: .anabasis
services:
  api:
    url: "http://127.0.0.1:{}"
"#,
            server.port
        ),
    )
    .unwrap();

    let specs_dir = root.join("specs");
    std::fs::create_dir_all(&specs_dir).unwrap();

    // 01-pass.yaml (also exercises forge_origin_ip: true)
    std::fs::write(
        specs_dir.join("01-pass.yaml"),
        r#"id: alpha-pass
title: Always passing spec with forged IP
source: suite-e2e
requires:
  forge_origin_ip: true
steps:
  - type: http
    name: check pass endpoint
    service: api
    method: GET
    path: /pass
    headers:
      x-forwarded-for: "192.0.2.10"
    expect:
      status: 200
      body:
        - { path: ok, equals: true }
"#,
    )
    .unwrap();

    // 02-fail.yaml (persistent failure)
    std::fs::write(
        specs_dir.join("02-fail.yaml"),
        r#"id: beta-fail
title: Always failing spec
source: suite-e2e
steps:
  - type: http
    name: verify healthy response
    service: api
    method: GET
    path: /fail
    expect:
      status: 200
"#,
    )
    .unwrap();

    // 03-flaky.yaml (fails 1st attempt, passes 2nd attempt)
    std::fs::write(
        specs_dir.join("03-flaky.yaml"),
        r#"id: gamma-flaky
title: Fails first attempt then passes retry
source: suite-e2e
steps:
  - type: http
    name: flaky endpoint call
    service: api
    method: GET
    path: /flaky
    expect:
      status: 200
"#,
    )
    .unwrap();

    let out_dir = root.join("suite-out");
    let (code, stdout, parsed, stderr) = run_cli(
        &cfg_path,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
        ],
    );

    assert_eq!(
        code, 1,
        "expected exit 1\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(parsed["total"], 3);
    assert_eq!(parsed["passed"], 1);
    assert_eq!(parsed["failed"], 1);
    assert_eq!(parsed["flaky"], 1);
    assert_eq!(parsed["inconclusive"], 0);
    assert_eq!(parsed["not_run"], 0);
    assert_eq!(parsed["forged_ip_specs"], json!(["alpha-pass"]));

    let items = parsed["items"].as_array().expect("items array");
    assert_eq!(items.len(), 3);

    // alpha-pass: Pass, 1 attempt, forged_ip: true, no replay, no failed_step
    assert_eq!(items[0]["id"], "alpha-pass");
    assert_eq!(items[0]["status"], "Pass");
    assert_eq!(items[0]["attempts"], 1);
    assert_eq!(items[0]["forged_ip"], true);
    assert!(items[0].get("replay").is_none());
    assert!(items[0].get("failed_step").is_none());
    assert!(!out_dir.join("replays/alpha-pass.html").exists());
    assert!(!out_dir.join("replays/alpha-pass.md").exists());

    // beta-fail: Fail, 2 attempts, replay copied, failed_step populated
    assert_eq!(items[1]["id"], "beta-fail");
    assert_eq!(items[1]["status"], "Fail");
    assert_eq!(items[1]["attempts"], 2);
    assert_eq!(items[1]["forged_ip"], false);
    assert_eq!(items[1]["replay"], "replays/beta-fail.html");
    assert_eq!(items[1]["failed_step"]["source"], "step");
    assert_eq!(items[1]["failed_step"]["index"], 1);
    assert_eq!(items[1]["failed_step"]["name"], "verify healthy response");
    assert_eq!(items[1]["failed_step"]["kind"], "http");
    assert!(
        items[1]["failed_step"]["reason"]
            .as_str()
            .unwrap()
            .contains("500")
    );
    assert!(out_dir.join("replays/beta-fail.html").is_file());
    assert!(out_dir.join("replays/beta-fail.md").is_file());

    // gamma-flaky: Flaky, 2 attempts, replay from failing attempt 1 copied, failed_step populated
    assert_eq!(items[2]["id"], "gamma-flaky");
    assert_eq!(items[2]["status"], "Flaky");
    assert_eq!(items[2]["attempts"], 2);
    assert_eq!(items[2]["replay"], "replays/gamma-flaky.html");
    assert_eq!(items[2]["failed_step"]["source"], "step");
    assert_eq!(items[2]["failed_step"]["index"], 1);
    assert_eq!(items[2]["failed_step"]["name"], "flaky endpoint call");
    assert!(out_dir.join("replays/gamma-flaky.html").is_file());
    assert!(out_dir.join("replays/gamma-flaky.md").is_file());

    // suite.json and suite.md exist on disk and match contract
    let json_on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(out_dir.join("suite.json")).unwrap())
            .unwrap();
    assert_eq!(json_on_disk["failed"], 1);
    assert_eq!(json_on_disk["flaky"], 1);

    let md_on_disk = std::fs::read_to_string(out_dir.join("suite.md")).unwrap();
    assert!(md_on_disk.contains("1 / 3 passed"), "{md_on_disk}");
    assert!(
        md_on_disk.contains("replays/beta-fail.html"),
        "{md_on_disk}"
    );
    assert!(
        md_on_disk.contains("replays/gamma-flaky.html"),
        "{md_on_disk}"
    );
    assert!(md_on_disk.contains("Origin IP forged"), "{md_on_disk}");
    assert_eq!(stderr, md_on_disk);
}

// -----------------------------------------------------------------------------
// 2. Formal TLA+ Coverage + Minimal Witnesses (`WalletLedger.tla`)
// -----------------------------------------------------------------------------

#[test]
fn e2e_suite_formal_coverage_computes_actions_and_minimal_witnesses() {
    #[derive(Default)]
    struct WalletState {
        available_cents: i64,
        status: BTreeMap<String, String>,
        debits: BTreeMap<String, i64>,
    }

    let state = Arc::new(Mutex::new(WalletState {
        available_cents: 500,
        status: BTreeMap::from([("t1".into(), "NONE".into()), ("t2".into(), "NONE".into())]),
        debits: BTreeMap::from([("t1".into(), 0), ("t2".into(), 0)]),
    }));
    let srv_state = state.clone();

    let server = HttpTestServer::start(move |method, path, _body| {
        let mut st = srv_state.lock().unwrap();
        match (method, path) {
            ("POST", "/reset") => {
                st.available_cents = 500;
                st.status.insert("t1".into(), "NONE".into());
                st.status.insert("t2".into(), "NONE".into());
                st.debits.insert("t1".into(), 0);
                st.debits.insert("t2".into(), 0);
                (200, json!({"ok": true}).to_string())
            }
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
                st.available_cents -= 200; // Amount(1) + Fee(1) = 2 units = 200 cents
                st.status.insert("t1".into(), "PROCESSING".into());
                *st.debits.entry("t1".into()).or_insert(0) += 1;
                (
                    200,
                    json!({
                        "ok": true,
                        "availableCents": st.available_cents,
                        "status": st.status["t1"],
                        "debits": st.debits["t1"],
                    })
                    .to_string(),
                )
            }
            ("POST", "/tx/t1/approve") => {
                st.status.insert("t1".into(), "APPROVED".into());
                (
                    200,
                    json!({
                        "ok": true,
                        "availableCents": st.available_cents,
                        "status": st.status["t1"],
                        "debits": st.debits["t1"],
                    })
                    .to_string(),
                )
            }
            ("POST", "/tx/t1/cancel") => {
                st.status.insert("t1".into(), "CANCELLED".into());
                (
                    200,
                    json!({
                        "ok": true,
                        "availableCents": st.available_cents,
                        "status": st.status["t1"],
                        "debits": st.debits["t1"],
                    })
                    .to_string(),
                )
            }
            _ => (404, json!({"error": "not_found"}).to_string()),
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let formal_dir = fixtures_formal_dir();
    let tla_path = formal_dir.join("WalletLedger.tla");
    let lib_dir = formal_dir.join("lib");

    let tla_str = tla_path.to_string_lossy().replace('\\', "/");
    let lib_str = lib_dir.to_string_lossy().replace('\\', "/");

    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version: 2
workdir: .anabasis
services:
  wallet:
    url: "http://127.0.0.1:{}"
formal:
  library_paths: ["{lib_str}"]
  default_hidden: 0
  default_stutter: true
  default_limit: 50000
"#,
            server.port
        ),
    )
    .unwrap();

    let specs_dir = root.join("specs");
    std::fs::create_dir_all(&specs_dir).unwrap();

    // Spec 1 covers OpenAndDebit + Approve (leaves Cancel, FailAndReverse, Refund, DeadAction)
    std::fs::write(
        specs_dir.join("01-approve.yaml"),
        format!(
            r#"id: wallet-approve
title: Open and approve t1 against WalletLedger.tla
source: WalletLedger.tla
formal:
  spec: "{tla_str}"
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
          t1: {{ from: step.status }}
          "...": 0
        debits:
          t1: {{ from: step.debits, as: int }}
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
          t1: {{ from: step.status }}
          "...": 0
  - type: http
    name: reset wallet after spec
    role: setup
    service: wallet
    method: POST
    path: /reset
    expect:
      status: 200
"#
        ),
    )
    .unwrap();

    // Spec 2 covers Cancel (so across the suite 3 of 6 actions are covered, 3 uncovered)
    std::fs::write(
        specs_dir.join("02-cancel.yaml"),
        format!(
            r#"id: wallet-cancel
title: Cancel t1 from initial state against WalletLedger.tla
source: WalletLedger.tla
formal:
  spec: "{tla_str}"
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
steps:
  - type: http
    name: cancel t1
    service: wallet
    method: POST
    path: /tx/t1/cancel
    expect:
      status: 200
      body:
        - {{ path: ok, equals: true }}
    observe:
      action: Cancel
      params: ["t1"]
      state:
        available:
          from: step.availableCents
          as: int
          divide_by: 100
        status:
          t1: {{ from: step.status }}
          "...": 0
  - type: http
    name: reset wallet after cancel
    role: setup
    service: wallet
    method: POST
    path: /reset
    expect:
      status: 200
"#
        ),
    )
    .unwrap();

    let out_dir = root.join("formal-suite-out");
    let (code, stdout, parsed, stderr) = run_cli(
        &cfg_path,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
        ],
    );

    assert_eq!(
        code, 0,
        "expected exit 0\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(parsed["passed"], 2);

    let cov_arr = parsed["formal_coverage"]
        .as_array()
        .expect("formal_coverage array");
    assert_eq!(
        cov_arr.len(),
        1,
        "both specs should group into 1 WalletLedger model: {parsed}"
    );
    let cov = &cov_arr[0];
    assert_eq!(cov["total_actions"], 6);
    assert!((cov["coverage_pct"].as_f64().unwrap() - 50.0).abs() < 0.01);

    let covered_names: Vec<&str> = cov["covered_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert_eq!(covered_names, vec!["Approve", "Cancel", "OpenAndDebit"]);

    let uncovered = cov["uncovered_actions"].as_array().unwrap();
    let uncovered_names: Vec<&str> = uncovered
        .iter()
        .map(|a| a["action"].as_str().unwrap())
        .collect();
    assert_eq!(
        uncovered_names,
        vec!["DeadAction", "FailAndReverse", "Refund"]
    );

    // Verify minimal witness for Refund: Init -> OpenAndDebit -> Approve -> Refund (4 states)
    let refund = uncovered.iter().find(|u| u["action"] == "Refund").unwrap();
    assert_eq!(refund["status"], "found");
    let refund_witness = refund["witness"].as_array().unwrap();
    assert_eq!(
        refund_witness.len(),
        4,
        "minimal Refund witness: {refund_witness:?}"
    );
    assert!(refund_witness[0].get("action").is_none());
    assert_eq!(refund_witness[1]["action"], "OpenAndDebit");
    assert_eq!(refund_witness[2]["action"], "Approve");
    assert_eq!(refund_witness[3]["action"], "Refund");

    // Verify minimal witness for FailAndReverse: Init -> OpenAndDebit -> FailAndReverse (3 states)
    let fail_rev = uncovered
        .iter()
        .find(|u| u["action"] == "FailAndReverse")
        .unwrap();
    assert_eq!(fail_rev["status"], "found");
    let fail_rev_witness = fail_rev["witness"].as_array().unwrap();
    assert_eq!(fail_rev_witness.len(), 3);
    assert_eq!(fail_rev_witness[1]["action"], "OpenAndDebit");
    assert_eq!(fail_rev_witness[2]["action"], "FailAndReverse");

    // Verify DeadAction is proven unreachable
    let dead = uncovered
        .iter()
        .find(|u| u["action"] == "DeadAction")
        .unwrap();
    assert_eq!(dead["status"], "unreachable");
    assert!(dead.get("witness").is_none());

    // Verify suite.md renders coverage table and minimal witness paths
    let md = std::fs::read_to_string(out_dir.join("suite.md")).unwrap();
    assert!(md.contains("## Formal TLA+ Coverage"), "{md}");
    assert!(md.contains("3/6 actions covered (50.0%)"), "{md}");
    assert!(md.contains("Init -> OpenAndDebit"), "{md}");
    assert!(md.contains("Refund"), "{md}");
    assert!(md.contains("FailAndReverse"), "{md}");
    assert!(md.contains("DeadAction"), "{md}");

    // Verify `--no-formal` skips formal_coverage cleanly
    let out_nof = root.join("no-formal-out");
    let (code_nf, stdout_nf, parsed_nf, stderr_nf) = run_cli(
        &cfg_path,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--no-formal",
            "--out",
            out_nof.to_str().unwrap(),
        ],
    );
    assert_eq!(code_nf, 0, "stdout:\n{stdout_nf}\nstderr:\n{stderr_nf}");
    assert!(parsed_nf.get("formal_coverage").is_none());

    // A model marked as priority says so, in the model and in the reason of each action; the
    // coverage and the verdicts are the same as before.
    let with_mark = |marks: &str| {
        let text = std::fs::read_to_string(&cfg_path).unwrap();
        std::fs::write(
            root.join("anabasis.marked.yaml"),
            text.replace(
                "  default_limit: 50000\n",
                &format!("  default_limit: 50000\n  priority_models: [{marks}]\n"),
            ),
        )
        .unwrap();
        root.join("anabasis.marked.yaml")
    };
    let marked_cfg = with_mark(&format!("\"{tla_str}\""));
    let out_marked = root.join("marked-out");
    let (code_m, stdout_m, parsed_m, stderr_m) = run_cli(
        &marked_cfg,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--out",
            out_marked.to_str().unwrap(),
        ],
    );
    assert_eq!(code_m, 0, "stdout:\n{stdout_m}\nstderr:\n{stderr_m}");
    let cov_m = &parsed_m["formal_coverage"][0];
    assert_eq!(cov_m["priority"], true);
    assert_eq!(cov_m["covered_actions"], cov["covered_actions"]);
    assert_eq!(cov_m["coverage_pct"], cov["coverage_pct"]);
    assert_eq!(parsed_m["passed"], parsed["passed"]);
    let ranked = parsed_m["uncovered_by_risk"].as_array().unwrap();
    assert!(!ranked.is_empty());
    assert!(
        ranked
            .iter()
            .all(|g| g["reason"].as_str().unwrap().contains("marked as priority")),
        "{ranked:?}"
    );
    assert!(parsed["uncovered_by_risk"][0].get("priority").is_none());
    assert!(
        parsed["uncovered_by_risk"]
            .as_array()
            .unwrap()
            .iter()
            .all(|g| !g["reason"].as_str().unwrap().contains("marked"))
    );

    // A mark on a model that is not there stops the run before anything starts.
    let bad_cfg = with_mark("\"formal/Gone.tla\"");
    let (code_bad, _, _, stderr_bad) = run_cli(
        &bad_cfg,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--out",
            root.join("bad-out").to_str().unwrap(),
        ],
    );
    assert_eq!(code_bad, 3, "stderr:\n{stderr_bad}");
    assert!(stderr_bad.contains("formal/Gone.tla"), "{stderr_bad}");
}

// -----------------------------------------------------------------------------
// 3. Level 2 Parallel Suite (`--parallel 2 --slots 2 --sha <commit>`)
// -----------------------------------------------------------------------------

#[test]
fn e2e_suite_level2_parallel_two_slots_concurrent_git_repo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let repo_dir = root.join("service-repo");
    let hooks_dir = root.join("hooks");
    std::fs::create_dir_all(&repo_dir).unwrap();
    std::fs::create_dir_all(&hooks_dir).unwrap();

    git_ok(&repo_dir, &["init", "-q"]);
    git_ok(&repo_dir, &["config", "core.autocrlf", "false"]);

    // Minimal Node HTTP service that records which slot handled each request and holds
    // `/work` briefly so both parallel workers occupy slots 0 and 1 simultaneously.
    std::fs::create_dir_all(repo_dir.join("apps/api")).unwrap();
    std::fs::write(
        repo_dir.join("apps/api/server.mjs"),
        r#"import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';

const port = Number(process.env.API_PORT);
const slot = process.env.ANABASIS_SLOT;
const logFile = path.join(process.env.ANABASIS_WORKDIR, 'slot-usage.log');

const srv = http.createServer((req, res) => {
  if (req.url === '/health') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true, slot }));
    return;
  }
  if (req.url.startsWith('/work/')) {
    fs.appendFileSync(logFile, `${slot}:${req.url}\n`);
    setTimeout(() => {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ ok: true, slot, path: req.url }));
    }, 600);
    return;
  }
  res.writeHead(404, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ error: 'not_found' }));
});
srv.listen(port, '127.0.0.1');
"#,
    )
    .unwrap();
    let sha = git_commit_all(&repo_dir, "add parallel slot server");

    // Cross-platform Node up/down hooks
    std::fs::write(
        hooks_dir.join("up.mjs"),
        r#"import { spawn } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const script = path.join(process.env.ANABASIS_WORKTREE, 'apps/api/server.mjs');
const child = spawn(process.execPath, [script], {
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
        r#"import fs from 'node:fs';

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

    let (api_port, prov_port) = allocate_slot_ports(39000, 20, 10);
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

    let specs_dir = root.join("specs");
    std::fs::create_dir_all(&specs_dir).unwrap();
    for (idx, name) in [(1, "spec-a"), (2, "spec-b")] {
        std::fs::write(
            specs_dir.join(format!("0{idx}-{name}.yaml")),
            format!(
                r#"id: {name}
title: Concurrent slot check {name}
source: parallel-e2e
steps:
  - type: http
    name: call work endpoint
    service: api
    method: GET
    path: /work/{name}
    expect:
      status: 200
      body:
        - {{ path: ok, equals: true }}
"#
            ),
        )
        .unwrap();
    }

    // Use default output dir (`<workdir>/suite/<timestamp>-<sha7>`) to verify naming too.
    let (code, stdout, parsed, stderr) = run_cli(
        &cfg_path,
        &[
            "--slots",
            "2",
            "run",
            specs_dir.to_str().unwrap(),
            "--parallel",
            "2",
            "--sha",
            &sha,
        ],
    );

    assert_eq!(
        code, 0,
        "expected exit 0\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(parsed["sha"], sha);
    assert_eq!(parsed["parallel"], 2);
    assert_eq!(parsed["total"], 2);
    assert_eq!(parsed["passed"], 2);

    // Verify default output directory contains `<sha7>` and wrote suite.json & suite.md
    let out_dir = PathBuf::from(parsed["out_dir"].as_str().unwrap());
    assert!(out_dir.join("suite.json").is_file());
    assert!(out_dir.join("suite.md").is_file());
    assert!(
        out_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(&sha[..7]),
        "unexpected default out_dir: {}",
        out_dir.display()
    );

    // Verify BOTH distinct slots (0 and 1) executed concurrently!
    let usage_log = std::fs::read_to_string(root.join(".anabasis/slot-usage.log")).unwrap();
    let used_slots: std::collections::BTreeSet<&str> = usage_log
        .lines()
        .filter_map(|l| l.split_once(':').map(|(s, _)| s))
        .collect();
    assert!(
        used_slots.contains("0") && used_slots.contains("1"),
        "expected both slots 0 and 1 to run concurrently; log:\n{usage_log}"
    );
}

// -----------------------------------------------------------------------------
// 4. Budget (`--budget-min 0` -> NotRun, exit 2) & Pre-validation refusal (exit 3)
// -----------------------------------------------------------------------------

#[test]
fn e2e_suite_budget_zero_marks_not_run_and_prevalidation_refuses_exit_3() {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_srv = hits.clone();
    let server = HttpTestServer::start(move |_, _, _| {
        hits_srv.fetch_add(1, Ordering::SeqCst);
        (200, json!({"ok": true}).to_string())
    });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version: 2
workdir: .anabasis
services:
  api:
    url: "http://127.0.0.1:{}"
"#,
            server.port
        ),
    )
    .unwrap();

    let specs_dir = root.join("specs");
    std::fs::create_dir_all(&specs_dir).unwrap();
    for id in ["one", "two"] {
        std::fs::write(
            specs_dir.join(format!("{id}.yaml")),
            format!(
                r#"id: {id}
title: Spec {id}
source: budget-e2e
steps:
  - type: http
    name: ping
    service: api
    method: GET
    path: /ping
    expect:
      status: 200
"#
            ),
        )
        .unwrap();
    }

    // 4a. `--budget-min 0` marks every unstarted spec as NotRun -> exit 2, 0 HTTP calls
    let out_budget = root.join("budget-out");
    let (code, stdout, parsed, stderr) = run_cli(
        &cfg_path,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--budget-min",
            "0",
            "--out",
            out_budget.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 2, "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(parsed["total"], 2);
    assert_eq!(parsed["not_run"], 2);
    assert_eq!(parsed["passed"], 0);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    assert!(out_budget.join("suite.json").is_file());
    assert!(out_budget.join("suite.md").is_file());

    // 4b. `--parallel 2` on Level 1 refused with exit 3 before running anything
    let (code_p, _, _, stderr_p) = run_cli(
        &cfg_path,
        &["run", specs_dir.to_str().unwrap(), "--parallel", "2"],
    );
    assert_eq!(code_p, 3, "stderr:\n{stderr_p}");
    assert!(stderr_p.contains("Level 2"), "{stderr_p}");

    // 4c. Adding a `.yml` file refuses the entire suite with exit 3 and 0 HTTP calls
    std::fs::write(specs_dir.join("bad.yml"), "id: nope\n").unwrap();
    let (code_yml, _, _, stderr_yml) = run_cli(&cfg_path, &["run", specs_dir.to_str().unwrap()]);
    assert_eq!(code_yml, 3, "stderr:\n{stderr_yml}");
    assert!(stderr_yml.contains(".yaml"), "{stderr_yml}");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
}

#[test]
fn e2e_suite_formal_violation_sets_failed_step_and_copies_replay() {
    let server = HttpTestServer::start(move |method, path, _body| match (method, path) {
        ("GET", "/wallet") => (
            200,
            json!({
                "availableCents": 500,
                "t1Status": "NONE",
                "t1Debits": 0,
            })
            .to_string(),
        ),
        // Buggy server returns HTTP 200 ok:true, but corrupts available balance to -100 cents (-1 unit)
        // violating WalletLedger.tla's AvailableNeverNegative / transition!
        ("POST", "/tx/t1/open") => (
            200,
            json!({
                "ok": true,
                "availableCents": -100,
                "status": "PROCESSING",
                "debits": 1,
            })
            .to_string(),
        ),
        _ => (404, json!({"error": "not_found"}).to_string()),
    });

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let formal_dir = fixtures_formal_dir();
    let tla_str = formal_dir
        .join("WalletLedger.tla")
        .to_string_lossy()
        .replace('\\', "/");
    let lib_str = formal_dir.join("lib").to_string_lossy().replace('\\', "/");

    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"version: 2
workdir: .anabasis
services:
  wallet:
    url: "http://127.0.0.1:{}"
formal:
  library_paths: ["{lib_str}"]
  default_hidden: 0
  default_stutter: true
  default_limit: 50000
"#,
            server.port
        ),
    )
    .unwrap();

    let specs_dir = root.join("specs");
    std::fs::create_dir_all(&specs_dir).unwrap();
    std::fs::write(
        specs_dir.join("01-violation.yaml"),
        format!(
            r#"id: wallet-formal-fail
title: Concrete HTTP passes but TLA+ fails on negative balance
source: WalletLedger.tla
formal:
  spec: "{tla_str}"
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
steps:
  - type: http
    name: buggy debit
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
          t1: {{ from: step.status }}
          "...": 0
"#
        ),
    )
    .unwrap();

    let out_dir = root.join("formal-fail-out");
    let (code, stdout, parsed, stderr) = run_cli(
        &cfg_path,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
        ],
    );

    assert_eq!(code, 1, "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(parsed["failed"], 1);
    let item = &parsed["items"][0];
    assert_eq!(item["status"], "Fail");
    assert_eq!(item["replay"], "replays/wallet-formal-fail.html");
    assert_eq!(item["failed_step"]["source"], "formal");
    assert_eq!(item["failed_step"]["index"], 1);
    assert_eq!(item["failed_step"]["name"], "buggy debit");
    assert!(out_dir.join("replays/wallet-formal-fail.html").is_file());
    assert!(out_dir.join("replays/wallet-formal-fail.md").is_file());

    // Formal coverage still reports the referenced model (0/6 covered since the run failed).
    let cov = &parsed["formal_coverage"][0];
    assert_eq!(cov["total_actions"], 6);
    assert_eq!(cov["covered_actions"].as_array().unwrap().len(), 0);
}
