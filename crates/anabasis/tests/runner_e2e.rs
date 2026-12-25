//! End-to-end integration tests exercising `anabasis run` (CLI binary and library
//! API) against real loopback HTTP servers, real spawned fake providers, and a
//! real loopback RESP2 Redis server.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anabasis::redis::{Resp, read_resp};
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
        F: Fn(&str, &str, &[(String, String)], &[u8]) -> (u16, Vec<(&'static str, String)>, String)
            + Send
            + Sync
            + 'static,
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

                            let (status, extra_headers, resp_body) =
                                h(&method, &path, &headers, &body);
                            let reason = match status {
                                200 => "OK",
                                201 => "Created",
                                400 => "Bad Request",
                                404 => "Not Found",
                                409 => "Conflict",
                                500 => "Internal Server Error",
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
// Stateful in-memory loopback RESP2 Redis server
// -----------------------------------------------------------------------------

#[derive(Clone)]
enum RedisVal {
    Str(String),
    Hash(BTreeMap<String, String>),
}

struct StatefulFakeRedis {
    port: u16,
    commands: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StatefulFakeRedis {
    fn start(initial: Vec<(String, RedisVal)>) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let store: Arc<Mutex<BTreeMap<String, RedisVal>>> =
            Arc::new(Mutex::new(initial.into_iter().collect()));
        let commands = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));

        let store_c = store.clone();
        let cmd_c = commands.clone();
        let stop = shutdown.clone();

        let handle = std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        while let Ok(Resp::Array(Some(args))) = read_resp(&mut reader) {
                            let parts: Vec<String> =
                                args.iter().map(|a| a.as_text().unwrap().unwrap()).collect();
                            cmd_c.lock().unwrap().push(parts.join(" "));
                            let bulk = |s: &str| format!("${}\r\n{s}\r\n", s.len());
                            let mut db = store_c.lock().unwrap();
                            let reply = match (parts[0].as_str(), parts.get(1).map(String::as_str))
                            {
                                ("AUTH", _) => "+OK\r\n".to_string(),
                                ("FLUSHALL", _) => {
                                    db.clear();
                                    "+OK\r\n".to_string()
                                }
                                ("SET", Some(k)) => {
                                    let val = parts.get(2).cloned().unwrap_or_default();
                                    db.insert(k.to_string(), RedisVal::Str(val));
                                    "+OK\r\n".to_string()
                                }
                                ("HSET", Some(k)) => {
                                    let field = parts.get(2).cloned().unwrap_or_default();
                                    let val = parts.get(3).cloned().unwrap_or_default();
                                    let entry = db
                                        .entry(k.to_string())
                                        .or_insert_with(|| RedisVal::Hash(BTreeMap::new()));
                                    match entry {
                                        RedisVal::Hash(m) => {
                                            let is_new = m.insert(field, val).is_none();
                                            format!(":{}\r\n", usize::from(is_new))
                                        }
                                        _ => "-WRONGTYPE\r\n".to_string(),
                                    }
                                }
                                ("TYPE", Some(k)) => match db.get(k) {
                                    None => "+none\r\n".into(),
                                    Some(RedisVal::Str(_)) => "+string\r\n".into(),
                                    Some(RedisVal::Hash(_)) => "+hash\r\n".into(),
                                },
                                ("PTTL", _) => ":-1\r\n".into(),
                                ("GET", Some(k)) => match db.get(k) {
                                    Some(RedisVal::Str(s)) => bulk(s),
                                    _ => "$-1\r\n".into(),
                                },
                                ("HGETALL", Some(k)) => match db.get(k) {
                                    Some(RedisVal::Hash(m)) => {
                                        let mut r = format!("*{}\r\n", m.len() * 2);
                                        for (f, v) in m {
                                            r.push_str(&bulk(f));
                                            r.push_str(&bulk(v));
                                        }
                                        r
                                    }
                                    _ => "*0\r\n".into(),
                                },
                                ("HMGET", Some(k)) => {
                                    let mut r = format!("*{}\r\n", parts.len() - 2);
                                    for field in &parts[2..] {
                                        let v = match db.get(k) {
                                            Some(RedisVal::Hash(m)) => m.get(field),
                                            _ => None,
                                        };
                                        match v {
                                            Some(s) => r.push_str(&bulk(s)),
                                            None => r.push_str("$-1\r\n"),
                                        }
                                    }
                                    r
                                }
                                ("KEYS", Some(pat)) => {
                                    let prefix = pat.trim_end_matches('*');
                                    let matched: Vec<String> = db
                                        .keys()
                                        .filter(|k| k.starts_with(prefix))
                                        .cloned()
                                        .collect();
                                    let mut r = format!("*{}\r\n", matched.len());
                                    for k in matched {
                                        r.push_str(&bulk(&k));
                                    }
                                    r
                                }
                                ("DEL", _) => {
                                    let mut removed = 0usize;
                                    for k in &parts[1..] {
                                        if db.remove(k).is_some() {
                                            removed += 1;
                                        }
                                    }
                                    format!(":{removed}\r\n")
                                }
                                _ => "-ERR unknown command\r\n".into(),
                            };
                            drop(db);
                            if stream.write_all(reply.as_bytes()).is_err() {
                                break;
                            }
                        }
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
            commands,
            shutdown,
            handle: Some(handle),
        }
    }
}

