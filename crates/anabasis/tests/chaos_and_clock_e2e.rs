//! End-to-end integration tests for the built-in declarative HTTP chaos
//! provider (`chaos.rs`) and virtual clock control (`type: clock`).
//!
//! Exercises the real `anabasis run` CLI binary against real loopback HTTP
//! servers, proving:
//! 1. `chaos_provider` in `Normal` mode + `chaos inspect` (`count == 1` + `save`).
//! 2. `TimeoutAfterAccept` (`SendAmbiguous`): service calls chaos provider,
//!    receives transport/timeout error, yet chaos provider recorded
//!    `accepted: true` and delivered the confirmation webhook to the service.
//! 3. `Duplicate` (2×) and `Reorder` (`[2, 1]`) webhook delivery via `deliver`
//!    and `flush` against a real loopback HTTP server.
//! 4. `Status` (`429` rate-limit) with `for_calls: 1`: 1st call returns `429`,
//!    2nd call automatically reverts to `200`.
//! 5. `type: clock` in both `file` and `http` (`/dev/clock`) modes, advancing
//!    and resetting time + generating `replay.html` containing `chaos` and
//!    `clock` steps without error.
//! 6. Ephemeral chaos provider port (`port: None`) injected via `env_var` into
//!    a managed service started by `ServiceConfig.start`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

fn pick_free_port() -> u16 {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    listener.local_addr().unwrap().port()
}

fn is_port_open(port: u16) -> bool {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok()
}

// -----------------------------------------------------------------------------
// Minimal multi-threaded loopback HTTP test server
// -----------------------------------------------------------------------------

struct HttpTestServer {
    port: u16,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HttpTestServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str, &[(String, String)], &[u8]) -> (u16, Vec<(&'static str, String)>, String)
            + Send
            + Sync
            + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&shutdown);
        let handler = Arc::new(handler);

        let handle = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        let h = Arc::clone(&handler);
                        std::thread::spawn(move || {
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let Ok(reader_stream) = stream.try_clone() else {
                                return;
                            };
                            let mut reader = BufReader::new(reader_stream);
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

                            let (status, extra_headers, resp_body) =
                                h(&method, &path, &headers, &body);
                            let reason = match status {
                                200 => "OK",
                                201 => "Created",
                                400 => "Bad Request",
                                404 => "Not Found",
                                504 => "Gateway Timeout",
                                _ => "Status",
                            };
                            let mut raw = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                                resp_body.len()
                            );
                            for (hk, hv) in extra_headers {
                                raw.push_str(&format!("{hk}: {hv}\r\n"));
                            }
                            raw.push_str("\r\n");
                            raw.push_str(&resp_body);
                            let _ = stream.write_all(raw.as_bytes());
                            let _ = stream.flush();
                        });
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

fn run_anabasis_cli(config_path: &Path, spec_path: &Path, out_dir: &Path) -> (i32, Value, String) {
    let output = Command::new(ANABASIS_BIN)
        .args([
            "--config",
            config_path.to_str().unwrap(),
            "run",
            spec_path.to_str().unwrap(),
            "--out",
            out_dir.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run anabasis binary");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
        panic!("invalid JSON from anabasis run (exit {code}): {e}\nstdout:\n{stdout}\nstderr:\n{stderr}")
    });
    (code, parsed, stderr)
}

// -----------------------------------------------------------------------------
// 1. Normal mode: route returns JSON, chaos inspect checks count == 1 & saves field
// -----------------------------------------------------------------------------

#[test]
fn e2e_chaos_normal_route_inspect_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let app = HttpTestServer::start(|method, path, _, body| {
        if method == "POST" && path == "/echo" {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            return (200, vec![], json!({ "echoed": parsed }).to_string());
        }
        (404, vec![], json!({ "error": "not_found" }).to_string())
    });

    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
version: 2
services:
  app:
    url: http://127.0.0.1:{}
chaos_providers:
  - name: payment-gw
    env_var: PAYMENT_GATEWAY_URL
    routes:
      - method: POST
        path: /v1/transfers
        status: 201
        body:
          providerStatus: ACCEPTED
          channel: card
