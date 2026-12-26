use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::thread::sleep;
use std::time::Duration;

use serde_json::json;

use super::*;
use crate::config::ProjectConfig;
use crate::spec::{
    BytesFormat, HmacAlgorithm, RedisWriteStep, ReproductionSpec, SleepStep, SriAlgorithm,
};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

fn start_http_sequence(responses: Vec<String>) -> (u16, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let idx = hits_clone.fetch_add(1, Ordering::SeqCst);
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let resp = &responses[idx.min(responses.len() - 1)];
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    (port, hits)
}

fn json_http_resp(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

type RecordedReqs = Arc<std::sync::Mutex<Vec<Vec<u8>>>>;

fn start_recording_server(delay: Duration) -> (u16, RecordedReqs, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
    let peak = Arc::new(AtomicUsize::new(0));
    let open = Arc::new(AtomicUsize::new(0));
    let (rec_c, peak_c) = (recorded.clone(), peak.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let (rec, pk, op) = (rec_c.clone(), peak_c.clone(), open.clone());
            std::thread::spawn(move || {
                let cur = op.fetch_add(1, Ordering::SeqCst) + 1;
                pk.fetch_max(cur, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut raw = Vec::new();
                let mut content_len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        content_len = v.trim().parse().unwrap_or(0);
                    }
                    raw.extend_from_slice(line.as_bytes());
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0u8; content_len];
                let _ = reader.read_exact(&mut body);
                raw.extend_from_slice(&body);
                rec.lock().unwrap().push(raw);
                sleep(delay);
                op.fetch_sub(1, Ordering::SeqCst);
                let _ = stream.write_all(json_http_resp("200 OK", "{}").as_bytes());
            });
        }
    });
    (port, recorded, peak)
}

fn minimal_config(port: u16) -> ProjectConfig {
    ProjectConfig::parse_str(&format!(
        "services:\n  api: {{ url: http://127.0.0.1:{port} }}\n"
    ))
    .unwrap()
}

fn minimal_target(port: u16, root: &Path) -> RunTarget {
    RunTarget {
        root_dir: root.to_path_buf(),
        config_dir: root.to_path_buf(),
        spec_dir: None,
        services: BTreeMap::from([(
            "api".to_string(),
            ResolvedService {
                name: "api".to_string(),
                base_url: format!("http://127.0.0.1:{port}"),
                log_file: None,
                pid_file: None,
                pid: None,
            },
        )]),
        database_url: None,
        redis: None,
        aws: None,
        runtime_templates: BTreeMap::new(),
        providers: Vec::new(),
        chaos_providers: BTreeMap::new(),
        applied_flags: BTreeMap::new(),
        applied_env: BTreeMap::new(),
        sha: None,
        slot: 0,
        require_git_tracked_files: false,
        skip_formal: false,
        stand_ins: BTreeMap::new(),
        pg_proxy: None,
    }
}

#[test]
fn hmac_matches_rfc_vectors_and_all_formats() {
    let key = [0x0bu8; 20];
    assert_eq!(
        compute_hmac(HmacAlgorithm::Sha256, &key, b"Hi There", BytesFormat::Hex),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        compute_hmac(HmacAlgorithm::Sha1, &key, b"Hi There", BytesFormat::Hex),
        "b617318655057264e28bc0b6fb378c8ef146be00"
    );
    assert_eq!(
        compute_hmac(HmacAlgorithm::Sha256, b"k", b"m", BytesFormat::Base64),
        "tgCQ4wUil661oICInOL8S8qVfnVvrrTffTGADKHncew="
    );
    assert_eq!(
        compute_hmac(HmacAlgorithm::Sha512, b"k", b"m", BytesFormat::Base64url),
        "lOyVhliuLS6SrnQgB5BNQ5rzpVCRVvatW9C6t0hotMu3y8gXFisR5K_1mBNBWnMOlyD8X_HRAVoffRtn-wR9hw"
    );
}

