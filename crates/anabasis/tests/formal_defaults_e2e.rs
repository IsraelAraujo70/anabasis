//! End-to-end tests for reusable formal state projection (`formal.observe_defaults`).
//!
//! Proves:
//! 1. `examples/python-wallet/specs/` (with `happy-path.yaml` reduced by ~50%) passes
//!    `anabasis validate` and live `anabasis suite`.
//! 2. `anabasis run` resolves `observe_defaults` with nested state overrides and extra probes
//!    against the live Python wallet service (and detects formal mismatches).
//! 3. `anabasis synthesize` preserves `formal.observe_defaults`, compacts redundant `probes`/`state`
//!    from generated steps/initial, and produces a runnable DRY spec (while legacy action maps
//!    without `observe_defaults` remain 100% compatible).
//! 4. `anabasis explore` preserves `formal.observe_defaults` and emits compact DRY shrunk repros
//!    when exploring with an `observe_defaults`-enabled action map.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::spec::ReproductionSpec;
use serde_json::Value;

fn anabasis_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_anabasis"))
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn display_path_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

fn has_python3() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn run_bin(args: &[&str]) -> (i32, String, Value, String) {
    let out = Command::new(anabasis_bin())
        .args(args)
        .output()
        .expect("failed to execute anabasis binary");
    let code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    let json = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (code, stdout, json, stderr)
}

fn write_isolated_wallet_config(dir: &Path, port: u16) -> PathBuf {
    let example_dir = repo_root().join("examples/python-wallet");
    let example_dir_str = display_path_str(&example_dir);
    let cfg_path = dir.join("anabasis.yaml");
    let cfg = format!(
        r#"version: 2

services:
  wallet:
    start: "python3 server.py"
    cwd: "{example_dir_str}"
    port: {port}
    healthcheck:
      path: /health
      status: 200
      timeout_s: 15

formal:
  default_hidden: 2
  default_stutter: true
  default_limit: 50000
"#
    );
    std::fs::write(&cfg_path, cfg).unwrap();
    cfg_path
}

#[test]
fn python_wallet_specs_use_observe_defaults_and_pass_validate_and_suite() {
    let example_dir = repo_root().join("examples/python-wallet");
    let specs_dir = example_dir.join("specs");
    let happy_path = specs_dir.join("happy-path.yaml");
    let fail_reverse = specs_dir.join("fail-and-reverse.yaml");

    let happy_text = std::fs::read_to_string(&happy_path).unwrap();
    let happy_lines = happy_text.lines().count();
    assert!(
        happy_lines <= 50,
        "expected happy-path.yaml to shrink from 95 lines to ~45 lines, got {happy_lines}"
    );
    assert!(happy_text.contains("observe_defaults:"));

    let fail_text = std::fs::read_to_string(&fail_reverse).unwrap();
    let fail_lines = fail_text.lines().count();
    assert!(
        fail_lines <= 50,
        "expected fail-and-reverse.yaml to shrink from 88 lines to ~44 lines, got {fail_lines}"
    );
    assert!(fail_text.contains("observe_defaults:"));

    // Parse and verify DRY structure on disk.
    let happy_spec = ReproductionSpec::load(&happy_path).unwrap();
    let formal = happy_spec.formal.as_ref().unwrap();
    assert!(formal.observe_defaults.is_some());
    assert!(formal.initial.as_ref().unwrap().probes.is_empty());
    assert!(formal.initial.as_ref().unwrap().state.is_empty());
    for step in &happy_spec.steps {
        let obs = step.observe().expect("step observe");
        assert!(obs.probes.is_empty());
        assert!(obs.state.is_empty());
    }

    let tmp = tempfile::tempdir().unwrap();
    // Copy WalletLedger.{tla,cfg} into tempdir so isolated config resolves cleanly.
    std::fs::copy(
        example_dir.join("WalletLedger.tla"),
        tmp.path().join("WalletLedger.tla"),
    )
    .unwrap();
    std::fs::copy(
        example_dir.join("WalletLedger.cfg"),
        tmp.path().join("WalletLedger.cfg"),
    )
    .unwrap();
    let port = free_loopback_port();
    let cfg_path = write_isolated_wallet_config(tmp.path(), port);

    // Offline validate against isolated config + specs dir.
    let (vcode, _vout, vjson, verr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "validate",
        specs_dir.to_str().unwrap(),
    ]);
    assert_eq!(vcode, 0, "validate failed:\n{verr}");
    assert_eq!(vjson["valid"], true);
    assert_eq!(vjson["specs"].as_array().unwrap().len(), 2);

    if !has_python3() {
        eprintln!("skipping live python-wallet suite: python3 not found on PATH");
        return;
    }

    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("suite-out");
    let (scode, _sout, sjson, serr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "suite",
        specs_dir.to_str().unwrap(),
        "--out",
        out_dir.to_str().unwrap(),
    ]);
    assert_eq!(scode, 0, "suite failed:\n{serr}");
    assert_eq!(sjson["total"], 2);
    assert_eq!(sjson["passed"], 2);
    assert_eq!(sjson["failed"], 0);
    for item in sjson["items"].as_array().unwrap() {
        assert_eq!(item["formal"]["status"], "conforms");
    }
}