"#,
            app.port
        ),
    )
    .unwrap();

    let spec_path = dir.path().join("normal-chaos.yaml");
    std::fs::write(
        &spec_path,
        r#"
id: chaos-normal-inspect
title: Chaos provider responds normally and inspect saves request body field
source: fatia-11-e2e
steps:
  - type: http
    name: send payout directly to chaos provider
    provider: payment-gw
    method: POST
    path: /v1/transfers
    headers:
      authorization: "Bearer verify-secret-token"
    body:
      txId: "tx-normal-99"
      amount: 1500
    expect:
      status: 201
      body:
        - { path: providerStatus, equals: ACCEPTED }
        - { path: channel, equals: card }
  - type: chaos
    name: inspect recorded calls and save txId
    provider: payment-gw
    action: inspect
    expect:
      - { path: count, equals: 1 }
      - { path: calls.0.accepted, equals: true }
      - { path: calls.0.fault_applied, equals: normal }
      - { path: calls.0.responded_status, equals: 201 }
    save:
      captured_tx: calls.0.body.txId
  - type: http
    name: prove saved field from chaos inspect works in next step
    service: app
    method: POST
    path: /echo
    body:
      txId: "{{captured_tx}}"
    expect:
      status: 200
      body:
        - { path: echoed.txId, equals: "tx-normal-99" }
"#,
    )
    .unwrap();

    let out_dir = dir.path().join("out");
    let (code, res, stderr) = run_anabasis_cli(&cfg_path, &spec_path, &out_dir);
    assert_eq!(
        code, 0,
        "expected Pass (exit 0), res={res}, stderr={stderr}"
    );
    assert_eq!(res["outcome"], "pass");

    // Verify redaction in steps.jsonl: authorization header must never leak.
    let steps_text = std::fs::read_to_string(out_dir.join("steps.jsonl")).unwrap();
    assert!(
        !steps_text.contains("verify-secret-token"),
        "secret leaked into steps.jsonl:\n{steps_text}"
    );
    assert!(steps_text.contains("\"type\":\"chaos\""));
    assert!(out_dir.join("chaos-providers.json").exists());
}

// -----------------------------------------------------------------------------
// 2. TimeoutAfterAccept (SendAmbiguous): service gets timeout, provider
//    recorded accepted: true and delivered callback to service
// -----------------------------------------------------------------------------

#[test]
fn e2e_chaos_timeout_after_accept_send_ambiguous() {
    let dir = tempfile::tempdir().unwrap();
    let gw_port = pick_free_port();
    let webhooks: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let wh_clone = Arc::clone(&webhooks);

    let app = HttpTestServer::start(move |method, path, _, body| {
        if method == "POST" && path == "/payouts" {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            let tx_id = parsed["txId"].as_str().unwrap_or("unknown");
            // Call the chaos provider with a short timeout (120ms) while the provider holds 250ms.
            let agent = ureq::AgentBuilder::new()
                .timeout(Duration::from_millis(120))
                .build();
            let call_res = agent
                .post(&format!("http://127.0.0.1:{gw_port}/v1/send"))
                .send_json(json!({ "txId": tx_id, "amount": 4200 }));
            return match call_res {
                Ok(resp) => (
                    200,
                    vec![],
                    json!({ "outcome": "confirmed", "upstreamStatus": resp.status() }).to_string(),
                ),
                Err(ureq::Error::Status(code, _)) => (
                    502,
                    vec![],
                    json!({ "outcome": "rejected", "upstreamStatus": code }).to_string(),
                ),
                Err(ureq::Error::Transport(_)) => (
                    504,
                    vec![],
                    json!({ "outcome": "ambiguous", "txId": tx_id }).to_string(),
                ),
            };
        }
        if method == "POST" && path == "/webhooks/payout" {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            wh_clone.lock().unwrap().push(parsed);
            return (200, vec![], json!({ "ack": true }).to_string());
        }
        if method == "GET" && path == "/webhooks" {
            let events = wh_clone.lock().unwrap().clone();
            return (
                200,
                vec![],
                json!({ "count": events.len(), "events": events }).to_string(),
            );
        }
        (404, vec![], json!({ "error": "not_found" }).to_string())
    });

    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
version: 2
services:
  app:
    url: http://127.0.0.1:{}
"#,
            app.port
        ),
    )
    .unwrap();

    let spec_path = dir.path().join("send-ambiguous.yaml");
    std::fs::write(
        &spec_path,
        format!(
            r#"
id: send-ambiguous-e2e
title: TimeoutAfterAccept proves SendAmbiguous (service times out while provider accepts and sends webhook)
source: fatia-11-e2e
requires:
  chaos_providers:
    - name: bank-gw
      port: {gw_port}
      routes:
        - method: POST
          path: /v1/send
          status: 200
          body: {{ ok: true }}
steps:
  - type: chaos
    name: arm timeout_after_accept with confirmation callback
    provider: bank-gw
    action: set_fault
    fault:
      type: timeout_after_accept
      hold_ms: 250
      callback:
        service: app
        method: POST
        path: /webhooks/payout
        body:
          txId: "{{{{request.body.txId}}}}"
          status: SETTLED
          callIndex: "{{{{call_index}}}}"
  - type: http
    name: service calls gateway and receives ambiguous timeout
    service: app
    method: POST
    path: /payouts
    body:
      txId: "tx-ambig-77"
    expect:
      status: 504
      body:
        - {{ path: outcome, equals: ambiguous }}
        - {{ path: txId, equals: "tx-ambig-77" }}
  - type: chaos
    name: provider recorded accepted=true with no HTTP response sent
    provider: bank-gw
    action: inspect
    expect:
      - {{ path: count, equals: 1 }}
      - {{ path: calls.0.accepted, equals: true }}
      - {{ path: calls.0.fault_applied, equals: timeout_after_accept }}
      - {{ path: calls.0.responded_status, equals: null }}
  - type: http
    name: service received the settlement webhook proving payment executed
    service: app
    method: GET
    path: /webhooks
    expect:
      status: 200
      body:
        - {{ path: count, equals: 1 }}
        - {{ path: events.0.txId, equals: "tx-ambig-77" }}
        - {{ path: events.0.status, equals: SETTLED }}
        - {{ path: events.0.callIndex, equals: "1" }}
"#
        ),
    )
    .unwrap();

    let out_dir = dir.path().join("out");
    let (code, res, stderr) = run_anabasis_cli(&cfg_path, &spec_path, &out_dir);
    assert_eq!(
        code, 0,
        "expected Pass (exit 0), res={res}, stderr={stderr}"
    );
    assert_eq!(res["outcome"], "pass");
    assert!(
        !is_port_open(gw_port),
        "chaos provider port leaked after run"
    );
}