#[test]
fn totp_matches_rfc_6238_and_waits_near_boundary() {
    let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    assert_eq!(compute_totp(secret, 59).unwrap(), "287082");
    assert_eq!(compute_totp(secret, 1_111_111_109).unwrap(), "081804");
    assert_eq!(compute_totp(secret, 1_234_567_890).unwrap(), "005924");
    assert_eq!(
        compute_totp(&secret.to_ascii_lowercase(), 59).unwrap(),
        "287082"
    );
    assert!(compute_totp("1NVALID", 59).is_err());
    assert!(compute_totp("", 59).is_err());

    let ms = Duration::from_millis;
    assert_eq!(totp_instant(ms(60_000 + 10_000)), (Duration::ZERO, 70));
    assert_eq!(totp_instant(ms(60_000 + 25_000)), (Duration::ZERO, 85));
    for offset in [25_001u64, 27_500, 29_999] {
        let (wait, instant) = totp_instant(ms(60_000 + offset));
        assert!(
            wait > Duration::ZERO && wait < ms(5_300),
            "{offset}: {wait:?}"
        );
        assert_eq!(instant, 90, "{offset}");
    }
}

#[test]
fn compute_basic_hmac_totp_redacts_secrets_and_outputs() {
    let (port, recorded, _) = start_recording_server(Duration::ZERO);
    let dir = tempfile::tempdir().unwrap();
    let cfg = minimal_config(port);
    let target = minimal_target(port, dir.path());

    let spec = ReproductionSpec::parse_str(
        r#"
id: compute-redaction
title: Compute basic, hmac, and totp never leak secrets into evidence
source: unit-test
steps:
  - type: compute
    name: encode basic
    basic: { username: "qa-hook", password: "qa-super-secret-pass" }
    save: hook_auth
  - type: compute
    name: sign body
    hmac: { algorithm: sha256, secret: "qa-hmac-key", message: "payload-1", format: hex }
    save: sig
  - type: http
    name: deliver webhook
    service: api
    method: POST
    path: /hook
    headers:
      authorization: "{{hook_auth}}"
      x-signature: "{{sig}}"
    body: { sig: "{{sig}}" }
    expect:
      status: 200
"#,
    )
    .unwrap();
    spec.validate_against_config(&cfg).unwrap();

    let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
    assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);

    let sent_req = String::from_utf8(recorded.lock().unwrap()[0].clone()).unwrap();
    let expected_basic = format!("Basic {}", base64_encode(b"qa-hook:qa-super-secret-pass"));
    let expected_sig = compute_hmac(
        HmacAlgorithm::Sha256,
        b"qa-hmac-key",
        b"payload-1",
        BytesFormat::Hex,
    );
    assert!(sent_req.contains(&expected_basic), "{sent_req}");
    assert!(sent_req.contains(&expected_sig), "{sent_req}");

    let steps_txt = std::fs::read_to_string(&res.steps_file).unwrap();
    assert!(!steps_txt.contains("qa-super-secret-pass"), "{steps_txt}");
    assert!(!steps_txt.contains(&expected_basic), "{steps_txt}");
    assert!(!steps_txt.contains("qa-hmac-key"), "{steps_txt}");
    assert!(!steps_txt.contains(&expected_sig), "{steps_txt}");
}

