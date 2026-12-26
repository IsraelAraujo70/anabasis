use std::collections::BTreeMap;
use std::io::BufReader;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::EnvGuardConfig;
use crate::spec::HttpMethod;

use super::proxy::{read_http_request, write_http_response};
use super::*;
use crate::provider::is_port_busy;

struct EchoCallbackServer {
    port: u16,
    received: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl EchoCallbackServer {
    fn start() -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let r_clone = Arc::clone(&received);
        let s_clone = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            while !s_clone.load(Ordering::SeqCst) {
                if let Ok((stream, _)) = listener.accept() {
                    if s_clone.load(Ordering::SeqCst) {
                        break;
                    }
                    let mut write_s = stream.try_clone().unwrap();
                    let mut reader = BufReader::new(stream);
                    if let Some(req) = read_http_request(&mut reader) {
                        r_clone.lock().unwrap().push(json!({
                            "method": req.method,
                            "path": req.path,
                            "headers": req.headers,
                            "body": req.body,
                        }));
                        let _ = write_http_response(
                            &mut write_s,
                            200,
                            &[("Content-Type".into(), "application/json".into())],
                            br#"{"received":true}"#,
                        );
                    }
                }
            }
        });
        Self {
            port,
            received,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for EchoCallbackServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[test]
fn normal_route_and_drop_cleanup_leave_zero_open_ports() {
    let cfg = ChaosProviderConfig {
        name: "payment-gw".into(),
        env_var: Some("PAYMENT_GATEWAY_URL".into()),
        port: None,
        routes: vec![ChaosRoute {
            method: Some(HttpMethod::Post),
            path: "/v1/transfers/*".into(),
            status: 201,
            headers: BTreeMap::from([("x-gw".into(), "chaos".into())]),
            body: Some(json!({ "ok": true, "provider": "payment-gw" })),
            body_text: None,
        }],
    };

    let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
    let handles = running.handles();
    let gw = &handles["payment-gw"];
    let port = gw.port();
    assert!(port > 0);
    assert_eq!(
        running
            .env_vars()
            .get("PAYMENT_GATEWAY_URL")
            .map(String::as_str),
        Some(gw.url())
    );

    let resp = ureq::post(&format!("{}/v1/transfers/tx-1", gw.url()))
        .set("authorization", "Bearer secret-jwt-token")
        .send_json(json!({ "amount": 500, "txId": "tx-1" }))
        .unwrap();
    assert_eq!(resp.status(), 201);
    assert_eq!(resp.header("x-gw"), Some("chaos"));
    let json_body: Value = resp.into_json().unwrap();
    assert_eq!(json_body["ok"], true);

    let inspected = gw.inspect_redacted(&[]);
    assert_eq!(inspected["count"], 1);
    assert_eq!(inspected["calls"][0]["index"], 1);
    assert_eq!(inspected["calls"][0]["accepted"], true);
    assert_eq!(inspected["calls"][0]["responded_status"], 201);
    assert_eq!(inspected["calls"][0]["body"]["txId"], "tx-1");
    assert_eq!(
        inspected["calls"][0]["headers"]["authorization"],
        "<redacted>"
    );

    drop(running);
    assert!(!is_port_busy(port), "chaos port stayed bound after drop");
}

#[test]
fn status_fault_respects_skip_calls_and_for_calls() {
    let cfg = ChaosProviderConfig {
        name: "rate-gw".into(),
        env_var: None,
        port: None,
        routes: vec![ChaosRoute {
            method: None,
            path: "/pay".into(),
            status: 200,
            headers: BTreeMap::new(),
            body: Some(json!({ "ok": true })),
            body_text: None,
        }],
    };
    let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
    let gw = &running.handles()["rate-gw"];
    gw.set_fault(
        ChaosFault::Status {
            status: 429,
            body: Some(json!({ "error": "rate_limit" })),
            body_text: None,
            headers: BTreeMap::from([("retry-after".into(), "1".into())]),
        },
        Some("/pay".into()),
        1,
        Some(1),
    )
    .unwrap();

    let call_status = |url: &str| match ureq::post(url).call() {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r.status(),
        Err(e) => panic!("unexpected transport error: {e}"),
    };

    let url = format!("{}/pay", gw.url());
    assert_eq!(call_status(&url), 200); // skipped
    assert_eq!(call_status(&url), 429); // fault applied (for_calls: 1)
    assert_eq!(call_status(&url), 200); // automatically restored to normal
}

#[test]
fn timeout_after_accept_fires_callback_and_closes_without_response() {
    let cb_srv = EchoCallbackServer::start();

    let cfg = ChaosProviderConfig {
        name: "ambig-gw".into(),
        env_var: None,
        port: None,
        routes: vec![ChaosRoute {
            method: Some(HttpMethod::Post),
            path: "/payout".into(),
            status: 200,
            headers: BTreeMap::new(),
            body: Some(json!({ "ok": true })),
            body_text: None,
        }],
    };
    let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
    running.set_service_urls(&BTreeMap::from([(
        "app".into(),
        format!("http://127.0.0.1:{}", cb_srv.port),
    )]));
    let gw = &running.handles()["ambig-gw"];
    gw.set_fault(
        ChaosFault::TimeoutAfterAccept {
            hold_ms: 80,
            callback: Some(ChaosCallback {
                service: "app".into(),
                method: HttpMethod::Post,
                path: "/webhooks/{{request.body.txId}}".into(),
                headers: BTreeMap::from([("x-call".into(), "{{call_index}}".into())]),
                body: Some(json!({
                    "txId": "{{request.body.txId}}",
                    "status": "CONFIRMED",
                    "seq": "{{call_index}}",
                })),
                body_text: None,
            }),
        },
        None,
        0,
        None,
    )
    .unwrap();

    let err = ureq::post(&format!("{}/payout", gw.url()))
        .send_json(json!({ "txId": "tx-ambig-42" }))
        .unwrap_err();
    assert!(
        matches!(err, ureq::Error::Transport(_)),
        "expected transport close error, got {err:?}"
    );

    let calls = gw.calls();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].accepted);
    assert_eq!(calls[0].fault_applied, "timeout_after_accept");
    assert_eq!(calls[0].responded_status, None);

    let cbs = cb_srv.received.lock().unwrap();
    assert_eq!(cbs.len(), 1);
    assert_eq!(cbs[0]["path"], "/webhooks/tx-ambig-42");
    assert_eq!(cbs[0]["body"]["txId"], "tx-ambig-42");
    assert_eq!(cbs[0]["body"]["seq"], "1");
    assert_eq!(cbs[0]["headers"]["x-call"], "1");
}