// -----------------------------------------------------------------------------
// 3. Duplicate (2x) and Reorder ([2, 1]) webhooks via deliver & flush
// -----------------------------------------------------------------------------

#[test]
fn e2e_chaos_duplicate_and_reorder_webhooks() {
    let dir = tempfile::tempdir().unwrap();
    let delivered_events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let ev_clone = Arc::clone(&delivered_events);

    let app = HttpTestServer::start(move |method, path, _, body| {
        if method == "POST" && path == "/webhooks" {
            let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            ev_clone.lock().unwrap().push(parsed);
            return (200, vec![], json!({ "ok": true }).to_string());
        }
        if method == "GET" && path == "/webhooks" {
            let events = ev_clone.lock().unwrap().clone();
            return (
                200,
                vec![],
                json!({ "count": events.len(), "events": events }).to_string(),
            );
        }
        (404, vec![], json!({ "error": "not_found" }).to_string())
    });

    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
version: 2
services:
  app:
    url: http://127.0.0.1:{}
chaos_providers:
  - name: webhook-gw
"#,
            app.port
        ),
    )
    .unwrap();

    let spec_path = dir.path().join("dup-reorder.yaml");
    std::fs::write(
        &spec_path,
        r#"
id: chaos-dup-and-reorder
title: Duplicate delivers 2x and Reorder buffer + flush delivers [2, 1]
source: fatia-11-e2e
steps:
  - type: chaos
    name: deliver duplicated webhook 2x
    provider: webhook-gw
    action: deliver
    callback:
      service: app
      method: POST
      path: /webhooks
      body:
        kind: duplicate
        eventId: evt-dup
    duplicate: 2
    delay_between_ms: 5
    expect:
      - { path: delivered, equals: 2 }
      - { path: deliveries.0.status, equals: 200 }
      - { path: deliveries.1.status, equals: 200 }
  - type: chaos
    name: arm reorder buffer (buffer_size 3)
    provider: webhook-gw
    action: set_fault
    fault:
      type: reorder
      buffer_size: 3
  - type: chaos
    name: enqueue webhook seq 1
    provider: webhook-gw
    action: deliver
    callback:
      service: app
      method: POST
      path: /webhooks
      body:
        kind: reordered
        seq: 1
    expect:
      - { path: delivered, equals: 0 }
      - { path: buffered, equals: 1 }
  - type: chaos
    name: enqueue webhook seq 2
    provider: webhook-gw
    action: deliver
    callback:
      service: app
      method: POST
      path: /webhooks
      body:
        kind: reordered
        seq: 2
    expect:
      - { path: delivered, equals: 0 }
      - { path: buffered, equals: 2 }
  - type: chaos
    name: flush reorder buffer in reverse order [2, 1]
    provider: webhook-gw
    action: flush
    expect:
      - { path: delivered, equals: 2 }
      - { path: buffered, equals: 0 }
  - type: http
    name: verify app observed 2x duplicate then [2, 1] reordered events
    service: app
    method: GET
    path: /webhooks
    expect:
      status: 200
      body:
        - { path: count, equals: 4 }
        - { path: events.0.eventId, equals: evt-dup }
        - { path: events.1.eventId, equals: evt-dup }
        - { path: events.2.seq, equals: 2 }
        - { path: events.3.seq, equals: 1 }
"#,
    )
    .unwrap();

    let out_dir = dir.path().join("out");
    let (code, res, stderr) = run_anabasis_cli(&cfg_path, &spec_path, &out_dir);
    assert_eq!(
        code, 0,
        "expected Pass (exit 0), res={res}, stderr={stderr}"
    );
    assert_eq!(res["outcome"], "pass");
}