#[test]
fn sri_integrity_and_save_comparison_work() {
    const ABC_SHA384: &str =
        "sha384-ywB1P0WjXou1oD1pmsZQBycsMqsO3tFjGotgWkP/W+2AhgcroefMI1i67KE0yCWn";
    assert_eq!(sri_digest(SriAlgorithm::Sha384, b"abc"), ABC_SHA384);
    assert_eq!(
        sri_digest(SriAlgorithm::Sha256, b"abc"),
        "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="
    );
    assert_eq!(parse_sri(ABC_SHA384), Some(SriAlgorithm::Sha384));
    assert_eq!(parse_sri("md5-aaaa"), None);
    assert_eq!(parse_sri("sha256-short"), None);

    let raw = |body: &str| {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    };
    let (port, _) = start_http_sequence(vec![raw("abc"), raw("abc"), raw("abd")]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = minimal_config(port);
    let target = minimal_target(port, dir.path());

    let spec = ReproductionSpec::parse_str(
        r#"
id: sri-check
title: Save SRI and verify matching and mismatching bodies
source: unit-test
steps:
  - type: http
    name: fetch first
    role: setup
    service: api
    method: GET
    path: /bundle.js
    expect:
      status: 200
      raw:
        min_bytes: 3
        starts_with: "ab"
    save:
      bundle_sri: { integrity: sha384 }
  - type: http
    name: verify identical
    service: api
    method: GET
    path: /bundle.js
    expect:
      status: 200
      raw:
        integrity: "{{bundle_sri}}"
  - type: http
    name: detect tampered byte
    service: api
    method: GET
    path: /bundle.js
    expect:
      status: 200
      raw:
        integrity: "{{bundle_sri}}"
"#,
    )
    .unwrap();

    let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
    assert_eq!(res.outcome, Outcome::Fail, "{}", res.summary);
    assert!(
        res.summary.contains("expected body integrity"),
        "{}",
        res.summary
    );
    assert!(res.proofs.contains_key("verify identical"));
}

#[test]
fn http_never_follows_redirects_and_rejects_truncated_body() {
    let (other_port, other_hits) = start_http_sequence(vec![json_http_resp("200 OK", "{}")]);
    let redirect = format!(
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{other_port}/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let truncated =
        "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{}".to_string();
    let (port, _) = start_http_sequence(vec![redirect, truncated]);
    let dir = tempfile::tempdir().unwrap();
    let cfg = minimal_config(port);
    let target = minimal_target(port, dir.path());

    let spec_302 = ReproductionSpec::parse_str(
        r#"
id: no-redirect
title: Do not follow 302
source: unit-test
steps:
  - type: http
    name: expect 200
    service: api
    method: GET
    path: /r
    expect: { status: 200 }
"#,
    )
    .unwrap();
    let res = execute(&spec_302, &cfg, &target, &dir.path().join("ev1")).unwrap();
    assert_eq!(res.outcome, Outcome::Fail);
    assert_eq!(other_hits.load(Ordering::SeqCst), 0);

    let res2 = execute(&spec_302, &cfg, &target, &dir.path().join("ev2")).unwrap();
    assert_eq!(res2.outcome, Outcome::Inconclusive, "{}", res2.summary);
}

#[test]
fn multipart_sends_value_content_base64_and_file_and_redacts_secrets() {
    let (port, recorded, _) = start_recording_server(Duration::ZERO);
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("assets")).unwrap();
    std::fs::write(dir.path().join("assets/doc.txt"), "tracked-file-bytes").unwrap();

    let cfg = minimal_config(port);
    let target = minimal_target(port, dir.path());

    let spec = ReproductionSpec::parse_str(
            r#"
id: multipart-test
title: Multipart upload supports all four part sources
source: unit-test
steps:
  - type: http
    name: upload
    service: api
    method: POST
    path: /upload
    multipart:
      - { field: password, value: "super-secret-form-pass" }
      - { field: kind, value: "INVOICE" }
      - { field: note, content: "hello-inline", filename: "note.txt", content_type: "text/plain" }
      - { field: png, content_base64: "iVBORw0K\nGgoA/w==", filename: "a.png", content_type: "image/png" }
      - { field: doc, file: "assets/doc.txt", content_type: "text/plain" }
    expect: { status: 200 }
"#,
        )
        .unwrap();

    let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
    assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);

    let raw = recorded.lock().unwrap()[0].clone();
    let raw_lossy = String::from_utf8_lossy(&raw);
    assert!(raw_lossy.contains("super-secret-form-pass"));
    assert!(raw_lossy.contains("INVOICE"));
    assert!(raw_lossy.contains("hello-inline"));
    assert!(raw_lossy.contains("tracked-file-bytes"));
    assert!(raw.windows(10).any(|w| w == b"\x89PNG\r\n\x1a\n\x00\xff"));

    let steps_txt = std::fs::read_to_string(&res.steps_file).unwrap();
    assert!(!steps_txt.contains("super-secret-form-pass"), "{steps_txt}");
    assert!(!steps_txt.contains("iVBOR"), "{steps_txt}");
    assert!(steps_txt.contains("INVOICE"), "{steps_txt}");
}