impl Drop for StatefulFakeRedis {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn run_cli(config: &Path, spec: &Path, extra_args: &[&str]) -> (i32, Value, String) {
    let output = Command::new(ANABASIS_BIN)
        .arg("--config")
        .arg(config)
        .arg("run")
        .arg(spec)
        .args(extra_args)
        .output()
        .expect("spawn anabasis CLI");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let parsed = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (code, parsed, stderr)
}

// -----------------------------------------------------------------------------
// 1. CLI Exit Codes: Pass (0), Fail on proof (1), Inconclusive on setup (2),
//    and --sha refusal (3)
// -----------------------------------------------------------------------------

#[test]
fn cli_run_maps_pass_fail_inconclusive_and_sha_exit_codes() {
    let srv = HttpTestServer::start(|_method, path, _headers, _body| match path {
        "/ok" => (
            200,
            vec![],
            json!({"status": "READY", "id": "item-1"}).to_string(),
        ),
        "/bad" => (
            500,
            vec![],
            json!({"message": "unexpected boom"}).to_string(),
        ),
        _ => (404, vec![], json!({"error": "not found"}).to_string()),
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "version: 2\nservices:\n  api: {{ url: \"http://127.0.0.1:{}\" }}\n",
            srv.port
        ),
    )
    .unwrap();

    // Pass -> exit 0
    let pass_spec = dir.path().join("pass.yaml");
    std::fs::write(
        &pass_spec,
        r#"
id: pass-case
title: Service responds 200 READY
source: e2e-test
steps:
  - type: http
    name: check ready
    service: api
    method: GET
    path: /ok
    expect:
      status: 200
      body:
        - { path: status, equals: READY }
"#,
    )
    .unwrap();
    let out_dir = dir.path().join("out-pass");
    let (code, json_out, stderr) =
        run_cli(&cfg_path, &pass_spec, &["--out", out_dir.to_str().unwrap()]);
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_out}");
    assert_eq!(json_out["outcome"], "pass");
    assert_eq!(json_out["forged_ip"], false);
    assert!(json_out["evidence_dir"].as_str().is_some());
    assert!(json_out["steps_dir"].as_str().is_some());
    assert!(json_out["proofs"]["check ready"].as_str().is_some());
    assert!(out_dir.join("steps.jsonl").exists());

    // Fail on proof -> exit 1
    let fail_spec = dir.path().join("fail.yaml");
    std::fs::write(
        &fail_spec,
        r#"
id: fail-case
title: Proof step mismatch yields exit 1
source: e2e-test
steps:
  - type: http
    name: check status
    role: proof
    service: api
    method: GET
    path: /bad
    expect:
      status: 200
"#,
    )
    .unwrap();
    let (code, json_out, stderr) = run_cli(&cfg_path, &fail_spec, &[]);
    assert_eq!(code, 1, "stderr: {stderr}, out: {json_out}");
    assert_eq!(json_out["outcome"], "fail");
    assert!(
        json_out["summary"]
            .as_str()
            .unwrap()
            .contains("unexpected boom")
    );

