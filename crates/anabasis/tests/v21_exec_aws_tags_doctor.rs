//! End-to-end integration tests for Slice 8B (v2.1):
//! 1. `anabasis run` with `type: exec` (JSON stdout & file parsing, numeric `gte`/`equals`
//!    conditions, `env_clear()` blocking parent process secrets, `dead_proxy` injection,
//!    JWT/secret evidence redaction, `FormalProbe::Exec`, and `replay.html` generation).
//! 2. `anabasis run` with native `dynamodb` + `sqs` steps and `FormalProbe::Dynamodb` /
//!    `FormalProbe::Sqs` against a loopback HTTP mock AWS JSON-RPC server wired to
//!    `WalletLedger.tla` -> `conforms` (exit 0) and `mismatch` (exit 1).
//! 3. `anabasis run <DIR> --list` and `anabasis run <DIR> --tag auctions` filtering + exit 3 on no match.
//! 4. `anabasis doctor` returning structured JSON + exit 0 (healthy), exit 1 (unhealthy),
//!    and exit 3 (invalid config).

#[path = "support/ports.rs"]
mod ports;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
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

fn run_cli(
    config: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> (i32, String, Value, String) {
    let mut cmd = Command::new(ANABASIS_BIN);
    cmd.arg("--config").arg(config).args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let output = cmd.output().expect("spawn anabasis CLI");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let parsed = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (code, stdout, parsed, stderr)
}

struct LoopbackHttpServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl LoopbackHttpServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &[(String, String)], &[u8]) -> (u16, String) + Send + Sync + 'static,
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

                            let mut headers = Vec::new();
                            let mut content_len = 0usize;
                            loop {
                                let mut line = String::new();
                                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                                    break;
                                }
                                if let Some((k, v)) = line.split_once(':') {
                                    let kl = k.trim().to_ascii_lowercase();
                                    let vt = v.trim().to_string();
                                    if kl == "content-length" {
                                        content_len = vt.parse().unwrap_or(0);
                                    }
                                    headers.push((kl, vt));
                                }
                            }
                            let mut body = vec![0u8; content_len];
                            if content_len > 0 {
                                let _ = reader.read_exact(&mut body);
                            }

                            let (status, resp_body) = h(&method, &path, &headers, &body);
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

impl Drop for LoopbackHttpServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// -----------------------------------------------------------------------------
// 1. E2E: `type: exec` (JSON parsing, gte/equals, env_clear, dead_proxy, replay)
// -----------------------------------------------------------------------------