#[test]
fn personas_support_all_five_variants_and_redact_tokens_in_evidence() {
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhbGljZSJ9.c2lnbmF0dXJlMTIzNDU2";
    let (port, recorded, _) = start_recording_server(Duration::ZERO);
    let (login_port, _) = start_http_sequence(vec![
        json_http_resp("200 OK", &format!("{{\"accessToken\":\"{jwt}\"}}")),
        json_http_resp("200 OK", "{\"ok\":true}"),
    ]);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("fixtures.json"),
        r#"{"alice":{"email":"alice@example.test","password":"qa-alice-password"}}"#,
    )
    .unwrap();

    let script_cmd = if cfg!(windows) {
        "echo qa-script-token-999"
    } else {
        "printf 'qa-script-token-999'"
    };

    let cfg = ProjectConfig::parse_str(&format!(
        r#"
services:
  auth: {{ url: "http://127.0.0.1:{login_port}" }}
  api: {{ url: "http://127.0.0.1:{port}" }}
personas:
  alice:
    service: auth
    auth:
      type: http_login
      path: /login
      credentials_file: fixtures.json
      body:
        email: "{{{{fixtures.alice.email}}}}"
        password: "{{{{fixtures.alice.password}}}}"
      token_path: accessToken
  staticP:
    service: api
    auth:
      type: static_header
      header: x-api-key
      value: qa-static-key-888
  bearerP:
    service: api
    auth:
      type: bearer
      token: qa-bearer-tok-777
  basicP:
    service: api
    auth:
      type: basic
      username: qa-user
      password: qa-basic-pass-666
  scriptP:
    service: api
    auth:
      type: script
      command: "{script_cmd}"
"#
    ))
    .unwrap();

    let target = RunTarget {
        root_dir: dir.path().to_path_buf(),
        config_dir: dir.path().to_path_buf(),
        spec_dir: None,
        services: BTreeMap::from([
            (
                "auth".into(),
                ResolvedService {
                    name: "auth".into(),
                    base_url: format!("http://127.0.0.1:{login_port}"),
                    log_file: None,
                    pid_file: None,
                    pid: None,
                },
            ),
            (
                "api".into(),
                ResolvedService {
                    name: "api".into(),
                    base_url: format!("http://127.0.0.1:{port}"),
                    log_file: None,
                    pid_file: None,
                    pid: None,
                },
            ),
        ]),
        database_url: None,
        redis: None,
        aws: None,
        runtime_templates: BTreeMap::new(),
        providers: Vec::new(),
        chaos_providers: BTreeMap::new(),
        applied_flags: BTreeMap::new(),
        applied_env: BTreeMap::new(),
        sha: None,
        slot: 0,
        require_git_tracked_files: false,
        skip_formal: false,
        stand_ins: BTreeMap::new(),
        pg_proxy: None,
    };

    let spec = ReproductionSpec::parse_str(
            r#"
id: all-personas
title: All five persona auth modes work and stay redacted
source: unit-test
steps:
  - { type: http, name: login persona, service: auth, method: GET, path: /me, persona: alice, expect: { status: 200 } }
  - { type: http, name: static persona, service: api, method: GET, path: /s, persona: staticP, expect: { status: 200 } }
  - { type: http, name: bearer persona, service: api, method: GET, path: /b, persona: bearerP, expect: { status: 200 } }
  - { type: http, name: basic persona, service: api, method: GET, path: /u, persona: basicP, expect: { status: 200 } }
  - { type: http, name: script persona, service: api, method: GET, path: /c, persona: scriptP, expect: { status: 200 } }
"#,
        )
        .unwrap();
    spec.validate_against_config(&cfg).unwrap();

    let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
    assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);

    let reqs: Vec<String> = recorded
        .lock()
        .unwrap()
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    assert_eq!(reqs.len(), 4);
    assert!(
        reqs[0]
            .to_ascii_lowercase()
            .contains("x-api-key: qa-static-key-888")
    );
    assert!(
        reqs[1]
            .to_ascii_lowercase()
            .contains("authorization: bearer qa-bearer-tok-777")
    );
    assert!(reqs[2].to_ascii_lowercase().contains(&format!(
        "authorization: basic {}",
        base64_encode(b"qa-user:qa-basic-pass-666").to_ascii_lowercase()
    )));
    assert!(
        reqs[3]
            .to_ascii_lowercase()
            .contains("authorization: bearer qa-script-token-999")
    );

    let steps_txt = std::fs::read_to_string(&res.steps_file).unwrap();
    for secret in [
        jwt,
        "qa-alice-password",
        "qa-static-key-888",
        "qa-bearer-tok-777",
        "qa-basic-pass-666",
        "qa-script-token-999",
    ] {
        assert!(
            !steps_txt.contains(secret),
            "secret {secret} leaked into steps.jsonl:\n{steps_txt}"
        );
    }
}

