//! End-to-end integration tests exercising `anabasis run` (CLI binary and library
//! API) against real loopback HTTP servers, real spawned fake providers, and a
//! real loopback RESP2 Redis server.

#[path = "support/http_server.rs"]
mod http_server;
#[path = "support/ports.rs"]
mod ports;

use std::collections::BTreeMap;
use std::io::{BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anabasis::redis::{Resp, read_resp};
use http_server::{HttpTestServer, is_port_open};
use serde_json::{Value, json};

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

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
        "/ok" => (200, json!({"status": "READY", "id": "item-1"}).to_string()),
        "/bad" => (500, json!({"message": "unexpected boom"}).to_string()),
        _ => (404, json!({"error": "not found"}).to_string()),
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

/// The service answers, and nobody can tell with which environment it runs.
#[cfg(target_os = "linux")]
#[test]
fn e2e_an_environment_that_nobody_saw_is_never_called_ready() {
    let app = HttpTestServer::start(|_, _, _, _| (200, "{}".to_string()));
    let run = |pid_file: Option<&str>, requires: &str| {
        let dir = tempfile::tempdir().unwrap();
        let mut service = format!("url: 'http://127.0.0.1:{}'", app.port);
        if let Some(pid) = pid_file {
            std::fs::write(dir.path().join("app.pid"), pid).unwrap();
            service.push_str(", pid_file: app.pid");
        }
        let config = dir.path().join("anabasis.yaml");
        let text = format!("version: 2\nservices: {{ app: {{ {service} }} }}\n");
        std::fs::write(&config, text).unwrap();
        let spec = dir.path().join("spec.yaml");
        let steps = "- { type: http, name: read, service: app, method: GET, path: /, \
                     role: proof, expect: { status: 200 } }";
        let text = format!("id: env\ntitle: env\nsource: e2e\n{requires}\nsteps:\n  {steps}\n");
        std::fs::write(&spec, text).unwrap();
        let out = dir.path().join("out");
        let (code, res, stderr) = run_cli(&config, &spec, &["--out", out.to_str().unwrap()]);
        let steps = std::fs::read_to_string(out.join("steps.jsonl")).unwrap_or(stderr);
        (code, res, steps)
    };
    let tenant = "requires: { env: { TENANT: qa } }";

    // The process is gone: whatever answers now is not what the file says.
    let mut gone = Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    for requires in [tenant, ""] {
        let (code, res, _) = run(Some(&gone.id().to_string()), requires);
        assert_eq!((code, &res["cause"]), (2, &json!("environment")), "{res}");
        let summary = res["summary"].as_str().unwrap();
        assert!(summary.contains("cannot be read"), "{summary}");
    }

    // Of somebody else: the first process of the machine. (For root, one without the variable.)
    let (code, res, _) = run(Some("1"), tenant);
    assert_eq!((code, &res["cause"]), (2, &json!("environment")), "{res}");

    // No process to look at: it runs, and says what nobody saw.
    for pid_file in [Some(""), None] {
        let (code, res, steps) = run(pid_file, tenant);
        assert_eq!(code, 0, "{res}");
        assert!(
            steps.contains("app: not verified: TENANT, the dead proxy"),
            "{steps}"
        );
        let warning = res["warning"].as_str().unwrap();
        assert!(warning.contains("TENANT: 'app'"), "{warning}");
    }
    let (code, res, steps) = run(None, "");
    assert_eq!((code, &res["warning"]), (0, &Value::Null), "{res}");
    assert!(
        steps.contains("app: not verified: the dead proxy"),
        "{steps}"
    );
}

/// The system hides the environment of a program with capabilities, or of one that asks for it, from
/// the user that started it. It was started here, with what the spec asks for: that is no reason to
/// refuse it, and there would be nothing to change in the configuration.
#[cfg(target_os = "linux")]
#[test]
fn e2e_a_service_started_here_that_hides_its_environment_still_runs() {
    let dir = tempfile::tempdir().unwrap();
    let port = ports::free_port();
    let server = "import ctypes, http.server\n\
                  PR_SET_DUMPABLE = 4\n\
                  ctypes.CDLL(None).prctl(PR_SET_DUMPABLE, 0)\n\
                  handler = http.server.SimpleHTTPRequestHandler\n\
                  http.server.HTTPServer(('127.0.0.1', PORT), handler).serve_forever()\n"
        .replace("PORT)", &format!("{port})"));
    std::fs::write(dir.path().join("server.py"), server).unwrap();
    let config = dir.path().join("anabasis.yaml");
    let service = format!("start: exec python3 server.py, port: {port}");
    let spec = dir.path().join("spec.yaml");
    std::fs::write(
        &spec,
        "id: hidden\ntitle: hidden\nsource: e2e\nrequires: { env: { TENANT: qa } }\nsteps:\n  \
         - { type: http, name: read, service: app, method: GET, path: /, role: proof, \
         expect: { status: 200 } }\n",
    )
    .unwrap();
    // Level 1, and Level 2 with a `pid_file`, which another check reads before the first step.
    for (level, more) in [("1", ""), ("2", "slots: { default: 1 }\n")] {
        let service = format!("{service}, pid_file: app-{level}.pid");
        let text = format!("version: 2\nservices: {{ app: {{ {service} }} }}\n{more}");
        std::fs::write(&config, text).unwrap();
        let out = dir.path().join(format!("out-{level}"));
        let (code, res, stderr) = run_cli(&config, &spec, &["--out", out.to_str().unwrap()]);
        assert_eq!(code, 0, "level {level}: {res} {stderr}");
        // Nothing is hidden from root.
        let steps = std::fs::read_to_string(out.join("steps.jsonl")).unwrap();
        let hidden = steps.contains("the system hides it");
        assert!(hidden || steps.contains("dead proxy confirmed"), "{steps}");
        assert_eq!(res["warning"].is_string(), hidden, "{res}");
    }
}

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
                (201, json!({"id": "res-777", "ip": xff}).to_string())
            } else {
                (
                    409,
                    json!({"existing": {"id": "res-777"}, "ip": xff}).to_string(),
                )
            }
        } else {
            (404, "{}".to_string())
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
                (200, json!({"state": "PENDING", "attempt": n}).to_string())
            } else {
                (200, json!({"state": "DONE", "attempt": n}).to_string())
            }
        } else {
            (404, "{}".to_string())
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
        (status, "{}".to_string())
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
                json!({"verified": true, "echo": v["code"]}).to_string(),
            )
        } else {
            (404, "{}".to_string())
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

    let api_port = ports::free_port();
    let prov_port = ports::free_port();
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

/// As `npm run` does: the process that has the port is not the one that `start` began.
#[cfg(target_os = "linux")]
#[test]
fn e2e_what_a_service_started_ends_with_it_and_not_before() {
    // One that ended has no command line, and its number may be of another process.
    let is_alive = |pid: &str, what: &str| {
        std::fs::read_to_string(format!("/proc/{pid}/cmdline"))
            .is_ok_and(|line| line.contains(what))
    };
    let level2 = "slots: { default: 1, max: 1 }\nlifecycle: { reuse_environment: true }\n";
    for (level, starts) in [("", 2), (level2, 1)] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let port = ports::free_port();
        std::fs::write(
            root.join("api.mjs"),
            "import http from 'node:http'; import fs from 'node:fs';\n\
             import { spawn } from 'node:child_process';\n\
             fs.appendFileSync('servers.txt', `${process.pid}\\n`);\n\
             const daemon = spawn('sleep', ['300'], { detached: true, stdio: 'ignore' });\n\
             daemon.unref(); fs.appendFileSync('daemons.txt', `${daemon.pid}\\n`);\n\
             http.createServer((_q, r) => r.end('ok')).listen(process.env.PORT, '127.0.0.1');\n",
        )
        .unwrap();
        let config = root.join("anabasis.yaml");
        let service = format!("port: {port}, start: 'node api.mjs & wait', pid_file: api.pid");
        let text = format!("version: 2\nservices: {{ api: {{ {service} }} }}\n{level}");
        std::fs::write(&config, text).unwrap();
        let specs = root.join("specs");
        std::fs::create_dir(&specs).unwrap();
        for id in ["one", "two"] {
            let steps = "- { type: http, name: read, service: api, method: GET, path: /, \
                         role: proof, expect: { status: 200 } }";
            let text = format!("id: {id}\ntitle: t\nsource: e2e\nsteps:\n  {steps}\n");
            std::fs::write(specs.join(format!("{id}.yaml")), text).unwrap();
        }
        let pids = |file: &str| {
            let pids = std::fs::read_to_string(root.join(file)).unwrap();
            pids.lines().map(str::to_string).collect::<Vec<_>>()
        };
        let servers = || pids("servers.txt");

        let out = root.join("out");
        let (code, res, stderr) = run_cli(&config, &specs, &["--out", out.to_str().unwrap()]);
        assert_eq!(code, 0, "{res}\n{stderr}");
        assert_eq!(servers().len(), starts, "a kept service is started once");
        assert!(!servers().iter().any(|pid| is_alive(pid, "api.mjs")));
        assert!(!is_port_open(port));

        // What a run that was cut short left behind. Level 2 stops it with `lifecycle.down`.
        if level.is_empty() {
            let mut left = Command::new("sh")
                .args(["-c", "node api.mjs & wait"])
                .current_dir(root)
                .env("PORT", port.to_string())
                .spawn()
                .unwrap();
            std::fs::write(root.join("api.pid"), left.id().to_string()).unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            while !is_port_open(port) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(is_port_open(port));
            let down = Command::new(ANABASIS_BIN)
                .args(["--config", config.to_str().unwrap(), "down"])
                .output()
                .unwrap();
            left.wait().unwrap();
            assert!(down.status.success(), "{down:?}");
            assert!(!is_alive(servers().last().unwrap(), "api.mjs"));
            assert!(!is_port_open(port));
        }

        // As the one of a build tool, which other terminals use too.
        let daemons = pids("daemons.txt");
        assert!(
            daemons.iter().all(|pid| is_alive(pid, "sleep")),
            "it opened a session of its own"
        );
        Command::new("kill")
            .arg("-9")
            .args(&daemons)
            .status()
            .unwrap();
    }
}

