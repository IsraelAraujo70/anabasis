//! End-to-end CLI tests for `anabasis synthesize` (Slice 8A):
//! 1. Closed-loop E2E against `examples/python-wallet/server.py`:
//!    `anabasis synthesize --spec examples/python-wallet/WalletLedger.tla --map <map> --mode action --target-action Refund --out <tmp.yaml>`
//!    followed by `anabasis run <tmp.yaml>` against the real Python server,
//!    proving exit `0` (`Pass`), `formal.status == "conforms"`, and `Refund` covered.
//! 2. Closed-loop `suite` -> `suite.json` -> `anabasis synthesize --mode suite-uncovered`
//!    -> `anabasis run` covering the previously uncovered `Refund` action.
//! 3. Counterexample mode via CLI on both a violable model (`status: "synthesized"`)
//!    and a safe model (`status: "no_counterexample"`, exit `0`).
//! 4. Concurrent grouping via `--concurrent` CLI flag producing a valid `http_concurrent` step.
//! 5. Invalid CLI inputs returning exit `3`.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::spec::{ReproductionSpec, StatusExpect, Step};
use serde_json::Value;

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

fn has_python3() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn display_path_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

/// Writes an isolated Level 1 `anabasis.yaml` targeting the real
/// `examples/python-wallet/server.py` on an ephemeral port so parallel test
/// binaries never collide on port 18090.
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

fn wallet_action_map_without_explicit_spec() -> &'static str {
    r#"id_prefix: wallet-synth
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

#[test]
fn synthesize_refund_and_execute_against_real_python_wallet_server() {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("action_map.yaml");
    let synth_yaml_path = tmp.path().join("synth-refund.yaml");
    std::fs::write(&map_path, wallet_action_map_without_explicit_spec()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");

    // 1. Synthesize Refund YAML directly from WalletLedger.tla via CLI.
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
        synth_yaml_path.to_str().unwrap(),
    ]);
    assert_eq!(scode, 0, "anabasis synthesize failed:\nstderr:\n{serr}");
    assert_eq!(sjson["status"], "synthesized");
    assert_eq!(sjson["mode"], "action");
    assert_eq!(sjson["specs"].as_array().unwrap().len(), 1);
    assert_eq!(sjson["specs"][0]["target"], "Refund");
    assert!(synth_yaml_path.is_file());

    // Validate synthesized YAML structurally.
    let raw_yaml = std::fs::read_to_string(&synth_yaml_path).unwrap();
    let parsed = ReproductionSpec::parse_str(&raw_yaml).expect("synthesized YAML must be valid");
    assert_eq!(parsed.steps.len(), 3);
    assert!(parsed.formal.is_some(), "formal: block must be populated");

    if !has_python3() {
        eprintln!("skipping live python-wallet run: python3 not found on PATH");
        return;
    }

    // 2. Execute the freshly synthesized YAML for real against examples/python-wallet/server.py!
    let port = free_loopback_port();
    let cfg_path = write_isolated_wallet_config(tmp.path(), port);
    let workdir = tmp.path().join("workdir");
    let evidence_out = tmp.path().join("run-evidence");

    let (rcode, _rout, rjson, rerr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        synth_yaml_path.to_str().unwrap(),
        "--out",
        evidence_out.to_str().unwrap(),
    ]);
    assert_eq!(
        rcode, 0,
        "anabasis run on synthesized Refund YAML failed:\nstdout:\n{rjson}\nstderr:\n{rerr}\nyaml:\n{raw_yaml}"
    );
    assert_eq!(rjson["outcome"], "pass");
    assert_eq!(rjson["formal"]["status"], "conforms");

    // 3. Verify formal.json proves `Refund` was covered in the conforming behavior!
    let formal_json_path = evidence_out.join("formal.json");
    assert!(formal_json_path.is_file());
    let formal_report: Value =
        serde_json::from_str(&std::fs::read_to_string(&formal_json_path).unwrap()).unwrap();
    assert_eq!(formal_report["status"], "conforms");
    let covered: Vec<&str> = formal_report["covered_actions"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        covered.contains(&"OpenAndDebit"),
        "expected OpenAndDebit covered, got {covered:?}"
    );
    assert!(
        covered.contains(&"Approve"),
        "expected Approve covered, got {covered:?}"
    );
    assert!(
        covered.contains(&"Refund"),
        "expected Refund covered, got {covered:?}"
    );
}