fn formal_capture_fixture() -> (tempfile::TempDir, ProjectConfig, RunTarget) {
    let (port, _) = start_http_sequence(vec![
        json_http_resp("200 OK", r#"{"available": 5}"#),
        json_http_resp("201 Created", r#"{"id": "tx-1", "status": "OPEN"}"#),
        json_http_resp("200 OK", r#"{"available": 4}"#),
    ]);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Spec.tla"),
        concat!(
            "---- MODULE Spec ----\n",
            "EXTENDS Integers\n",
            "VARIABLE available\n",
            "Init == available = 5\n",
            "Open(t) == t = \"t1\" /\\ available = 5 /\\ available' = 4\n",
            "Next == Open(\"t1\")\n",
            "Spec == Init /\\ [][Next]_available\n",
            "====\n",
        ),
    )
    .unwrap();
    std::fs::write(dir.path().join("Spec.cfg"), "SPECIFICATION Spec\n").unwrap();
    let cfg = minimal_config(port);
    let target = minimal_target(port, dir.path());
    (dir, cfg, target)
}

#[test]
fn captures_formal_observations_and_probes_when_formal_block_present() {
    let (dir, cfg, target) = formal_capture_fixture();

    let spec = ReproductionSpec::parse_str(
        r#"
id: formal-capture
title: Captures initial and post-step formal probes cleanly
source: unit-test
formal:
  spec: Spec.tla
  probes:
    wallet:
      type: http
      service: api
      method: GET
      path: /wallet
  initial:
    probes: [wallet]
    state:
      available: { from: probe.wallet.available, as: int }
steps:
  - type: http
    name: open tx
    service: api
    method: POST
    path: /tx
    expect: { status: 201 }
    save: { tx_id: id }
    observe:
      action: Open
      params: ["t1"]
      probes: [wallet]
      state:
        available: { from: probe.wallet.available, as: int }
"#,
    )
    .unwrap();

    let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
    assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);
    assert_eq!(res.observations.len(), 2);
    assert_eq!(res.observations[0].step_index, 0);
    assert_eq!(res.observations[0].probe_outputs["wallet"]["available"], 5);
    assert_eq!(res.observations[1].step_index, 1);
    assert_eq!(res.observations[1].step_name, "open tx");
    assert_eq!(res.observations[1].step_output["id"], "tx-1");
    assert_eq!(res.observations[1].probe_outputs["wallet"]["available"], 4);
    assert_eq!(res.observations[1].vars["tx_id"], "tx-1");
}

#[test]
fn captures_formal_observations_using_observe_defaults() {
    let (dir, cfg, target) = formal_capture_fixture();

    let spec = ReproductionSpec::parse_str(
        r#"
id: formal-capture-defaults
title: Captures initial and post-step formal probes via observe_defaults
source: unit-test
formal:
  spec: Spec.tla
  probes:
    wallet:
      type: http
      service: api
      method: GET
      path: /wallet
  observe_defaults:
    probes: [wallet]
    state:
      available: { from: probe.wallet.available, as: int }
  initial: {}
steps:
  - type: http
    name: open tx
    service: api
    method: POST
    path: /tx
    expect: { status: 201 }
    save: { tx_id: id }
    observe:
      action: Open
      params: ["t1"]
"#,
    )
    .unwrap();

    let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
    assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);
    assert_eq!(res.observations.len(), 2);
    assert_eq!(res.observations[0].observe.probes, vec!["wallet"]);
    assert_eq!(res.observations[0].probe_outputs["wallet"]["available"], 5);
    assert_eq!(res.observations[1].observe.probes, vec!["wallet"]);
    assert_eq!(res.observations[1].probe_outputs["wallet"]["available"], 4);
    assert_eq!(
        res.formal_report.as_ref().unwrap().status,
        crate::formal::FormalStatus::Conforms
    );
}