/// A provider whose fault sends `path` and `body`, made from a request, twice.
fn gateway_that_calls_back(path: &str, body: Option<Value>) -> RunningChaosProviders {
    let cfg = ChaosProviderConfig {
        name: "gw".into(),
        env_var: None,
        port: None,
        routes: vec![],
    };
    let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
    let fault = ChaosFault::Duplicate {
        times: 2,
        delay_between_ms: None,
        callback: ChaosCallback {
            service: "app".into(),
            method: HttpMethod::Post,
            path: path.into(),
            headers: BTreeMap::new(),
            body,
            body_text: None,
        },
    };
    running.handles()["gw"]
        .set_fault(fault, None, 0, None)
        .unwrap();
    running
}

#[test]
fn the_reason_of_a_callback_not_sent_has_nothing_of_the_request() {
    let running = gateway_that_calls_back("/hook/{{request.body.key}}", None);
    let gw = &running.handles()["gw"];
    let _ = ureq::post(&format!("{}/pay", gw.url())).send_json(json!({ "key": "hunter2\n" }));
    let why = gw.callback_error().unwrap();
    assert!(
        why.contains("control chars") && !why.contains("hunter2"),
        "{why}"
    );
}

#[test]
fn whoever_sees_the_call_sees_that_its_callback_was_not_sent() {
    // It takes a while to find that the last one is missing.
    let mut body = vec![json!("x"); 50_000];
    body.push(json!("{{request.body.id}}"));
    let running = gateway_that_calls_back("/hook", Some(Value::Array(body)));
    let gw = running.handles()["gw"].clone();
    let url = format!("{}/pay", gw.url());
    let service = std::thread::spawn(move || ureq::post(&url).send_json(json!({})).is_ok());
    while gw.calls().is_empty() {
        std::thread::yield_now();
    }
    assert!(gw.callback_error().is_some());
    let _ = service.join();
}

#[test]
fn drop_closes_immediately_with_accepted_false() {
    let cfg = ChaosProviderConfig {
        name: "drop-gw".into(),
        env_var: None,
        port: None,
        routes: vec![],
    };
    let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
    let gw = &running.handles()["drop-gw"];
    gw.set_fault(ChaosFault::Drop, None, 0, None).unwrap();

    let err = ureq::get(&format!("{}/any", gw.url())).call().unwrap_err();
    assert!(matches!(err, ureq::Error::Transport(_)));
    let calls = gw.calls();
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].accepted);
    assert_eq!(calls[0].fault_applied, "drop");
    assert_eq!(calls[0].responded_status, None);
}