    // Inconclusive on setup mismatch -> exit 2
    let setup_spec = dir.path().join("setup-fail.yaml");
    std::fs::write(
        &setup_spec,
        r#"
id: setup-inconclusive
title: Setup step mismatch yields exit 2
source: e2e-test
steps:
  - type: http
    name: seed precondition
    role: setup
    service: api
    method: GET
    path: /bad
    expect:
      status: 200
  - type: http
    name: unreachable proof
    role: proof
    service: api
    method: GET
    path: /ok
    expect:
      status: 200
"#,
    )
    .unwrap();
    let (code, json_out, stderr) = run_cli(&cfg_path, &setup_spec, &[]);
    assert_eq!(code, 2, "stderr: {stderr}, out: {json_out}");
    assert_eq!(json_out["outcome"], "inconclusive");

    // --sha without Level 2 -> exit 3 with clear message
    let (code, _, stderr) = run_cli(&cfg_path, &pass_spec, &["--sha", "HEAD"]);
    assert_eq!(code, 3);
    assert!(
        stderr.contains("Level 2") || stderr.contains("Slice 3"),
        "expected Level 2 message, got: {stderr}"
    );
}

// -----------------------------------------------------------------------------
// 2. http_concurrent with barrier + cross-group save + forged_ip notice
// -----------------------------------------------------------------------------

#[test]
fn e2e_http_concurrent_barrier_cross_group_save_and_forged_ip() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let seq = Arc::new(AtomicUsize::new(0));
    let active_c = active.clone();
    let peak_c = peak.clone();
    let seq_c = seq.clone();

    let srv = HttpTestServer::start(move |method, path, headers, _body| {
        if method == "POST" && path == "/reserve" {
            let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
            peak_c.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(250));
            active_c.fetch_sub(1, Ordering::SeqCst);

            let idx = seq_c.fetch_add(1, Ordering::SeqCst);
            let xff = headers
                .iter()
                .find(|(k, _)| k == "x-forwarded-for")
                .map(|(_, v)| v.clone())
                .unwrap_or_default();
            if idx == 0 {
                (201, vec![], json!({"id": "res-777", "ip": xff}).to_string())
            } else {
                (
                    409,
                    vec![],
                    json!({"existing": {"id": "res-777"}, "ip": xff}).to_string(),
                )
            }
        } else {
            (404, vec![], "{}".to_string())
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "version: 2\nservices:\n  api: {{ url: \"http://127.0.0.1:{}\" }}\n",
            srv.port
        ),
    )
    .unwrap();

    let spec_path = dir.path().join("race.yaml");
    std::fs::write(
        &spec_path,
        r#"
id: concurrent-reserve
title: Barrier fires 3 concurrent requests and shares saved var across response groups
source: e2e-test
requires:
  forge_origin_ip: true
steps:
  - type: http_concurrent
    name: race three reservations
    requests:
      - { service: api, method: POST, path: /reserve, headers: { x-forwarded-for: "198.51.100.10" } }
      - { service: api, method: POST, path: /reserve, headers: { x-forwarded-for: "198.51.100.10" } }
      - { service: api, method: POST, path: /reserve, headers: { x-forwarded-for: "198.51.100.10" } }
    expect:
      status: { one_of: [201, 409] }
      counts: { 201: 1, 409: 2 }
      body:
        - { path: ip, equals: "198.51.100.10" }
      responses:
        - status: 201
          body: [{ path: id, exists: true }]
          count: 1
          save: { winner_id: id }
        - status: 409
          body: [{ path: existing.id, equals: "{{winner_id}}" }]
          count: 2
"#,
    )
    .unwrap();

    let (code, json_out, stderr) = run_cli(&cfg_path, &spec_path, &[]);
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_out}");
    assert_eq!(json_out["outcome"], "pass");
    assert_eq!(json_out["forged_ip"], true);
    assert!(
        json_out["summary"]
            .as_str()
            .unwrap()
            .contains("Origin IP forged"),
        "{}",
        json_out["summary"]
    );
    assert_eq!(
        peak.load(Ordering::SeqCst),
        3,
        "all 3 concurrent requests should overlap on server"
    );
}

// -----------------------------------------------------------------------------
// 3. wait_until polling until condition passes
// -----------------------------------------------------------------------------