#[test]
fn http_concurrent_prevalidates_missing_or_out_of_order_group_vars_before_firing() {
    for responses_yaml in [
        "[{ status: 200, body: [{ path: id, equals: \"{{missing}}\" }], count: 1 }]",
        "[{ status: 409, body: [{ path: existing.id, equals: \"{{later}}\" }], count: 1 }, { status: 201, body: [{ path: id, exists: true }], count: 1, save: { later: id } }]",
    ] {
        let (port, hits) =
            start_http_sequence(vec![json_http_resp("500 Internal Server Error", "{}")]);
        let dir = tempfile::tempdir().unwrap();
        let cfg = minimal_config(port);
        let target = minimal_target(port, dir.path());
        let spec = ReproductionSpec::parse_str(&format!(
            r#"
id: prevalidate-concurrent
title: Missing group var fails before any request leaves
source: unit-test
steps:
  - type: http_concurrent
    name: race
    requests:
      - {{ service: api, method: POST, path: /x }}
      - {{ service: api, method: POST, path: /x }}
    expect:
      status: {{ one_of: [200, 201, 409] }}
      responses: {responses_yaml}
"#
        ))
        .unwrap();
        let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
        assert_eq!(res.outcome, Outcome::Inconclusive, "{}", res.summary);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "request fired despite missing var"
        );
    }
}

#[test]
fn body_text_sends_exact_bytes_and_log_step_redacts_jwts_and_passwords() {
    let (port, recorded, _) = start_recording_server(Duration::ZERO);
    let dir = tempfile::tempdir().unwrap();
    let log_path = dir.path().join("api.log");
    let jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLWp3dA";
    std::fs::write(
            &log_path,
            format!(
                "boot ok\n{{\"msg\":\"CPF 22233344405 leaked\",\"password\":\"log-secret-pass\"}}\nBearer {jwt} CPF 22233344405\n"
            ),
        )
        .unwrap();

    let cfg = ProjectConfig::parse_str(&format!(
        "services:\n  api: {{ url: \"http://127.0.0.1:{port}\", log_file: \"api.log\" }}\n"
    ))
    .unwrap();
    let mut target = minimal_target(port, dir.path());
    target.services.get_mut("api").unwrap().log_file = Some(log_path);

    let spec = ReproductionSpec::parse_str(
        r#"
id: body-text-and-log
title: Exact body_text bytes and redacted log mismatch
source: unit-test
steps:
  - type: http
    name: send raw json
    role: setup
    service: api
    method: POST
    path: /webhook
    body_text: '{"z": 1,"EventId":"evt-9","a":1.50}'
    expect: { status: 200 }
  - type: log
    name: no cpf in log
    service: api
    not_contains: "22233344405"
"#,
    )
    .unwrap();

    let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
    assert_eq!(res.outcome, Outcome::Fail, "{}", res.summary);
    let req = String::from_utf8(recorded.lock().unwrap()[0].clone()).unwrap();
    assert!(
        req.ends_with("\r\n\r\n{\"z\": 1,\"EventId\":\"evt-9\",\"a\":1.50}"),
        "{req}"
    );
    assert!(
        req.to_ascii_lowercase()
            .contains("content-type: application/json\r\n")
    );

    let steps_txt = std::fs::read_to_string(&res.steps_file).unwrap();
    let combined = format!("{} {steps_txt}", res.summary);
    assert!(!combined.contains("log-secret-pass"), "{combined}");
    assert!(!combined.contains("eyJhbGci"), "{combined}");
}