/// As one of another user: here nothing can be ended, because `down` finds no shell to ask.
#[cfg(target_os = "linux")]
#[test]
fn e2e_down_does_not_say_that_it_stopped_what_did_not_end() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("anabasis.yaml");
    let service = "url: 'http://127.0.0.1:1', pid_file: api.pid";
    std::fs::write(&config, format!("services: {{ api: {{ {service} }} }}\n")).unwrap();
    let pid_file = dir.path().join("api.pid");
    let mut api = Command::new("sleep").arg("60").spawn().unwrap();
    std::fs::write(&pid_file, api.id().to_string()).unwrap();

    let down = Command::new(ANABASIS_BIN)
        .args(["--config", config.to_str().unwrap(), "down"])
        .env("PATH", dir.path())
        .output()
        .unwrap();
    let is_there = api.try_wait().unwrap().is_none();
    api.kill().unwrap();
    api.wait().unwrap();

    let said = String::from_utf8_lossy(&down.stdout) + String::from_utf8_lossy(&down.stderr);
    assert!(is_there && down.status.success(), "{said}");
    let expected = format!("process {} did not end", api.id());
    assert!(said.contains(&expected), "{said}");
    assert!(!said.contains("stopped"), "{said}");
    assert!(pid_file.exists());
}

/// A provider runs in the folder of the evidence, and `--out` is from the folder of the command.
#[test]
fn a_provider_gets_the_whole_path_of_its_log() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
    write(
        "bank.py",
        r#"
import os, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
class S(BaseHTTPRequestHandler):
    def do_GET(self):
        for place in [sys.argv[2], os.environ['CALLS']]:
            with open(place, 'a') as log: log.write('{"path":"' + self.path + '"}\n')
        self.send_response(204)
        self.end_headers()
    def log_message(self, *a): pass
HTTPServer(('127.0.0.1', int(sys.argv[1])), S).serve_forever()
"#,
    );
    write(
        "anabasis.yaml",
        "version: 2\nservices:\n  api: { url: 'http://127.0.0.1:9' }\nproviders: { runtime: python3, search_paths: [.] }\n",
    );
    write(
        "asks.yaml",
        r#"
id: asks
title: asks
source: here
requires: { providers: [{ name: bank, script: bank.py, args: ["{port}", "{log}"], env: { CALLS: "{log}" } }] }
steps:
  - { type: http, name: bank, provider: bank, method: GET, path: /x, expect: { status: 204 } }
"#,
    );
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .args(["run", "asks.yaml", "--out", "out/one"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let says = [out.stdout, out.stderr].concat();
    let says = String::from_utf8_lossy(&says);
    assert_eq!(out.status.code(), Some(0), "{says}");
    let read = |name: &str| std::fs::read_to_string(dir.path().join("out/one").join(name)).unwrap();
    assert_eq!(
        read("provider-bank.log.jsonl"),
        "{\"path\":\"/x\"}\n".repeat(2)
    );
    // What is told of it is as before.
    let told: serde_json::Value = serde_json::from_str(&read("providers.json")).unwrap();
    assert_eq!(told[0]["log"], "out/one/provider-bank.log.jsonl");
}