#[test]
fn e2e_wait_until_retries_until_match() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = calls.clone();
    let srv = HttpTestServer::start(move |_method, path, _headers, _body| {
        if path == "/job" {
            let n = calls_c.fetch_add(1, Ordering::SeqCst) + 1;
            if n < 3 {
                (
                    200,
                    vec![],
                    json!({"state": "PENDING", "attempt": n}).to_string(),
                )
            } else {
                (
                    200,
                    vec![],
                    json!({"state": "DONE", "attempt": n}).to_string(),
                )
            }
        } else {
            (404, vec![], "{}".to_string())
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            "version: 2\nservices:\n  api: {{ url: \"http://127.0.0.1:{}\" }}\n",
            srv.port
        ),
    )
    .unwrap();

    let spec_path = dir.path().join("wait.yaml");
    std::fs::write(
        &spec_path,
        r#"
id: wait-job
title: Wait until job finishes on 3rd attempt
source: e2e-test
steps:
  - type: wait_until
    name: wait for job completion
    timeout_s: 10
    interval_s: 1
    step:
      type: http
      name: poll job
      service: api
      method: GET
      path: /job
      expect:
        status: 200
        body:
          - { path: state, equals: DONE }
"#,
    )
    .unwrap();

    let (code, json_out, stderr) = run_cli(&cfg_path, &spec_path, &[]);
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_out}");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(
        json_out["proofs"]["wait for job completion"]
            .as_str()
            .unwrap()
            .contains("attempt 3")
    );
}

#[test]
fn e2e_http_rate_limit_keeps_each_route_under_the_limit_of_the_service() {
    // Three requests to one route in any 400 ms, as the server sees them arrive.
    let served: Arc<Mutex<BTreeMap<String, Vec<Instant>>>> = Arc::default();
    let served_c = served.clone();
    let srv = HttpTestServer::start(move |_method, path, _headers, _body| {
        let route = path.split('/').nth(1).unwrap_or_default().to_string();
        let now = Instant::now();
        let mut served = served_c.lock().unwrap();
        let times = served.entry(route).or_default();
        times.push(now);
        let recent = times
            .iter()
            .filter(|t| now - **t < Duration::from_millis(400));
        let status = if recent.count() > 3 { 429 } else { 200 };
        (status, vec![], "{}".to_string())
    });

    let dir = tempfile::tempdir().unwrap();
    let get = |path: &str| {
        format!(
            "  - {{ type: http, name: get {path}, service: api, method: GET, path: {path}, expect: {{ status: 200 }} }}\n"
        )
    };
    let mut steps: String = (1..=5)
        .map(|n| {
            get(&format!(
                "/orders/{}",
                ["1", "none", "not-an-id", "4", "x"][n - 1]
            ))
        })
        .collect();
    steps.push_str(
        "  - type: http_concurrent\n    name: a pair at once\n    requests:\n      - { service: api, method: GET, path: /orders/6 }\n      - { service: api, method: GET, path: /orders/7 }\n    expect: { status: 200, counts: { 200: 2 } }\n",
    );
    steps.push_str(&get("/wallets"));
    let spec_path = dir.path().join("limit.yaml");
    std::fs::write(
        &spec_path,
        format!("id: limited\ntitle: Many requests\nsource: e2e-test\nsteps:\n{steps}"),
    )
    .unwrap();

    let run = |limit: &str| {
        served.lock().unwrap().clear();
        let cfg_path = dir.path().join("anabasis.yaml");
        let url = format!("http://127.0.0.1:{}", srv.port);
        std::fs::write(
            &cfg_path,
            format!("version: 2\n{limit}services:\n  api: {{ url: \"{url}\" }}\n"),
        )
        .unwrap();
        run_cli(&cfg_path, &spec_path, &[])
    };

    let (code, _, _) = run("");
    assert_eq!(code, 1, "the fourth request is refused without the limit");

    std::thread::sleep(Duration::from_millis(400));
    let (code, out, stderr) = run("http_rate_limit: { max: 3, per_ms: 400 }\n");
    assert_eq!(code, 0, "stderr: {stderr}, out: {out}");
    let served = served.lock().unwrap();
    assert_eq!(served["orders"].len(), 7);
    // The other route had room: it did not wait for the window of the first.
    assert!(served["wallets"][0] - served["orders"][6] < Duration::from_millis(300));
}