#[test]
fn e2e_exec_step_env_isolation_dead_proxy_json_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();

    // Dummy HTTP service so config is valid Level 1 without Docker daemon.
    let srv = LoopbackHttpServer::start(|_, _, _, _| (200, json!({ "ok": true }).to_string()));
    let config_path = root.join("anabasis.yaml");
    std::fs::write(
        &config_path,
        format!(
            r#"version: 2
services:
  api:
    url: http://127.0.0.1:{}
env_guard:
  dead_proxy: http://127.0.0.1:9
"#,
            srv.port
        ),
    )
    .unwrap();

    // Node script that inspects its own environment, writes a JSON report file,
    // and emits a Vitest-style JSON report on stdout (plus a JWT to test redaction).
    let runner_script = root.join("run-checks.mjs");
    std::fs::write(
        &runner_script,
        r#"
import fs from 'node:fs';
import path from 'node:path';

const report = {
  numPassedTests: 3,
  numFailedTests: 0,
  parentSecretPresent: Object.prototype.hasOwnProperty.call(process.env, 'PARENT_SECRET_LEAK'),
  httpProxy: process.env.HTTP_PROXY ?? null,
  httpsProxy: process.env.HTTPS_PROXY ?? null,
  noProxy: process.env.NO_PROXY ?? null,
  customFlag: process.env.CUSTOM_RUN_MODE ?? null,
  runUuidLen: (process.env.RUN_UUID ?? '').length,
  token: 'eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.signaturepart',
};

fs.writeFileSync(path.join(process.cwd(), 'vitest-report.json'), JSON.stringify({
  success: true,
  assertions: 7,
  numFailedTests: 0,
}));
console.log(JSON.stringify(report));
"#,
    )
    .unwrap();

    let spec_path = root.join("exec-proof.yaml");
    std::fs::write(
        &spec_path,
        format!(
            r#"id: exec-vitest-isolation
title: Exec step isolates env, injects dead_proxy, parses JSON, and generates replay
source: v2.1-e2e
tags: [exec, isolation]
steps:
  - type: exec
    name: run isolated node check
    command: node
    args: ["{}"]
    env:
      CUSTOM_RUN_MODE: "isolated"
      RUN_UUID: "{{{{random_uuid}}}}"
    parse_json: stdout
    expect:
      exit_code: 0
      json:
        - {{ path: numPassedTests, gte: 1 }}
        - {{ path: numFailedTests, equals: 0 }}
        - {{ path: parentSecretPresent, equals: false }}
        - {{ path: httpProxy, equals: "http://127.0.0.1:9" }}
        - {{ path: httpsProxy, equals: "http://127.0.0.1:9" }}
        - {{ path: customFlag, equals: "isolated" }}
        - {{ path: runUuidLen, equals: 36 }}
    save:
      passed_count: numPassedTests
  - type: exec
    name: verify written json report file
    command: node
    args: ["-e", "console.log('checked {{{{passed_count}}}} tests')"]
    parse_json: {{ file: "vitest-report.json" }}
    expect:
      exit_code: 0
      stdout_contains: ["checked 3 tests"]
      json:
        - {{ path: success, equals: true }}
        - {{ path: assertions, gt: 5 }}
        - {{ path: numFailedTests, lte: 0 }}
"#,
            runner_script.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();

    let out_dir = root.join("evidence-exec");
    let (code, stdout, parsed, stderr) = run_cli(
        &config_path,
        &[
            "run",
            spec_path.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
        ],
        &[("PARENT_SECRET_LEAK", "do-not-leak-super-secret-9999")],
    );

    assert_eq!(
        code, 0,
        "exec run failed!\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(parsed["outcome"], "pass");

    // Verify steps.jsonl recorded the exec steps and redacted JWT + secret fields.
    let steps_raw = std::fs::read_to_string(out_dir.join("steps.jsonl")).unwrap();
    assert!(steps_raw.contains("\"type\":\"exec\""), "{steps_raw}");
    assert!(
        !steps_raw.contains("do-not-leak-super-secret-9999"),
        "parent secret leaked into steps.jsonl"
    );
    assert!(
        !steps_raw.contains("eyJhbGciOiJIUzI1NiJ9"),
        "JWT leaked into steps.jsonl: {steps_raw}"
    );

    // Verify replay.html and replay.md were generated cleanly with exec steps, and `anabasis replay` works.
    let replay_html = out_dir.join("replay.html");
    let replay_md = out_dir.join("replay.md");
    assert!(replay_html.is_file(), "replay.html should exist");
    assert!(replay_md.is_file(), "replay.md should exist");
    let html_content = std::fs::read_to_string(&replay_html).unwrap();
    assert!(html_content.contains("run isolated node check"));

    let (replay_code, _, _, replay_err) =
        run_cli(&config_path, &["replay", out_dir.to_str().unwrap()], &[]);
    assert_eq!(replay_code, 0, "anabasis replay failed: {replay_err}");
}

// -----------------------------------------------------------------------------
// 2. E2E: DynamoDB + SQS + FormalProbe::Dynamodb wired to WalletLedger.tla
// -----------------------------------------------------------------------------

#[derive(Default)]
struct FakeAwsState {
    /// table -> pk -> DynamoDB wire AttributeValue map
    tables: BTreeMap<String, BTreeMap<String, Value>>,
    /// queue_name -> messages
    queues: BTreeMap<String, Vec<String>>,
    /// Simulate bug: skip debiting `available` when true
    bug_skip_debit: bool,
}

fn start_fake_aws_server(state: Arc<Mutex<FakeAwsState>>) -> LoopbackHttpServer {
    LoopbackHttpServer::start(move |_method, _path, headers, body| {
        let target = headers
            .iter()
            .find(|(k, _)| k == "x-amz-target")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        let auth = headers
            .iter()
            .find(|(k, _)| k == "authorization")
            .map(|(_, v)| v.as_str())
            .unwrap_or("");
        if !auth.starts_with("AWS4-HMAC-SHA256 ") {
            return (
                403,
                json!({ "__type": "MissingAuthenticationToken", "message": "missing SigV4" })
                    .to_string(),
            );
        }
        let req: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let mut st = state.lock().unwrap();

        match target {
            "DynamoDB_20120810.PutItem" => {
                let table = req["TableName"].as_str().unwrap_or("").to_string();
                let item = req["Item"].clone();
                let pk = item["id"]["S"].as_str().unwrap_or("").to_string();
                st.tables.entry(table).or_default().insert(pk, item);
                (200, "{}".to_string())
            }
            "DynamoDB_20120810.UpdateItem" => {
                let table = req["TableName"].as_str().unwrap_or("").to_string();
                let pk = req["Key"]["id"]["S"].as_str().unwrap_or("").to_string();
                let action = req["ExpressionAttributeValues"][":action"]["S"]
                    .as_str()
                    .unwrap_or("");
                if action == "OPEN_AND_DEBIT" {
                    let bug = st.bug_skip_debit;
                    let tbl = st.tables.entry(table).or_default();
                    let cur_avail: i64 = tbl
                        .get(&pk)
                        .and_then(|it| it["available"]["N"].as_str())
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(5);
                    let next_avail = if bug { cur_avail } else { cur_avail - 2 };
                    tbl.insert(
                        pk.clone(),
                        json!({
                            "id": { "S": pk },
                            "available": { "N": next_avail.to_string() },
                            "tx_t1_status": { "S": "PROCESSING" },
                            "tx_t1_debits": { "N": "1" },
                            "tx_t1_refunds": { "N": "0" },
                            "meta": {
                                "M": {
                                    "flow": { "S": "PIX" },
                                    "closed": { "BOOL": false }
                                }
                            }
                        }),
                    );
                }
                (
                    200,
                    json!({ "Attributes": { "ok": { "BOOL": true } } }).to_string(),
                )
            }
            "DynamoDB_20120810.GetItem" => {
                let table = req["TableName"].as_str().unwrap_or("");
                let pk = req["Key"]["id"]["S"].as_str().unwrap_or("");
                if let Some(item) = st.tables.get(table).and_then(|t| t.get(pk)) {
                    (200, json!({ "Item": item }).to_string())
                } else {
                    (200, "{}".to_string())
                }
            }
            "AmazonSQS.GetQueueUrl" => {
                let q = req["QueueName"].as_str().unwrap_or("");
                (
                    200,
                    json!({ "QueueUrl": format!("http://127.0.0.1/000000000000/{q}") }).to_string(),
                )
            }
            "AmazonSQS.SendMessage" => {
                let qurl = req["QueueUrl"].as_str().unwrap_or("");
                let qname = qurl.rsplit('/').next().unwrap_or("").to_string();
                let msg = req["MessageBody"].as_str().unwrap_or("").to_string();
                st.queues.entry(qname).or_default().push(msg);
                (200, json!({ "MessageId": "msg-wallet-1" }).to_string())
            }
            "AmazonSQS.GetQueueAttributes" => {
                let qurl = req["QueueUrl"].as_str().unwrap_or("");
                let qname = qurl.rsplit('/').next().unwrap_or("");
                let count = st.queues.get(qname).map_or(0, Vec::len);
                (
                    200,
                    json!({
                        "Attributes": {
                            "ApproximateNumberOfMessages": count.to_string(),
                            "FifoQueue": "true"
                        }
                    })
                    .to_string(),
                )
            }
            other => (
                400,
                json!({ "__type": "UnknownTarget", "message": other }).to_string(),
            ),
        }
    })
}

fn seed_initial_wallet(state: &Arc<Mutex<FakeAwsState>>, table: &str) {
    let mut st = state.lock().unwrap();
    st.tables.entry(table.to_string()).or_default().insert(
        "w1".to_string(),
        json!({
            "id": { "S": "w1" },
            "available": { "N": "5" },
            "tx_t1_status": { "S": "NONE" },
            "tx_t1_debits": { "N": "0" },
            "tx_t1_refunds": { "N": "0" },
            "meta": {
                "M": {
                    "flow": { "S": "PIX" },
                    "closed": { "BOOL": false }
                }
            }
        }),
    );
}

#[test]
fn e2e_dynamodb_and_sqs_with_formal_wallet_ledger_conforms_and_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();

    let state = Arc::new(Mutex::new(FakeAwsState::default()));
    seed_initial_wallet(&state, "qa_wallets");
    let aws_srv = start_fake_aws_server(state.clone());

    let formal_dir = fixtures_formal_dir();
    let config_path = root.join("anabasis.yaml");
    // Notice: dummy service URL points to aws_srv (already running) and `aws:` targets it.
    std::fs::write(
        &config_path,
        format!(
            r#"version: 2
services:
  mock-aws:
    url: http://127.0.0.1:{}
aws:
  endpoint: http://127.0.0.1:{}
  region: us-east-1
  table_prefix: "qa_"
formal:
  library_paths: ["{}"]
"#,
            aws_srv.port,
            aws_srv.port,
            formal_dir
                .join("lib")
                .display()
                .to_string()
                .replace('\\', "/")
        ),
    )
    .unwrap();

    let spec_path = root.join("wallet-ddb-formal.yaml");
    let wallet_tla = formal_dir
        .join("WalletLedger.tla")
        .display()
        .to_string()
        .replace('\\', "/");
    std::fs::write(
        &spec_path,
        format!(
            r#"id: wallet-ddb-formal
title: DynamoDB wallet debit conforms to WalletLedger.tla via FormalProbe::Dynamodb
source: WalletLedger.tla AvailableNeverNegative
tags: [wallet, dynamodb]
formal:
  spec: "{wallet_tla}"
  probes:
    wallet_ddb:
      type: dynamodb
      action: get_item
      table: wallets
      payload:
        Key: {{ id: {{ S: "w1" }} }}
    events_sqs:
      type: sqs
      queue: wallet-events.fifo
  initial:
    probes: [wallet_ddb]
    state:
      available: {{ from: probe.wallet_ddb.Item.available, as: int }}
      status:
        t1: {{ from: probe.wallet_ddb.Item.tx_t1_status }}
        "...": 0
      debits:
        t1: {{ from: probe.wallet_ddb.Item.tx_t1_debits, as: int }}
        "...": 0
      refunds:
        t1: {{ from: probe.wallet_ddb.Item.tx_t1_refunds, as: int }}
        "...": 0
      meta:
        flow: {{ from: probe.wallet_ddb.Item.meta.flow }}
        closed: {{ from: probe.wallet_ddb.Item.meta.closed, as: bool }}
steps:
  - type: dynamodb
    name: open and debit wallet in dynamodb
    action: update_item
    table: wallets
    payload:
      Key: {{ id: {{ S: "w1" }} }}
      ExpressionAttributeValues:
        ":action": {{ S: "OPEN_AND_DEBIT" }}
    expect:
      - {{ path: Attributes.ok, equals: true }}
    observe:
      action: OpenAndDebit
      params: ["t1"]
      probes: [wallet_ddb]
      state:
        available: {{ from: probe.wallet_ddb.Item.available, as: int }}
        status:
          t1: {{ from: probe.wallet_ddb.Item.tx_t1_status }}
          "...": 0
        debits:
          t1: {{ from: probe.wallet_ddb.Item.tx_t1_debits, as: int }}
          "...": 0
  - type: sqs
    name: publish wallet event to fifo queue
    action: send_message
    queue: wallet-events.fifo
    payload:
      MessageBody: {{ event: "DEBITED", wallet: "w1" }}
      MessageGroupId: w1
      MessageDeduplicationId: dedup-1
    expect:
      - {{ path: MessageId, equals: "msg-wallet-1" }}
  - type: sqs
    name: verify queue depth via sqs step
    action: get_queue_attributes
    queue: wallet-events.fifo
    expect:
      - {{ path: Attributes.ApproximateNumberOfMessages, equals: "1" }}
"#
        ),
    )
    .unwrap();

    // 1. Conforming run -> exit 0, formal status = conforms
    let out_ok = root.join("evidence-ddb-ok");
    let (code, stdout, parsed, stderr) = run_cli(
        &config_path,
        &[
            "run",
            spec_path.to_str().unwrap(),
            "--out",
            out_ok.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        code, 0,
        "expected conforming run!\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert_eq!(parsed["outcome"], "pass");
    assert_eq!(parsed["formal"]["status"], "conforms");
    assert_eq!(parsed["formal"]["matched"], 2);
    assert!(out_ok.join("replay.html").is_file());

    // 2. Buggy run (DynamoDB fails to deduct `available`, leaving available=5 while status=PROCESSING)
    //    Concrete assertions still pass, but FormalProbe::Dynamodb catches TLA+ mismatch -> exit 1!
    {
        let mut st = state.lock().unwrap();
        st.tables.clear();
        st.queues.clear();
        st.bug_skip_debit = true;
    }
    seed_initial_wallet(&state, "qa_wallets");

    let out_bad = root.join("evidence-ddb-mismatch");
    let (code_bad, stdout_bad, parsed_bad, stderr_bad) = run_cli(
        &config_path,
        &[
            "run",
            spec_path.to_str().unwrap(),
            "--out",
            out_bad.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(
        code_bad, 1,
        "expected formal mismatch (exit 1)!\nstdout:\n{stdout_bad}\nstderr:\n{stderr_bad}"
    );
    assert_eq!(parsed_bad["outcome"], "fail");
    assert_eq!(parsed_bad["formal"]["status"], "mismatch");
}

// -----------------------------------------------------------------------------
// 3. E2E: `anabasis run <DIR> --list` and `anabasis run <DIR> --tag auctions`
// -----------------------------------------------------------------------------

#[test]
fn e2e_suite_list_and_tag_filtering() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let specs_dir = root.join("specs");
    std::fs::create_dir_all(&specs_dir).unwrap();

    let srv = LoopbackHttpServer::start(|_, path, _, _| match path {
        "/ping" => (200, json!({ "ok": true }).to_string()),
        _ => (404, "{}".to_string()),
    });

    let config_path = root.join("anabasis.yaml");
    std::fs::write(
        &config_path,
        format!(
            "version: 2\nservices:\n  api:\n    url: http://127.0.0.1:{}\n",
            srv.port
        ),
    )
    .unwrap();

    std::fs::write(
        specs_dir.join("01-auction-bid.yaml"),
        r#"id: auction-bid
title: Auction bid succeeds
source: test
tags: [auctions, core]
steps:
  - type: http
    name: ping
    service: api
    method: GET
    path: /ping
    expect: { status: 200 }
"#,
    )
    .unwrap();

    std::fs::write(
        specs_dir.join("02-billing-invoice.yaml"),
        r#"id: billing-invoice
title: Billing invoice succeeds
source: test
tags: [billing]
steps:
  - type: http
    name: ping
    service: api
    method: GET
    path: /ping
    expect: { status: 200 }
"#,
    )
    .unwrap();

    // 1. `--list` lists all specs without running them (exit 0).
    let (code, stdout, parsed, stderr) = run_cli(
        &config_path,
        &["run", specs_dir.to_str().unwrap(), "--list"],
        &[],
    );
    assert_eq!(code, 0, "suite --list failed:\n{stdout}\n{stderr}");
    assert_eq!(parsed["total"], 2);
    assert_eq!(parsed["specs"][0]["id"], "auction-bid");
    assert_eq!(parsed["specs"][0]["tags"], json!(["auctions", "core"]));
    assert_eq!(parsed["specs"][1]["id"], "billing-invoice");
    assert!(stderr.contains("auction-bid"));

    // 2. `--tag auctions` executes only the matching spec.
    let suite_out = root.join("suite-out");
    let (code, stdout, parsed, stderr) = run_cli(
        &config_path,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--tag",
            "auctions",
            "--out",
            suite_out.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "suite --tag auctions failed:\n{stdout}\n{stderr}");
    assert_eq!(parsed["total"], 1);
    assert_eq!(parsed["passed"], 1);
    assert_eq!(parsed["items"][0]["id"], "auction-bid");
    assert_eq!(parsed["items"][0]["tags"], json!(["auctions", "core"]));

    // 3. `--tag nonexistent` fails with exit 3 before running anything.
    let (code_miss, _, _, stderr_miss) = run_cli(
        &config_path,
        &["run", specs_dir.to_str().unwrap(), "--tag", "nonexistent"],
        &[],
    );
    assert_eq!(
        code_miss, 3,
        "expected exit 3 on unmatched tag: {stderr_miss}"
    );
    assert!(stderr_miss.contains("no reproduction specs matched"));
}

// -----------------------------------------------------------------------------
// 4. E2E: `anabasis doctor` (healthy exit 0, unhealthy exit 1, invalid exit 3)
// -----------------------------------------------------------------------------

#[test]
fn e2e_doctor_healthy_unhealthy_and_invalid_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();

    let srv = LoopbackHttpServer::start(|_, path, _, _| {
        if path == "/health" {
            (200, json!({ "status": "ok" }).to_string())
        } else {
            (404, "{}".to_string())
        }
    });
    let free_port = ports::free_port();

    // 1. Healthy config -> exit 0 + structured JSON.
    let healthy_cfg = root.join("healthy.yaml");
    std::fs::write(
        &healthy_cfg,
        format!(
            r#"version: 2
services:
  api:
    url: http://127.0.0.1:{}
    healthcheck:
      path: /health
      status: 200
  worker:
    start: "node -e 'setTimeout(() => {{}}, 1000)'"
    port: {}
aws:
  endpoint: http://127.0.0.1:{}
"#,
            srv.port, free_port, srv.port
        ),
    )
    .unwrap();

    let (code, stdout, parsed, stderr) = run_cli(&healthy_cfg, &["doctor"], &[]);
    assert_eq!(code, 0, "doctor should be healthy:\n{stdout}\n{stderr}");
    assert_eq!(parsed["healthy"], true);
    assert!(parsed["checks"].as_array().unwrap().len() >= 4);
    assert!(
        parsed["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["status"] == "ok")
    );

    // 2. Unhealthy config (healthcheck expects 200 on /broken which returns 404) -> exit 1.
    let unhealthy_cfg = root.join("unhealthy.yaml");
    std::fs::write(
        &unhealthy_cfg,
        format!(
            r#"version: 2
services:
  api:
    url: http://127.0.0.1:{}
    healthcheck:
      path: /broken
      status: 200
"#,
            srv.port
        ),
    )
    .unwrap();

    let (code_bad, stdout_bad, parsed_bad, _) = run_cli(&unhealthy_cfg, &["doctor"], &[]);
    assert_eq!(code_bad, 1, "doctor should report unhealthy:\n{stdout_bad}");
    assert_eq!(parsed_bad["healthy"], false);
    assert!(
        parsed_bad["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "service:api" && c["status"] == "fail")
    );

    // 3. Invalid config -> exit 3.
    let invalid_cfg = root.join("invalid.yaml");
    std::fs::write(&invalid_cfg, "version: 99\nservices: {}\n").unwrap();
    let (code_inv, _, _, _) = run_cli(&invalid_cfg, &["doctor"], &[]);
    assert_eq!(code_inv, 3, "doctor should exit 3 on invalid config");
}

#[test]
fn e2e_formal_exec_probe_projects_state_into_wallet_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();

    let srv = LoopbackHttpServer::start(|_, _, _, _| (200, json!({ "ok": true }).to_string()));
    let formal_dir = fixtures_formal_dir();
    let config_path = root.join("anabasis.yaml");
    std::fs::write(
        &config_path,
        format!(
            r#"version: 2
services:
  api:
    url: http://127.0.0.1:{}
formal:
  library_paths: ["{}"]
"#,
            srv.port,
            formal_dir
                .join("lib")
                .display()
                .to_string()
                .replace('\\', "/")
        ),
    )
    .unwrap();

    let state_file = root.join("wallet-state.json");
    std::fs::write(
        &state_file,
        json!({
            "available": 5,
            "t1_status": "NONE",
            "t1_debits": 0,
            "t1_refunds": 0,
            "flow": "PIX",
            "closed": false
        })
        .to_string(),
    )
    .unwrap();

    let spec_path = root.join("exec-probe-formal.yaml");
    let wallet_tla = formal_dir
        .join("WalletLedger.tla")
        .display()
        .to_string()
        .replace('\\', "/");
    std::fs::write(
        &spec_path,
        format!(
            r#"id: exec-probe-formal
title: FormalProbe::Exec projects local JSON state into WalletLedger.tla
source: WalletLedger.tla
tags: [exec, formal]
formal:
  spec: "{wallet_tla}"
  probes:
    read_wallet:
      type: exec
      command: node
      args: ["-e", "console.log(require('node:fs').readFileSync('wallet-state.json','utf8'))"]
  initial:
    probes: [read_wallet]
    state:
      available: {{ from: probe.read_wallet.available, as: int }}
      status:
        t1: {{ from: probe.read_wallet.t1_status }}
        "...": 0
      debits:
        t1: {{ from: probe.read_wallet.t1_debits, as: int }}
        "...": 0
      refunds:
        t1: {{ from: probe.read_wallet.t1_refunds, as: int }}
        "...": 0
      meta:
        flow: {{ from: probe.read_wallet.flow }}
        closed: {{ from: probe.read_wallet.closed, as: bool }}
steps:
  - type: exec
    name: mutate wallet state for OpenAndDebit
    command: node
    args: ["-e", "const fs=require('node:fs'); const s=JSON.parse(fs.readFileSync('wallet-state.json','utf8')); s.available-=2; s.t1_status='PROCESSING'; s.t1_debits=1; fs.writeFileSync('wallet-state.json', JSON.stringify(s)); console.log(JSON.stringify({{ok:true}}))"]
    parse_json: stdout
    expect:
      exit_code: 0
      json:
        - {{ path: ok, equals: true }}
    observe:
      action: OpenAndDebit
      params: ["t1"]
      probes: [read_wallet]
      state:
        available: {{ from: probe.read_wallet.available, as: int }}
        status:
          t1: {{ from: probe.read_wallet.t1_status }}
          "...": 0
        debits:
          t1: {{ from: probe.read_wallet.t1_debits, as: int }}
          "...": 0
"#
        ),
    )
    .unwrap();

    let out_dir = root.join("evidence-exec-probe");
    let (code, stdout, parsed, stderr) = run_cli(
        &config_path,
        &[
            "run",
            spec_path.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "exec probe run failed:\n{stdout}\n{stderr}");
    assert_eq!(parsed["outcome"], "pass");
    assert_eq!(parsed["formal"]["status"], "conforms");
}

#[cfg(unix)]
#[test]
fn e2e_suite_scoped_container_reuses_container_reruns_setup_with_fresh_uuid_and_drops() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let bin_dir = root.join("fake-bin");
    let specs_dir = root.join("specs");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&specs_dir).unwrap();

    let docker_log = root.join("docker.log");
    let setup_log = root.join("setup.log");
    let fake_docker = bin_dir.join("docker");
    std::fs::write(
        &fake_docker,
        format!(
            r#"#!/bin/sh
set -eu
cmd="${{1:-}}"
printf '%s\n' "$*" >> "{}"
case "$cmd" in
  run)
    echo "fake-suite-container-1234"
    ;;
  inspect)
    echo "true"
    ;;
  rm)
    ;;
  *)
    ;;
esac
"#,
            docker_log.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&fake_docker).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&fake_docker, perms).unwrap();

    let srv = LoopbackHttpServer::start(|_, _, _, _| (200, json!({ "ok": true }).to_string()));
    let config_path = root.join("anabasis.yaml");
    std::fs::write(
        &config_path,
        format!(
            r#"version: 2
services:
  api:
    url: http://127.0.0.1:{}
containers:
  mockstack:
    image: fake/mockstack:1
    scope: suite
    tcp_ready: false
    setup: 'printf "%s\n" "$ANABASIS_RANDOM_UUID" >> "{}"'
"#,
            srv.port,
            setup_log.display()
        ),
    )
    .unwrap();

    for idx in [1, 2] {
        std::fs::write(
            specs_dir.join(format!("0{idx}-check.yaml")),
            format!(
                r#"id: suite-scope-{idx}
title: Suite scope check {idx}
source: v2.1-test
steps:
  - type: http
    name: ping
    service: api
    method: GET
    path: /ok
    expect:
      status: 200
"#
            ),
        )
        .unwrap();
    }

    let orig_path = std::env::var("PATH").unwrap_or_default();
    let custom_path = format!("{}:{orig_path}", bin_dir.display());
    let out_dir = root.join("suite-out");
    let (code, stdout, parsed, stderr) = run_cli(
        &config_path,
        &[
            "run",
            specs_dir.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
        ],
        &[("PATH", &custom_path)],
    );

    assert_eq!(code, 0, "suite failed:\n{stdout}\n{stderr}");
    assert_eq!(parsed["passed"], 2);
    assert_eq!(parsed["total"], 2);

    let docker_lines: Vec<String> = std::fs::read_to_string(&docker_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let run_count = docker_lines
        .iter()
        .filter(|l| l.starts_with("run "))
        .count();
    let rm_count = docker_lines
        .iter()
        .filter(|l| l == &"rm -f fake-suite-container-1234")
        .count();
    let inspect_count = docker_lines
        .iter()
        .filter(|l| l.starts_with("inspect "))
        .count();
    assert_eq!(
        run_count, 1,
        "scope: suite must start container once per worker: {docker_lines:?}"
    );
    assert_eq!(
        inspect_count, 2,
        "each spec run must check reused suite container health: {docker_lines:?}"
    );
    assert_eq!(
        rm_count, 1,
        "Drop must remove suite container once on worker exit: {docker_lines:?}"
    );

    let uuids: Vec<String> = std::fs::read_to_string(&setup_log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        uuids.len(),
        2,
        "setup must run once per spec with fresh random_uuid: {uuids:?}"
    );
    assert_ne!(
        uuids[0], uuids[1],
        "each spec must receive a distinct ANABASIS_RANDOM_UUID: {uuids:?}"
    );
}

/// A run finds the compose file at the root of the repository, wherever `anabasis.yaml` is.
#[test]
fn e2e_doctor_looks_for_the_compose_file_where_a_run_does() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("verify")).unwrap();
    let config = dir.path().join("verify/anabasis.yaml");
    let text = "repo: ..\nservices: { api: { url: 'http://127.0.0.1:1' } }\ncompose: { file: compose.yml }\n";
    std::fs::write(&config, text).unwrap();
    let compose_file = || {
        let (_, stdout, report, stderr) = run_cli(&config, &["doctor"], &[]);
        let checks = report["checks"].as_array().cloned().unwrap_or_default();
        let found = checks.into_iter().find(|c| c["name"] == "compose_file");
        found.unwrap_or_else(|| panic!("{stdout}\n{stderr}"))["status"].clone()
    };
    assert_eq!(compose_file(), "fail");
    std::fs::write(dir.path().join("compose.yml"), "services: {}\n").unwrap();
    assert_eq!(compose_file(), "ok");
}