// -----------------------------------------------------------------------------
// 4. Status (429 rate-limit) with for_calls: 1 -> 1st call 429, 2nd call 200
// -----------------------------------------------------------------------------

#[test]
fn e2e_chaos_status_429_for_calls_1_recovers_automatically() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        r#"
version: 2
chaos_providers:
  - name: rate-gw
    routes:
      - method: POST
        path: /v1/charge
        status: 200
        body:
          charged: true
"#,
    )
    .unwrap();

    let spec_path = dir.path().join("rate-limit.yaml");
    std::fs::write(
        &spec_path,
        r#"
id: chaos-rate-limit-for-calls
title: Status 429 with for_calls=1 rate-limits first call and restores 200 on second call
source: fatia-11-e2e
steps:
  - type: chaos
    name: inject 429 for 1 call
    provider: rate-gw
    action: set_fault
    route_path: /v1/charge
    for_calls: 1
    fault:
      type: status
      status: 429
      headers:
        retry-after: "1"
      body:
        error: too_many_requests
  - type: http
    name: first call hits 429 rate limit
    provider: rate-gw
    method: POST
    path: /v1/charge
    body: { attempt: 1 }
    expect:
      status: 429
      headers:
        - { path: retry-after, equals: "1" }
      body:
        - { path: error, equals: too_many_requests }
  - type: http
    name: second call automatically succeeds with 200
    provider: rate-gw
    method: POST
    path: /v1/charge
    body: { attempt: 2 }
    expect:
      status: 200
      body:
        - { path: charged, equals: true }
  - type: chaos
    name: inspect verifies fault_applied transition from status to normal
    provider: rate-gw
    action: inspect
    expect:
      - { path: count, equals: 2 }
      - { path: calls.0.fault_applied, equals: status }
      - { path: calls.0.responded_status, equals: 429 }
      - { path: calls.1.fault_applied, equals: normal }
      - { path: calls.1.responded_status, equals: 200 }
"#,
    )
    .unwrap();

    let out_dir = dir.path().join("out");
    let (code, res, stderr) = run_anabasis_cli(&cfg_path, &spec_path, &out_dir);
    assert_eq!(
        code, 0,
        "expected Pass (exit 0), res={res}, stderr={stderr}"
    );
    assert_eq!(res["outcome"], "pass");
}

// -----------------------------------------------------------------------------
// 5. type: clock in both file and http (/dev/clock) modes + replay.html generation
// -----------------------------------------------------------------------------