#[test]
fn duplicate_and_reorder_deliver_expected_sequences() {
    let cb_srv = EchoCallbackServer::start();

    let cfg = ChaosProviderConfig {
        name: "hook-gw".into(),
        env_var: None,
        port: None,
        routes: vec![],
    };
    let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
    running.set_service_urls(&BTreeMap::from([(
        "app".into(),
        format!("http://127.0.0.1:{}", cb_srv.port),
    )]));
    let gw = &running.handles()["hook-gw"];

    // Duplicate 2x via manual deliver
    let dup_cb = ChaosCallback {
        service: "app".into(),
        method: HttpMethod::Post,
        path: "/hook".into(),
        headers: BTreeMap::new(),
        body: Some(json!({ "kind": "dup", "id": "d1" })),
        body_text: None,
    };
    let sum = gw
        .deliver(&[dup_cb], Some(2), Some(5), false, None)
        .unwrap();
    assert_eq!(sum.delivered, 2);

    // Stateful Reorder buffer (buffer_size: 3, flush after 2) -> reverse order [2, 1]
    gw.set_fault(
        ChaosFault::Reorder {
            buffer_size: 3,
            order: None,
            callback: None,
        },
        None,
        0,
        None,
    )
    .unwrap();
    let cb1 = ChaosCallback {
        service: "app".into(),
        method: HttpMethod::Post,
        path: "/hook".into(),
        headers: BTreeMap::new(),
        body: Some(json!({ "seq": 1 })),
        body_text: None,
    };
    let cb2 = ChaosCallback {
        service: "app".into(),
        method: HttpMethod::Post,
        path: "/hook".into(),
        headers: BTreeMap::new(),
        body: Some(json!({ "seq": 2 })),
        body_text: None,
    };
    let s1 = gw.deliver(&[cb1], None, None, false, None).unwrap();
    assert_eq!(s1.delivered, 0);
    assert_eq!(s1.buffered, 1);
    let s2 = gw.deliver(&[cb2], None, None, false, None).unwrap();
    assert_eq!(s2.delivered, 0);
    assert_eq!(s2.buffered, 2);
    let flushed = gw.flush().unwrap();
    assert_eq!(flushed.delivered, 2);
    assert_eq!(flushed.buffered, 0);

    let events = cb_srv.received.lock().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0]["body"]["kind"], "dup");
    assert_eq!(events[1]["body"]["kind"], "dup");
    assert_eq!(events[2]["body"]["seq"], 2);
    assert_eq!(events[3]["body"]["seq"], 1);
}

#[test]
fn validation_rejects_invalid_faults_and_routes() {
    assert!(
        validate_chaos_fault(&ChaosFault::Delay {
            delay_ms: 0,
            inner: None
        })
        .is_err()
    );
    assert!(
        validate_chaos_fault(&ChaosFault::Delay {
            delay_ms: 30_001,
            inner: None
        })
        .is_err()
    );
    assert!(
        validate_chaos_fault(&ChaosFault::Duplicate {
            times: 1,
            delay_between_ms: None,
            callback: ChaosCallback {
                service: "app".into(),
                method: HttpMethod::Post,
                path: "/w".into(),
                headers: BTreeMap::new(),
                body: None,
                body_text: None,
            },
        })
        .is_err()
    );
    assert!(
        validate_chaos_fault(&ChaosFault::Reorder {
            buffer_size: 2,
            order: Some(vec![0, 0]),
            callback: None,
        })
        .is_err()
    );
    assert!(validate_route_pattern("/v1/*/foo").is_err());
    assert!(validate_route_pattern("no-leading-slash").is_err());
    assert!(validate_route_pattern("/v1/payments/*").is_ok());
}

#[test]
fn drop_interrupts_long_delay_immediately_without_hanging() {
    let cfg = ChaosProviderConfig {
        name: "slow-gw".into(),
        env_var: None,
        port: None,
        routes: vec![ChaosRoute {
            method: None,
            path: "/slow".into(),
            status: 200,
            headers: BTreeMap::new(),
            body: Some(json!({ "ok": true })),
            body_text: None,
        }],
    };
    let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
    let gw = running.handles()["slow-gw"].clone();
    gw.set_fault(
        ChaosFault::Delay {
            delay_ms: 15_000,
            inner: None,
        },
        None,
        0,
        None,
    )
    .unwrap();

    let url = format!("{}/slow", gw.url());
    let client_thread = std::thread::spawn(move || {
        let _ = ureq::get(&url).call();
    });
    // Wait briefly so the request enters the interruptible sleep on the server thread.
    std::thread::sleep(Duration::from_millis(50));

    let drop_start = Instant::now();
    drop(running);
    let drop_elapsed = drop_start.elapsed();
    let _ = client_thread.join();

    assert!(
        drop_elapsed < Duration::from_secs(2),
        "Drop waited for full Delay instead of interrupting cleanly: {drop_elapsed:?}"
    );
}

#[test]
fn replacing_reorder_fault_with_normal_clears_reorder_buffering() {
    let cb_srv = EchoCallbackServer::start();
    let cfg = ChaosProviderConfig {
        name: "clear-reorder".into(),
        env_var: None,
        port: None,
        routes: vec![],
    };
    let running = start_chaos_providers(&[cfg], &EnvGuardConfig::default(), Ok, None).unwrap();
    running.set_service_urls(&BTreeMap::from([(
        "app".into(),
        format!("http://127.0.0.1:{}", cb_srv.port),
    )]));
    let gw = &running.handles()["clear-reorder"];

    gw.set_fault(
        ChaosFault::Reorder {
            buffer_size: 3,
            order: None,
            callback: None,
        },
        None,
        0,
        None,
    )
    .unwrap();
    gw.set_fault(ChaosFault::Normal, None, 0, None).unwrap();

    let cb = ChaosCallback {
        service: "app".into(),
        method: HttpMethod::Post,
        path: "/hook".into(),
        headers: BTreeMap::new(),
        body: Some(json!({ "direct": true })),
        body_text: None,
    };
    let summary = gw.deliver(&[cb], None, None, false, None).unwrap();
    assert_eq!(summary.delivered, 1);
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.buffered, 0);
}