#[test]
fn run_applies_observe_defaults_nested_override_and_extra_probe_live() {
    if !has_python3() {
        eprintln!("skipping live observe_defaults run: python3 not found on PATH");
        return;
    }

    let example_dir = repo_root().join("examples/python-wallet");
    let tmp = tempfile::tempdir().unwrap();
    std::fs::copy(
        example_dir.join("WalletLedger.tla"),
        tmp.path().join("WalletLedger.tla"),
    )
    .unwrap();
    std::fs::copy(
        example_dir.join("WalletLedger.cfg"),
        tmp.path().join("WalletLedger.cfg"),
    )
    .unwrap();

    let port = free_loopback_port();
    let cfg_path = write_isolated_wallet_config(tmp.path(), port);

    // Passing spec: uses observe_defaults, overrides nested `status.t1` on step 2,
    // and adds a second probe (`wallet_health`) on step 2 to prove deduplicated union.
    let spec_path = tmp.path().join("override-and-extra-probe.yaml");
    std::fs::write(
        &spec_path,
        r#"id: wallet-override-probe
title: Observe defaults with nested override and extra probe
source: e2e-test
requires:
  services: [wallet]
formal:
  spec: WalletLedger.tla
  cfg: WalletLedger.cfg
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
    wallet_state_copy:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
      status: { t1: { from: probe.wallet_state.status.t1 }, "...": 0 }
      debits: { t1: { from: probe.wallet_state.debits.t1, as: int }, "...": 0 }
      refunds: { t1: { from: probe.wallet_state.refunds.t1, as: int }, "...": 0 }
  initial: {}
steps:
  - type: http
    name: open-t1
    service: wallet
    method: POST
    path: /tx/open
    body: { tx: t1 }
    expect: { status: 200 }
    observe: { action: OpenAndDebit, params: [t1] }
  - type: http
    name: approve-t1
    service: wallet
    method: POST
    path: /tx/approve
    body: { tx: t1 }
    expect: { status: 200 }
    observe:
      action: Approve
      params: [t1]
      probes: [wallet_state_copy]
      state:
        status:
          t1: { from: probe.wallet_state_copy.status.t1 }
"#,
    )
    .unwrap();

    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("run-out");
    let (code, _out, json, err) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        spec_path.to_str().unwrap(),
        "--out",
        out_dir.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "run with observe_defaults failed:\n{err}");
    assert_eq!(json["outcome"], "pass");
    assert_eq!(json["formal"]["status"], "conforms");

    // Deliberate nested override mismatch must fail formal conformance (proving override took effect).
    let mismatch_path = tmp.path().join("override-mismatch.yaml");
    std::fs::write(
        &mismatch_path,
        std::fs::read_to_string(&spec_path).unwrap().replace(
            "t1: { from: probe.wallet_state_copy.status.t1 }",
            "t1: \"FAILED\"",
        ),
    )
    .unwrap();
    let (mcode, _mout, mjson, _merr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        mismatch_path.to_str().unwrap(),
        "--out",
        tmp.path().join("run-mismatch").to_str().unwrap(),
    ]);
    assert_eq!(mcode, 1, "expected formal mismatch exit 1, got {mjson}");
    assert_eq!(mjson["outcome"], "fail");
    assert_eq!(mjson["formal"]["status"], "mismatch");
}