#[test]
fn e2e_clock_file_and_http_modes_with_replay_html() {
    // 5a: file clock mode
    {
        let dir = tempfile::tempdir().unwrap();
        let clock_file = dir.path().join("state/virtual-clock.json");
        let clock_file_for_srv = clock_file.clone();

        let app = HttpTestServer::start(move |method, path, _, _| {
            if method == "GET" && path == "/now" {
                let raw = std::fs::read_to_string(&clock_file_for_srv)
                    .unwrap_or_else(|_| r#"{"now_ms":0,"offset_s":0}"#.to_string());
                return (200, vec![], raw);
            }
            (404, vec![], json!({ "error": "not_found" }).to_string())
        });

        let cfg_path = dir.path().join("anabasis.yaml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
version: 2
services:
  app:
    url: http://127.0.0.1:{}
chaos_providers:
  - name: mock-gw
    routes:
      - path: /ping
        status: 200
        body: {{ pong: true }}
clock:
  kind: file
  path: state/virtual-clock.json
"#,
                app.port
            ),
        )
        .unwrap();

        let spec_path = dir.path().join("clock-file.yaml");
        std::fs::write(
            &spec_path,
            r#"
id: clock-file-e2e
title: File-backed virtual clock set, advance, and reset alongside chaos step
source: fatia-11-e2e
steps:
  - type: clock
    name: pin clock to deterministic epoch
    action:
      set:
        epoch_ms: 1700000000000
  - type: clock
    name: advance clock by 600s
    action:
      advance:
        seconds: 600
  - type: http
    name: verify service sees advanced timestamp
    service: app
    method: GET
    path: /now
    expect:
      status: 200
      body:
        - { path: now_ms, equals: 1700000600000 }
  - type: http
    name: ping chaos provider
    provider: mock-gw
    method: GET
    path: /ping
    expect:
      status: 200
  - type: chaos
    name: inspect chaos provider call
    provider: mock-gw
    action: inspect
    expect:
      - { path: count, equals: 1 }
  - type: clock
    name: reset file clock
    action: reset
  - type: http
    name: verify clock offset reset to 0
    service: app
    method: GET
    path: /now
    expect:
      status: 200
      body:
        - { path: offset_s, equals: 0 }
"#,
        )
        .unwrap();

        let out_dir = dir.path().join("out-file");
        let (code, res, stderr) = run_anabasis_cli(&cfg_path, &spec_path, &out_dir);
        assert_eq!(code, 0, "file clock failed: res={res}, stderr={stderr}");
        assert_eq!(res["outcome"], "pass");

        let html_path = out_dir.join("replay.html");
        let md_path = out_dir.join("replay.md");
        assert!(html_path.exists(), "replay.html not generated");
        assert!(md_path.exists(), "replay.md not generated");
        let html = std::fs::read_to_string(&html_path).unwrap();
        assert!(
            html.contains("\"type\":\"clock\""),
            "replay.html missing clock step"
        );
        assert!(
            html.contains("\"type\":\"chaos\""),
            "replay.html missing chaos step"
        );
    }

    // 5b: HTTP clock mode (/dev/clock)
    {
        let dir = tempfile::tempdir().unwrap();
        let offset_state = Arc::new(Mutex::new((0i64, Vec::<String>::new())));
        let state_clone = Arc::clone(&offset_state);

        let app = HttpTestServer::start(move |method, path, headers, body| {
            if path == "/dev/clock" {
                let auth_ok = headers
                    .iter()
                    .any(|(k, v)| k == "x-clock-token" && v == "qa-clock");
                if !auth_ok {
                    return (401, vec![], json!({ "error": "unauthorized" }).to_string());
                }
                let mut st = state_clone.lock().unwrap();
                if method == "POST" {
                    let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
                    let action = parsed["action"].as_str().unwrap_or("");
                    st.1.push(action.to_string());
                    if action == "advance" {
                        st.0 += parsed["seconds"].as_i64().unwrap_or(0);
                    }
                    return (
                        200,
                        vec![],
                        json!({ "ok": true, "offset_s": st.0 }).to_string(),
                    );
                }
                if method == "DELETE" {
                    st.0 = 0;
                    st.1.push("reset".to_string());
                    return (
                        200,
                        vec![],
                        json!({ "ok": true, "offset_s": 0 }).to_string(),
                    );
                }
            }
            if method == "GET" && path == "/clock-state" {
                let st = state_clone.lock().unwrap();
                return (
                    200,
                    vec![],
                    json!({ "offset_s": st.0, "ops": st.1 }).to_string(),
                );
            }
            (404, vec![], json!({ "error": "not_found" }).to_string())
        });

        let cfg_path = dir.path().join("anabasis.yaml");
        std::fs::write(
            &cfg_path,
            format!(
                r#"
version: 2
services:
  app:
    url: http://127.0.0.1:{}
clock:
  kind: http
  service: app
  path: /dev/clock
  header:
    name: x-clock-token
    value: qa-clock
"#,
                app.port
            ),
        )
        .unwrap();

        let spec_path = dir.path().join("clock-http.yaml");
        std::fs::write(
            &spec_path,
            r#"
id: clock-http-e2e
title: HTTP /dev/clock advances and resets virtual time and generates clean replay.html
source: fatia-11-e2e
steps:
  - type: clock
    name: advance virtual clock 120s
    action:
      advance:
        seconds: 120
  - type: http
    name: service reports offset 120s
    service: app
    method: GET
    path: /clock-state
    expect:
      status: 200
      body:
        - { path: offset_s, equals: 120 }
  - type: clock
    name: reset virtual clock via DELETE /dev/clock
    action: reset
  - type: http
    name: service reports offset reset to 0 and both ops logged
    service: app
    method: GET
    path: /clock-state
    expect:
      status: 200
      body:
        - { path: offset_s, equals: 0 }
        - { path: ops.0, equals: advance }
        - { path: ops.1, equals: reset }
"#,
        )
        .unwrap();

        let out_dir = dir.path().join("out-http");
        let (code, res, stderr) = run_anabasis_cli(&cfg_path, &spec_path, &out_dir);
        assert_eq!(code, 0, "http clock failed: res={res}, stderr={stderr}");
        assert_eq!(res["outcome"], "pass");

        let steps_text = std::fs::read_to_string(out_dir.join("steps.jsonl")).unwrap();
        assert!(
            !steps_text.contains("qa-clock"),
            "secret clock header leaked into steps.jsonl:\n{steps_text}"
        );
        let html = std::fs::read_to_string(out_dir.join("replay.html")).unwrap();
        assert!(html.contains("\"type\":\"clock\""));
    }
}