#[test]
fn sleep_records_slept_ms_and_redis_write_revalidates_after_interpolation() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = minimal_config(1);
    let mut target = minimal_target(1, dir.path());
    target.redis = Some(RedisEndpoint::loopback(1, None));

    // Sleep 1s
    let t = Instant::now();
    let (outcome, sent, recv, _) = step_sleep(&SleepStep {
        name: "pause".into(),
        seconds: 1,
    });
    assert!(matches!(outcome, StepOutcome::Match(_)));
    assert!(t.elapsed() >= Duration::from_secs(1));
    assert_eq!(sent["seconds"], 1);
    assert!(recv["slept_ms"].as_u64().unwrap() >= 1000);

    // Post-interpolation delete_pattern starting with '*' must fail BEFORE connecting.
    let pacing = Pacing::new(&cfg, &target, true);
    let mut ctx = ExecCtx::new(&cfg, &target, &pacing);
    ctx.vars.insert("prefix".into(), String::new());
    let bad_del = RedisWriteStep {
        name: "wipe".into(),
        role: Role::Setup,
        delete: None,
        delete_pattern: Some("{{prefix}}*".into()),
        set: None,
        hset: None,
        deleted: None,
        observe: None,
    };
    let (outcome, _, _, _) = step_redis_write(&mut ctx, &bad_del);
    assert!(matches!(outcome, StepOutcome::Error(ref m) if m.contains("delete_pattern")));

    // Post-interpolation URL value in redis_write.set must fail BEFORE connecting.
    ctx.vars
        .insert("evil".into(), "https://evil.example/x".into());
    let bad_set = RedisWriteStep {
        name: "set url".into(),
        role: Role::Setup,
        delete: None,
        delete_pattern: None,
        set: Some(crate::spec::RedisSet {
            key: "k:1".into(),
            value: json!("{{evil}}"),
            ttl_ms: None,
        }),
        hset: None,
        deleted: None,
        observe: None,
    };
    let (outcome, _, _, _) = step_redis_write(&mut ctx, &bad_set);
    assert!(matches!(outcome, StepOutcome::Error(ref m) if m.contains("URL")));
}

#[test]
fn a_service_that_does_not_answer_yet_is_looked_at_more_often() {
    // Nothing for the first six looks, then not ready, then ready.
    let mut answers = vec![String::new(); 6];
    answers.push(json_http_resp("503 Service Unavailable", "{}"));
    answers.push(json_http_resp("200 OK", "{}"));
    let (port, looks) = start_http_sequence(answers);
    let healthcheck = crate::config::HealthcheckConfig {
        path: "/health".into(),
        status: 200,
        timeout_s: 30,
        interval_ms: 1000,
    };
    let started = Instant::now();
    wait_for_healthcheck(&format!("http://127.0.0.1:{port}"), &healthcheck, None).unwrap();
    let took = started.elapsed();
    assert_eq!(looks.load(Ordering::SeqCst), 8);
    // One interval, after the 503. With one after each look it would be seven.
    assert!((1.3..4.0).contains(&took.as_secs_f64()), "{took:?}");
}