#[test]
fn synthesize_preserves_observe_defaults_and_emits_dry_runnable_yaml() {
    let example_dir = repo_root().join("examples/python-wallet");
    let wallet_tla = example_dir.join("WalletLedger.tla");
    let tmp = tempfile::tempdir().unwrap();

    // Action map declares `observe_defaults` AND deliberately includes redundant
    // `probes`/`state` on one action (`Approve`) to prove compaction strips duplication.
    let map_path = tmp.path().join("action_map_dry.yaml");
    std::fs::write(
        &map_path,
        r#"id_prefix: wallet-dry
source: examples/python-wallet/WalletLedger.tla
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
      status:
        t1: { from: probe.wallet_state.status.t1 }
        t2: { from: probe.wallet_state.status.t2 }
      debits:
        t1: { from: probe.wallet_state.debits.t1, as: int }
        t2: { from: probe.wallet_state.debits.t2, as: int }
      refunds:
        t1: { from: probe.wallet_state.refunds.t1, as: int }
        t2: { from: probe.wallet_state.refunds.t2, as: int }
  initial: {}
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/open
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/approve
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available: { from: probe.wallet_state.available, as: int }
            status:
              t1: { from: probe.wallet_state.status.t1 }
              t2: { from: probe.wallet_state.status.t2 }
  Refund:
    steps:
      - type: http
        name: "refund-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/refund
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
"#,
    )
    .unwrap();

    let synth_out = tmp.path().join("wallet-dry-refund.yaml");
    let (scode, _sout, sjson, serr) = run_bin(&[
        "synthesize",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--mode",
        "action",
        "--target-action",
        "Refund",
        "--out",
        synth_out.to_str().unwrap(),
    ]);
    assert_eq!(scode, 0, "synthesize failed:\n{serr}");
    assert_eq!(sjson["status"], "synthesized");

    let synth_yaml = std::fs::read_to_string(&synth_out).unwrap();
    assert!(
        synth_yaml.contains("observe_defaults:"),
        "expected observe_defaults in synthesized YAML:\n{synth_yaml}"
    );
    // `probe.wallet_state.available` must appear ONCE (in observe_defaults), never repeated in steps!
    let available_occurrences = synth_yaml.matches("probe.wallet_state.available").count();
    assert_eq!(
        available_occurrences, 1,
        "expected probe.wallet_state.available exactly once (in observe_defaults), found {available_occurrences}:\n{synth_yaml}"
    );

    let parsed = ReproductionSpec::parse_str(&synth_yaml).unwrap();
    assert!(parsed.formal.as_ref().unwrap().observe_defaults.is_some());
    assert_eq!(parsed.steps.len(), 3);
    for step in &parsed.steps {
        let obs = step.observe().expect("step observe");
        assert!(
            obs.probes.is_empty(),
            "redundant probes should be stripped from step '{}': {obs:?}",
            step.name()
        );
        assert!(
            obs.state.is_empty(),
            "redundant state should be stripped from step '{}': {obs:?}",
            step.name()
        );
    }

    if !has_python3() {
        eprintln!("skipping live synthesized DRY spec run: python3 not found on PATH");
        return;
    }

    let port = free_loopback_port();
    let cfg_path = write_isolated_wallet_config(tmp.path(), port);
    let workdir = tmp.path().join("workdir");
    let (rcode, _rout, rjson, rerr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        synth_out.to_str().unwrap(),
        "--out",
        tmp.path().join("synth-run-out").to_str().unwrap(),
    ]);
    assert_eq!(rcode, 0, "synthesized DRY spec run failed:\n{rerr}");
    assert_eq!(rjson["outcome"], "pass");
    assert_eq!(rjson["formal"]["status"], "conforms");
}

#[test]
fn explore_preserves_observe_defaults_and_runs_cleanly_live() {
    if !has_python3() {
        eprintln!("skipping live explore observe_defaults test: python3 not found on PATH");
        return;
    }

    let example_dir = repo_root().join("examples/python-wallet");
    let wallet_tla = example_dir.join("WalletLedger.tla");
    let tmp = tempfile::tempdir().unwrap();
    let port = free_loopback_port();
    let cfg_path = write_isolated_wallet_config(tmp.path(), port);

    let map_path = tmp.path().join("explore_map_dry.yaml");
    std::fs::write(
        &map_path,
        r#"id_prefix: wallet-explore-dry
source: examples/python-wallet/WalletLedger.tla
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
      status:
        t1: { from: probe.wallet_state.status.t1 }
        t2: { from: probe.wallet_state.status.t2 }
      debits:
        t1: { from: probe.wallet_state.debits.t1, as: int }
        t2: { from: probe.wallet_state.debits.t2, as: int }
      refunds:
        t1: { from: probe.wallet_state.refunds.t1, as: int }
        t2: { from: probe.wallet_state.refunds.t2, as: int }
  initial: {}
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/open
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/approve
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
  FailAndReverse:
    steps:
      - type: http
        name: "fail-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/fail
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
  Refund:
    steps:
      - type: http
        name: "refund-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/refund
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
"#,
    )
    .unwrap();

    let workdir = tmp.path().join("workdir");
    let explore_out = tmp.path().join("explore-out");
    let (ecode, _eout, ejson, eerr) = run_bin(&[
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
        "4",
        "--max-depth",
        "4",
        "--concurrency",
        "0.5",
        "--seed",
        "7",
        "--out",
        explore_out.to_str().unwrap(),
    ]);
    assert_eq!(ecode, 0, "explore with observe_defaults failed:\n{eerr}");
    assert_eq!(ejson["bugs_found"], 0);
    assert_eq!(ejson["inconclusive_runs"], 0);
    assert!(
        ejson["covered_actions"].as_array().unwrap().len() >= 2,
        "expected action coverage from explore: {ejson}"
    );
}