// -----------------------------------------------------------------------------
// 6. Ephemeral chaos_provider env_var injected into a managed service process
// -----------------------------------------------------------------------------

#[test]
fn e2e_chaos_provider_env_var_injected_into_managed_service() {
    let dir = tempfile::tempdir().unwrap();
    let svc_port = pick_free_port();

    let srv_script = dir.path().join("svc.mjs");
    std::fs::write(
        &srv_script,
        format!(
            r#"
import http from 'node:http';
const gwUrl = process.env.CHAOS_UPSTREAM_URL;
const srv = http.createServer(async (req, res) => {{
  if (req.url === '/health') {{
    res.writeHead(200, {{ 'content-type': 'application/json' }});
    res.end(JSON.stringify({{ ok: true }}));
    return;
  }}
  if (req.url === '/proxy-call') {{
    const upstream = await fetch(`${{gwUrl}}/v1/quote`);
    const data = await upstream.json();
    res.writeHead(upstream.status, {{ 'content-type': 'application/json' }});
    res.end(JSON.stringify({{ gwUrl, data }}));
    return;
  }}
  res.writeHead(404);
  res.end('not found');
}});
srv.listen({svc_port}, '127.0.0.1');
"#
        ),
    )
    .unwrap();

    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
version: 2
services:
  api:
    port: {svc_port}
    start: "node svc.mjs"
    healthcheck:
      path: /health
      status: 200
      timeout_s: 15
      interval_ms: 100
chaos_providers:
  - name: quote-gw
    env_var: CHAOS_UPSTREAM_URL
    routes:
      - method: GET
        path: /v1/quote
        status: 200
        body:
          rate: 515
"#,
        ),
    )
    .unwrap();

    let spec_path = dir.path().join("env-inject.yaml");
    std::fs::write(
        &spec_path,
        r#"
id: chaos-env-var-inject
title: Managed service receives ephemeral chaos provider URL via env_var
source: fatia-11-e2e
steps:
  - type: http
    name: service calls ephemeral chaos provider via injected env_var
    service: api
    method: GET
    path: /proxy-call
    expect:
      status: 200
      body:
        - { path: data.rate, equals: 515 }
        - { path: gwUrl, contains: "http://127.0.0.1:" }
  - type: chaos
    name: chaos provider observed the call from the managed service
    provider: quote-gw
    action: inspect
    expect:
      - { path: count, equals: 1 }
      - { path: calls.0.path, equals: /v1/quote }
"#,
    )
    .unwrap();

    let out_dir = dir.path().join("out");
    let (code, res, stderr) = run_anabasis_cli(&cfg_path, &spec_path, &out_dir);
    assert_eq!(
        code, 0,
        "expected Pass (exit 0), res={res}, stderr={stderr}"
    );
    assert_eq!(res["outcome"], "pass");
}