fn run_setup_get(port: u16, healthcheck: bool) -> RunResult {
    let dir = tempfile::tempdir().unwrap();
    let hc = if healthcheck {
        ", healthcheck: { path: /health, status: 200 }"
    } else {
        ""
    };
    let cfg = ProjectConfig::parse_str(&format!(
        "services:\n  api: {{ url: \"http://127.0.0.1:{port}\"{hc} }}\n"
    ))
    .unwrap();
    let target = minimal_target(port, dir.path());
    let spec = ReproductionSpec::parse_str(
        r#"
id: setup-cause
title: setup request
source: unit-test
steps:
  - type: http
    name: prepare data
    role: setup
    service: api
    method: POST
    path: /seed
    expect:
      status: 200
  - type: http
    name: check
    role: proof
    service: api
    method: GET
    path: /check
    expect:
      status: 200
"#,
    )
    .unwrap();
    spec.validate_against_config(&cfg).unwrap();
    execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap()
}

#[test]
fn a_setup_step_answered_with_a_5xx_blames_the_product() {
    let (port, _) = start_http_sequence(vec![json_http_resp("503 X", "{}")]);
    let res = run_setup_get(port, false);
    assert_eq!(res.outcome, Outcome::Inconclusive, "verdict does not move");
    assert_eq!(res.cause, Some(Cause::Product), "{}", res.summary);
    assert!(res.summary.contains("server error"), "{}", res.summary);
}

#[test]
fn a_setup_step_with_an_unexpected_4xx_still_blames_the_spec() {
    let (port, _) = start_http_sequence(vec![json_http_resp("404 X", "{}")]);
    let res = run_setup_get(port, false);
    assert_eq!(res.outcome, Outcome::Inconclusive);
    assert_eq!(res.cause, Some(Cause::Spec), "{}", res.summary);
}

#[test]
fn a_transport_error_to_a_service_that_cannot_be_checked_is_environment_and_says_so() {
    // Nothing listens on the port and the service has no pid and no healthcheck: it is
    // reached by `url`, so there is no way to tell whether the request took it down.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let res = run_setup_get(port, false);
    assert_eq!(res.outcome, Outcome::Inconclusive);
    assert_eq!(res.cause, Some(Cause::Environment), "{}", res.summary);
    assert!(
        res.summary
            .contains("could not verify whether service 'api' is still up"),
        "{}",
        res.summary
    );
}

#[test]
fn a_transport_error_with_a_healthy_service_stays_environment() {
    // The service answers its healthcheck (200) but drops the actual request.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            while reader.read_line(&mut String::new()).unwrap_or(0) > 2 {}
            if line.starts_with("GET /health") {
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
            } // anything else: close without a response
        }
    });
    let res = run_setup_get(port, true);
    assert_eq!(res.cause, Some(Cause::Environment), "{}", res.summary);
    assert!(!res.summary.contains("went down"), "{}", res.summary);
}

/// Level 1 uses `database.url` as it is written, so a `{{` in it hides nothing.
#[test]
fn a_template_in_the_address_of_the_database_does_not_hide_a_remote_host() {
    let address = |url: &str| {
        let config = ProjectConfig::parse_str(&format!(
            "services: {{ api: {{ url: 'http://127.0.0.1:1' }} }}\ndatabase: {{ url: '{url}' }}\n"
        ))
        .unwrap();
        level1::resolve_database_url(config.database.as_ref().unwrap(), &config.env_guard)
    };
    let why = address("postgres://u:p@db.example.com/shop?application_name={{run_id}}");
    let why = format!("{:#}", why.unwrap_err());
    assert!(why.contains("loopback"), "{why}");
    address("postgres://u:p@127.0.0.1/shop?application_name={{run_id}}").unwrap();
    // The form that Prisma writes: for the `reset` of the project, when no step has SQL.
    address("postgres://u:p@127.0.0.1:5432/shop?schema=public").unwrap();
}