// -----------------------------------------------------------------------------
// 4. Redis + RedisWrite + secret redaction across steps.jsonl
// -----------------------------------------------------------------------------

#[test]
fn e2e_redis_seed_read_write_and_full_secret_redaction() {
    let redis_srv = StatefulFakeRedis::start(vec![(
        "bull:mail-queue:12".to_string(),
        RedisVal::Hash(BTreeMap::from([
            ("name".into(), "send".into()),
            (
                "data".into(),
                json!({"to": "alice@example.test", "link": "https://app.test/verify#otp-918273"})
                    .to_string(),
            ),
            ("atm".into(), "1".into()),
        ])),
    )]);

    let seen_code = Arc::new(Mutex::new(String::new()));
    let seen_c = seen_code.clone();
    let http_srv = HttpTestServer::start(move |_method, path, _headers, body| {
        if path == "/verify" {
            let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
            *seen_c.lock().unwrap() = v["code"].as_str().unwrap_or_default().to_string();
            (
                200,
                vec![],
                json!({"verified": true, "echo": v["code"]}).to_string(),
            )
        } else {
            (404, vec![], "{}".to_string())
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
version: 2
services:
  api: {{ url: "http://127.0.0.1:{}" }}
redis:
  host: 127.0.0.1
  port: {}
  flush_on_reset: false
"#,
            http_srv.port, redis_srv.port
        ),
    )
    .unwrap();

    let spec_path = dir.path().join("redis-flow.yaml");
    std::fs::write(
        &spec_path,
        r##"
id: redis-e2e
title: Redis seed, read, write, and BullMQ extraction never leak secrets
source: e2e-test
requires:
  redis:
    - { key: "mfa:alice", value: "654321", ttl_s: 60 }
steps:
  - type: redis
    name: read mfa code
    role: setup
    key: "mfa:alice"
    expect:
      - { path: exists, equals: true }
      - { path: kind, equals: string }
    save:
      mfa_code: value
  - type: redis
    name: extract invite token from bullmq
    role: setup
    queue: mail-queue
    filter:
      - { path: data.to, equals: "alice@example.test" }
    expect:
      - { path: count, equals: 1 }
    save:
      invite_tok: { path: "jobs.0.data.link", regex: "#(.+)$" }
  - type: http
    name: submit mfa code
    service: api
    method: POST
    path: /verify
    body: { code: "{{mfa_code}}", invite: "{{invite_tok}}" }
    expect:
      status: 200
      body:
        - { path: verified, equals: true }
  - type: redis_write
    name: set lock key
    role: setup
    set: { key: "lock:alice:1", value: "locked", ttl_ms: 10000 }
  - type: redis_write
    name: update hash field
    role: setup
    hset: { key: "profile:alice", field: "attempts", value: "0" }
  - type: redis_write
    name: clear lock pattern
    role: setup
    delete_pattern: "lock:alice:*"
    deleted: 1
  - type: redis
    name: verify lock removed
    key: "lock:alice:1"
    expect:
      - { path: exists, equals: false }
"##,
    )
    .unwrap();

    let out_dir = dir.path().join("out-redis");
    let (code, json_out, stderr) =
        run_cli(&cfg_path, &spec_path, &["--out", out_dir.to_str().unwrap()]);
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_out}");
    assert_eq!(*seen_code.lock().unwrap(), "654321");

    // Neither the MFA code nor the extracted BullMQ invite token may appear anywhere in steps.jsonl!
    let steps_txt = std::fs::read_to_string(out_dir.join("steps.jsonl")).unwrap();
    assert!(
        !steps_txt.contains("654321"),
        "MFA code leaked:\n{steps_txt}"
    );
    assert!(
        !steps_txt.contains("otp-918273"),
        "BullMQ token leaked:\n{steps_txt}"
    );
    assert!(steps_txt.contains("<redacted>"), "{steps_txt}");
    assert!(
        redis_srv
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.starts_with("HSET profile:alice attempts 0"))
    );
}

// -----------------------------------------------------------------------------
// 5. Level 1 ServiceConfig.start + healthcheck + fake provider + log step + reset
// -----------------------------------------------------------------------------

