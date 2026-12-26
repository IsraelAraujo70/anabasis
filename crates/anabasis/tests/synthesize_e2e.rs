//! End-to-end CLI tests for `anabasis synthesize` (Slice 8A):
//! 1. Closed-loop E2E against `examples/python-wallet/server.py`:
//!    `anabasis synthesize --spec examples/python-wallet/WalletLedger.tla --map <map> --mode action --target-action Refund --out <tmp.yaml>`
//!    followed by `anabasis run <tmp.yaml>` against the real Python server,
//!    proving exit `0` (`Pass`), `formal.status == "conforms"`, and `Refund` covered.
//! 2. Closed-loop `run <DIR>` -> `suite.json` -> `anabasis synthesize --mode suite-uncovered`
//!    -> `anabasis run` covering the previously uncovered `Refund` action.
//! 3. Counterexample mode via CLI on both a violable model (`status: "synthesized"`)
//!    and a safe model (`status: "no_counterexample"`, exit `0`).
//! 4. Concurrent grouping via `--concurrent` CLI flag producing a valid `http_concurrent` step.
//! 5. Invalid CLI inputs returning exit `3`.

#[path = "support/cli.rs"]
mod cli;
#[path = "support/live_env.rs"]
mod live_env;
#[path = "support/ports.rs"]
mod ports;

use anabasis::spec::{ReproductionSpec, StatusExpect, Step};
use cli::{
    WALLET_ACTION_MAP_YAML, display_path_str, repo_root, run_bin, write_isolated_wallet_config,
};
use serde_json::Value;

#[test]
fn synthesize_refund_and_execute_against_real_python_wallet_server() {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("action_map.yaml");
    let synth_yaml_path = tmp.path().join("synth-refund.yaml");
    std::fs::write(&map_path, WALLET_ACTION_MAP_YAML).unwrap();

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

    if !live_env::require_python3("live python-wallet run") {
        return;
    }

    // 2. Execute the freshly synthesized YAML for real against examples/python-wallet/server.py!
    let port = ports::free_port();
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
formal:
  probes:
    st: { type: http, service: wallet, method: GET, path: /state }
  initial: { probes: [st], state: { available: { from: probe.st.available, as: int } } }
concurrency:
  enabled: false
  same_action_groups: [OpenAndDebit]
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect: 200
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

    // A search that stopped at its limit: "not found" is no answer.
    let (code, _, json, stderr) = run_bin(&[
        "synthesize",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--target-action",
        "Refund",
        "--max-depth",
        "1",
    ]);
    assert_eq!(code, 2, "{json}\n{stderr}");
    assert_eq!(json["status"], "unreachable_within_budget");
    assert_eq!(json["budget_exceeded"], true);

    // This model has 8,508,889 states, and `--max-states` used to let the search see them all.
    let fixtures = repo_root().join("crates/anabasis/tests/fixtures/corpus");
    let outbox = |limit: &[&str]| {
        let (tla, map) = (
            fixtures.join("WalletOutbox.tla"),
            fixtures.join("outbox.map.yaml"),
        );
        let mut args = vec!["synthesize", "--spec", tla.to_str().unwrap()];
        args.extend(["--map", map.to_str().unwrap(), "--mode", "counterexample"]);
        args.extend(limit);
        run_bin(&args)
    };
    for limit in [["--max-states", "1000"], ["--max-depth", "3"]] {
        let (code, _, json, stderr) = outbox(&limit);
        assert_eq!(code, 2, "{limit:?}: {json}\n{stderr}");
        assert_eq!(json["budget_exceeded"], true, "{json}");
        let seen = json["states_explored"].as_u64().unwrap();
        assert!(seen < 20_000, "{limit:?}: {seen} states");
    }
}

#[test]
fn cli_suite_uncovered_mode_synthesizes_and_runs_from_suite_json() {
    let tmp = tempfile::tempdir().unwrap();
    let map_path = tmp.path().join("action_map.yaml");
    let suite_path = tmp.path().join("suite.json");
    let out_dir = tmp.path().join("uncovered-specs");
    std::fs::write(&map_path, WALLET_ACTION_MAP_YAML).unwrap();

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

    if !live_env::require_python3("live suite-uncovered python-wallet run") {
        return;
    }

    // Also prove the suite-uncovered synthesized YAML executes cleanly against server.py!
    let port = ports::free_port();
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
    std::fs::write(&map_path, WALLET_ACTION_MAP_YAML).unwrap();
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