#[test]
fn cli_counterexample_mode_and_concurrent_flag() {
    let tmp = tempfile::tempdir().unwrap();
    let tla_path = tmp.path().join("Overdraft.tla");
    let cfg_path = tmp.path().join("finding-overdraft.cfg");
    let map_path = tmp.path().join("action_map.yaml");
    let seq_out = tmp.path().join("seq.yaml");
    let conc_out = tmp.path().join("conc.yaml");

    std::fs::write(
        &tla_path,
        r#"---- MODULE Overdraft ----
EXTENDS Integers
CONSTANTS Txs
VARIABLES available, debits
vars == <<available, debits>>
Init ==
    /\ available = 5
    /\ debits = [t \in Txs |-> 0]
OpenAndDebit(t) ==
    /\ debits[t] = 0
    /\ available' = available - 4
    /\ debits' = [debits EXCEPT ![t] = 1]
Next == \E t \in Txs : OpenAndDebit(t)
Spec == Init /\ [][Next]_vars
AvailableNeverNegative == available >= 0
====
"#,
    )
    .unwrap();
    std::fs::write(
        &cfg_path,
        "SPECIFICATION Spec\nCONSTANTS\n  Txs = {t1, t2}\nINVARIANT AvailableNeverNegative\n",
    )
    .unwrap();
    std::fs::write(
        &map_path,
        r#"id_prefix: finding
requires:
  services: [wallet]
concurrency:
  enabled: false
  same_action_groups: [OpenAndDebit]
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "debit-{{param.0}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
"#,
    )
    .unwrap();

    // Sequential counterexample synthesis
    let (code, _, json, stderr) = run_bin(&[
        "synthesize",
        "--spec",
        tla_path.to_str().unwrap(),
        "--cfg",
        cfg_path.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--mode",
        "counterexample",
        "--out",
        seq_out.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "counterexample synthesize failed: {stderr}");
    assert_eq!(json["status"], "synthesized");
    assert_eq!(json["invariant"], "AvailableNeverNegative");
    assert_eq!(json["specs"][0]["steps"], 2);
    assert_eq!(json["specs"][0]["concurrent_groups"], 0);
    let seq_spec =
        ReproductionSpec::parse_str(&std::fs::read_to_string(&seq_out).unwrap()).unwrap();
    assert_eq!(seq_spec.steps.len(), 2);

    // Concurrent flag overrides `concurrency.enabled: false`
    let (ccode, _, cjson, cstderr) = run_bin(&[
        "synthesize",
        "--spec",
        tla_path.to_str().unwrap(),
        "--cfg",
        cfg_path.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--mode",
        "counterexample",
        "--concurrent",
        "--out",
        conc_out.to_str().unwrap(),
    ]);
    assert_eq!(ccode, 0, "concurrent synthesize failed: {cstderr}");
    assert_eq!(cjson["status"], "synthesized");
    assert_eq!(cjson["specs"][0]["steps"], 1);
    assert_eq!(cjson["specs"][0]["concurrent_groups"], 1);
    let conc_spec =
        ReproductionSpec::parse_str(&std::fs::read_to_string(&conc_out).unwrap()).unwrap();
    assert_eq!(conc_spec.steps.len(), 1);
    let Step::HttpConcurrent(step) = &conc_spec.steps[0] else {
        panic!("expected Step::HttpConcurrent");
    };
    assert_eq!(step.requests.len(), 2);
    assert_eq!(step.expect.status, StatusExpect::Single(200));

    // Safe WalletLedger.tla -> status: "no_counterexample" and exit 0.
    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let (ncode, _, njson, nstderr) = run_bin(&[
        "synthesize",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--mode",
        "counterexample",
    ]);
    assert_eq!(
        ncode, 0,
        "safe model counterexample check failed: {nstderr}"
    );
    assert_eq!(njson["status"], "no_counterexample");
    assert!(njson.get("specs").is_none());
}

#[test]
fn cli_suite_uncovered_mode_synthesizes_and_runs_from_suite_json() {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("action_map.yaml");
    let suite_path = tmp.path().join("suite.json");
    let out_dir = tmp.path().join("uncovered-specs");
    std::fs::write(&map_path, wallet_action_map_without_explicit_spec()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let wallet_cfg = repo_root().join("examples/python-wallet/WalletLedger.cfg");

    let suite_json = serde_json::json!({
        "formal_coverage": [
            {
                "spec": "WalletLedger.tla",
                "spec_path": display_path_str(&wallet_tla),
                "cfg_path": display_path_str(&wallet_cfg),
                "uncovered_actions": [
                    {
                        "action": "Refund",
                        "status": "found",
                        "unreachable_within_budget": false,
                        "witness": [
                            {
                                "state": {
                                    "available": 10,
                                    "status": {"t1": "NONE", "t2": "NONE"},
                                    "debits": {"t1": 0, "t2": 0},
                                    "refunds": {"t1": 0, "t2": 0}
                                }
                            },
                            {
                                "action": "OpenAndDebit",
                                "action_label": "OpenAndDebit(t1)",
                                "state": {
                                    "available": 6,
                                    "status": {"t1": "PROCESSING", "t2": "NONE"},
                                    "debits": {"t1": 1, "t2": 0},
                                    "refunds": {"t1": 0, "t2": 0}
                                }
                            },
                            {
                                "action": "Approve",
                                "action_label": "Approve(t1)",
                                "state": {
                                    "available": 6,
                                    "status": {"t1": "APPROVED", "t2": "NONE"},
                                    "debits": {"t1": 1, "t2": 0},
                                    "refunds": {"t1": 0, "t2": 0}
                                }
                            },
                            {
                                "action": "Refund",
                                "action_label": "Refund(t1)",
                                "state": {
                                    "available": 9,
                                    "status": {"t1": "REFUNDED", "t2": "NONE"},
                                    "debits": {"t1": 1, "t2": 0},
                                    "refunds": {"t1": 1, "t2": 0}
                                }
                            }
                        ]
                    }
                ]
            }
        ]
    });
    std::fs::write(
        &suite_path,
        serde_json::to_string_pretty(&suite_json).unwrap(),
    )
    .unwrap();

    let (code, _, json, stderr) = run_bin(&[
        "synthesize",
        "--mode",
        "suite-uncovered",
        "--suite",
        suite_path.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--out",
        out_dir.to_str().unwrap(),
    ]);
    assert_eq!(code, 0, "suite-uncovered failed: {stderr}");
    assert_eq!(json["status"], "synthesized");
    assert_eq!(json["specs"].as_array().unwrap().len(), 1);

    let generated_file = out_dir.join("wallet-synth-refund.yaml");
    assert!(generated_file.is_file());
    let parsed =
        ReproductionSpec::parse_str(&std::fs::read_to_string(&generated_file).unwrap()).unwrap();
    assert_eq!(parsed.steps.len(), 3);

    if !has_python3() {
        return;
    }

    // Also prove the suite-uncovered synthesized YAML executes cleanly against server.py!
    let port = free_loopback_port();
    let cfg_path = write_isolated_wallet_config(tmp.path(), port);
    let workdir = tmp.path().join("workdir");
    let evidence_out = tmp.path().join("evidence");

    let (rcode, _, rjson, rerr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        generated_file.to_str().unwrap(),
        "--out",
        evidence_out.to_str().unwrap(),
    ]);
    assert_eq!(rcode, 0, "run on suite-uncovered YAML failed: {rerr}");
    assert_eq!(rjson["outcome"], "pass");
    assert_eq!(rjson["formal"]["status"], "conforms");
}

#[test]
fn cli_synthesize_rejects_invalid_inputs_with_exit_3() {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("map.yaml");
    std::fs::write(&map_path, wallet_action_map_without_explicit_spec()).unwrap();
    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");

    // Missing --target-action in action mode
    let (code, _, _, _) = run_bin(&[
        "synthesize",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--mode",
        "action",
    ]);
    assert_eq!(code, 3);

    // Missing --suite in suite-uncovered mode
    let (code, _, _, _) = run_bin(&[
        "synthesize",
        "--map",
        map_path.to_str().unwrap(),
        "--mode",
        "suite-uncovered",
    ]);
    assert_eq!(code, 3);

    // Zero --max-states
    let (code, _, _, _) = run_bin(&[
        "synthesize",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--max-states",
        "0",
    ]);
    assert_eq!(code, 3);
}