#[test]
fn e2e_level1_managed_service_start_healthcheck_provider_and_log_step() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("providers")).unwrap();
    std::fs::create_dir_all(root.join("srv")).unwrap();

    // Fake provider script that serves a quote endpoint on 127.0.0.1:<port>
    std::fs::write(
        root.join("providers/pricing.mjs"),
        r#"
import http from 'node:http';
const port = Number(process.env.PORT);
http.createServer((req, res) => {
  res.writeHead(200, { 'content-type': 'application/json' });
  res.end(JSON.stringify({ provider: 'pricing-mock', price: 4200, path: req.url }));
}).listen(port, '127.0.0.1');
"#,
    )
    .unwrap();

    // Real managed HTTP service started by ServiceConfig.start:
    // - serves /health -> 200
    // - serves /quote -> proxies to process.env.PRICING_URL and logs an audit line
    std::fs::write(
        root.join("srv/api.mjs"),
        r#"
import http from 'node:http';
const port = Number(process.env.PORT);
const pricingUrl = process.env.PRICING_URL;
const flag = process.env.FEATURE_FAST;
http.createServer(async (req, res) => {
  if (req.url === '/health') {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ ok: true }));
    return;
  }
  if (req.url === '/quote') {
    const upstream = await fetch(`${pricingUrl}/rate`, { redirect: 'manual' });
    const data = await upstream.json();
    console.log(JSON.stringify({ event: 'quote_served', price: data.price, flag }));
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ total: data.price, flag, upstream: data.provider }));
    return;
  }
  res.writeHead(404);
  res.end('{}');
}).listen(port, '127.0.0.1');
"#,
    )
    .unwrap();

    let api_port = pick_free_port();
    let prov_port = pick_free_port();
    let reset_marker = root.join("reset-ran.txt");
    let reset_cmd = if cfg!(windows) {
        "echo ok > reset-ran.txt"
    } else {
        "printf ok > reset-ran.txt"
    };

    let cfg_path = root.join("anabasis.yaml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
version: 2
services:
  api:
    port: {api_port}
    start: "node srv/api.mjs"
    log_file: "logs/api.log"
    healthcheck:
      path: /health
      status: 200
      timeout_s: 15
      interval_ms: 100
reset: "{reset_cmd}"
providers:
  search_paths: ["providers"]
  port_base: {prov_port}
  max_per_run: 4
  runtime: node
"#
        ),
    )
    .unwrap();

    let spec_path = root.join("managed.yaml");
    std::fs::write(
        &spec_path,
        r#"
id: managed-service-and-provider
title: Managed service starts, passes healthcheck, calls fake provider, and writes log
source: e2e-test
requires:
  services: [api]
  flags:
    FEATURE_FAST: "true"
  providers:
    - name: pricing
      script: pricing.mjs
      env:
        PORT: "{port}"
      env_var: PRICING_URL
steps:
  - type: http
    name: query pricing provider directly
    role: setup
    provider: pricing
    method: GET
    path: /direct
    expect:
      status: 200
      body:
        - { path: provider, equals: pricing-mock }
  - type: http
    name: call managed api backed by fake provider
    service: api
    method: GET
    path: /quote
    expect:
      status: 200
      body:
        - { path: total, equals: 4200 }
        - { path: flag, equals: "true" }
        - { path: upstream, equals: pricing-mock }
  - type: log
    name: audit event written to api log
    service: api
    contains: "quote_served"
"#,
    )
    .unwrap();

    let out_dir = root.join("out-managed");
    let (code, json_out, stderr) =
        run_cli(&cfg_path, &spec_path, &["--out", out_dir.to_str().unwrap()]);
    assert_eq!(code, 0, "stderr: {stderr}, out: {json_out}");
    assert_eq!(json_out["outcome"], "pass");
    assert!(reset_marker.exists(), "Level 1 reset command did not run");
    assert!(out_dir.join("providers.json").exists());

    // After `anabasis run` exits, both the managed service and the fake provider must be stopped.
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        !is_port_open(api_port),
        "managed service port {api_port} leaked after exit"
    );
    assert!(
        !is_port_open(prov_port),
        "fake provider port {prov_port} leaked after exit"
    );
}
