//! End-to-end CLI tests for `anabasis explore` (Slice 12 / v2.2):
//! 1. Clean `WalletLedger` loopback HTTP API:
//!    `anabasis explore --iterations 12 --seed 7` -> exit `0`, `bugs_found == 0`,
//!    `coverage_pct == 100.0` (covers all 4 TLA+ actions automatically with zero
//!    pre-written test YAMLs), writes `explore.json` and `explore.md`.
//! 2. Buggy API with concurrent double-refund race (zero pre-written test YAML):
//!    `anabasis explore --iterations 25 --concurrency 0.5 --seed 7` discovers the
//!    concurrency bug -> exit `1`, shrinks the trace (`shrunk_steps <= original_steps`),
//!    writes `repro-1.yaml` + dual-track `repro-1-replay.{html,md}`, and closed-loop
//!    `anabasis run repro-1.yaml` reproduces exit `1` (`fail`) against the buggy server
//!    while passing (`exit 0`, `conforms`) against a clean server.
//! 3. Buggy API with concurrent overdraft leaving `available < 0`:
//!    `anabasis explore --iterations 25 --concurrency 0.5 --seed 7` discovers the
//!    race -> exit `1`, shrinks to the minimal 1-step `http_concurrent` race, writes
//!    `repro-1.yaml` + `repro-1-replay.html`, and `anabasis run repro-1.yaml` exits `1`.
//! 4. CLI input validation (exit `3`), unreachable environment (exit `2`), and
//!    seed determinism.

mod support;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::spec::{ReproductionSpec, Step};
use serde_json::{Value, json};
use support::wallet::{WalletMode, WalletServer};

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

fn write_wallet_config(dir: &Path, port: u16) -> PathBuf {
    let cfg_path = dir.join("anabasis.yaml");
    let cfg = format!(
        r#"version: 2

services:
  wallet:
    url: http://127.0.0.1:{port}
    healthcheck:
      path: /health
      status: 200
      timeout_s: 5

formal:
  default_hidden: 0
  default_stutter: true
  default_limit: 50000
"#
    );
    std::fs::write(&cfg_path, cfg).unwrap();
    cfg_path
}

fn wallet_action_map_yaml() -> &'static str {
    r#"id_prefix: wallet-explore
source: WalletLedger.tla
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
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect:
      status: 200
      body:
        - { path: available, equals: "{{state.available}}" }
        - { path: "status.{{param.0}}", equals: "{{state.status.{{param.0}}}}" }
  Approve:
    POST: wallet/tx/approve
    body: { tx: "{{param.0}}" }
    expect:
      status: 200
      body:
        - { path: available, equals: "{{state.available}}" }
        - { path: "status.{{param.0}}", equals: "{{state.status.{{param.0}}}}" }
  FailAndReverse:
    POST: wallet/tx/fail
    body: { tx: "{{param.0}}" }
    expect:
      status: 200
      body:
        - { path: available, equals: "{{state.available}}" }
        - { path: "status.{{param.0}}", equals: "{{state.status.{{param.0}}}}" }
  Refund:
    POST: wallet/tx/refund
    body: { tx: "{{param.0}}" }
    expect:
      status: 200
      body:
        - { path: available, equals: "{{state.available}}" }
        - { path: "status.{{param.0}}", equals: "{{state.status.{{param.0}}}}" }
        - { path: "refunds.{{param.0}}", equals: "{{state.refunds.{{param.0}}}}" }
"#
}

// -----------------------------------------------------------------------------
// E2E Test 1: Clean API -> exit 0, 0 bugs, 100% TLA+ action coverage!
// -----------------------------------------------------------------------------

#[test]
fn explore_clean_wallet_api_achieves_full_coverage_exit_0() {
    let server = WalletServer::start(WalletMode::Clean);
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = write_wallet_config(tmp.path(), server.port);
    let map_path = tmp.path().join("action_map.yaml");
    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("explore-out");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");

    let (code, _stdout, json, stderr) = run_bin(&[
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
        "12",
        "--max-depth",
        "8",
        "--seed",
        "7",
        "--concurrency",
        "0.35",
        "--out",
        out_dir.to_str().unwrap(),
    ]);

    assert_eq!(
        code, 0,
        "expected clean WalletLedger API explore to exit 0:\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["seed"], 7);
    assert_eq!(json["iterations"], 12);
    assert_eq!(json["bugs_found"], 0);
    assert_eq!(json["inconclusive_runs"], 0);
    assert_eq!(json["total_actions"], 4);
    assert_eq!(json["coverage_pct"], 100.0);
    assert_eq!(
        json["covered_actions"],
        json!(["Approve", "FailAndReverse", "OpenAndDebit", "Refund"])
    );
    assert_eq!(json["uncovered_actions"], json!([]));
    assert!(
        json["unique_states"].as_u64().unwrap() >= 5,
        "expected multiple unique TLA+ states, got {}",
        json["unique_states"]
    );
    assert_eq!(json["shrunk_repros"].as_array().unwrap().len(), 0);

    // Verify explore.json and explore.md written on disk.
    let disk_json_path = out_dir.join("explore.json");
    let disk_md_path = out_dir.join("explore.md");
    assert!(disk_json_path.is_file());
    assert!(disk_md_path.is_file());
    let disk_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&disk_json_path).unwrap()).unwrap();
    assert_eq!(disk_json["coverage_pct"], 100.0);
    assert_eq!(disk_json["bugs_found"], 0);

    let disk_md = std::fs::read_to_string(&disk_md_path).unwrap();
    assert!(disk_md.contains("Anabasis Explore Report"));
    assert!(disk_md.contains("4/4 (100.0%)"));
    assert!(disk_md.contains("No bugs discovered."));

    // Determinism check: two sequential runs with the exact same seed yield
    // identical unique_states, covered_actions, and coverage_pct.
    let out_dir_det_a = tmp.path().join("explore-det-a");
    let out_dir_det_b = tmp.path().join("explore-det-b");
    let (code_a, _, json_a, stderr_a) = run_bin(&[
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
        "8",
        "--max-depth",
        "6",
        "--seed",
        "7",
        "--concurrency",
        "0.0",
        "--out",
        out_dir_det_a.to_str().unwrap(),
    ]);
    let (code_b, _, json_b, stderr_b) = run_bin(&[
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
        "8",
        "--max-depth",
        "6",
        "--seed",
        "7",
        "--concurrency",
        "0.0",
        "--out",
        out_dir_det_b.to_str().unwrap(),
    ]);
    assert_eq!(code_a, 0, "det run A failed:\n{stderr_a}");
    assert_eq!(code_b, 0, "det run B failed:\n{stderr_b}");
    assert_eq!(json_a["unique_states"], json_b["unique_states"]);
    assert_eq!(json_a["covered_actions"], json_b["covered_actions"]);
    assert_eq!(json_a["coverage_pct"], json_b["coverage_pct"]);
}

// -----------------------------------------------------------------------------
// E2E Test 2: Buggy API (double-refund concurrency race) — ZERO pre-written YAML!
// Discovers bug -> shrinks -> writes repro-1.yaml + dual-track replay ->
// closed-loop `anabasis run repro-1.yaml` reproduces exit 1 (Fail) on buggy server
// and exit 0 (Pass / conforms) on clean server!
// -----------------------------------------------------------------------------

#[test]
fn explore_discovers_and_shrinks_double_refund_race_and_closed_loop_run_reproduces() {
    let buggy_server = WalletServer::start(WalletMode::DoubleRefundRace);
    let tmp = tempfile::tempdir().unwrap();
    let buggy_cfg = write_wallet_config(tmp.path(), buggy_server.port);
    let map_path = tmp.path().join("action_map.yaml");
    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("explore-bug-refund");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");

    let (code, _stdout, json, stderr) = run_bin(&[
        "--config",
        buggy_cfg.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "25",
        "--max-depth",
        "8",
        "--concurrency",
        "0.5",
        "--seed",
        "7",
        "--shrink-budget",
        "20",
        "--out",
        out_dir.to_str().unwrap(),
    ]);

    assert_eq!(
        code, 1,
        "expected explore to discover double-refund race bug (exit 1):\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["bugs_found"], 1);
    let repros = json["shrunk_repros"].as_array().unwrap();
    assert_eq!(repros.len(), 1);
    let bug = &repros[0];
    assert_eq!(bug["id"], "bug-1");
    let original_steps = bug["original_steps"].as_u64().unwrap();
    let shrunk_steps = bug["shrunk_steps"].as_u64().unwrap();
    assert!(
        shrunk_steps <= original_steps,
        "expected shrunk_steps ({shrunk_steps}) <= original_steps ({original_steps})"
    );
    assert_eq!(
        shrunk_steps, 3,
        "minimal double-refund trace should shrink to 3 steps (Open -> Approve -> concurrent Refund x2), got {shrunk_steps} (orig {original_steps})"
    );
    assert_eq!(bug["yaml_path"], "repro-1.yaml");
    assert_eq!(bug["replay_path"], "repro-1-replay.html");

    // Verify generated YAML is valid and contains the minimal 2-way `http_concurrent` race.
    let repro_yaml_path = out_dir.join("repro-1.yaml");
    assert!(repro_yaml_path.is_file());
    let raw_yaml = std::fs::read_to_string(&repro_yaml_path).unwrap();
    let parsed_spec =
        ReproductionSpec::parse_str(&raw_yaml).expect("shrunk repro-1.yaml must parse cleanly");
    assert_eq!(parsed_spec.steps.len(), 3);
    let has_concurrent_pair = parsed_spec
        .steps
        .iter()
        .any(|s| matches!(s, Step::HttpConcurrent(c) if c.requests.len() == 2));
    assert!(
        has_concurrent_pair,
        "expected minimal 2-request http_concurrent step in shrunk YAML:\n{raw_yaml}"
    );

    // Verify dual-track replay artifacts exist and embed formal + concrete tracks.
    let replay_html_path = out_dir.join("repro-1-replay.html");
    let replay_md_path = out_dir.join("repro-1-replay.md");
    assert!(replay_html_path.is_file());
    assert!(replay_md_path.is_file());
    let replay_html = std::fs::read_to_string(&replay_html_path).unwrap();
    assert!(replay_html.contains("formal_track"));
    assert!(replay_html.contains("http_concurrent"));

    // Verify explore.md links to repro-1.yaml and repro-1-replay.html.
    let explore_md = std::fs::read_to_string(out_dir.join("explore.md")).unwrap();
    assert!(explore_md.contains("repro-1.yaml"));
    assert!(explore_md.contains("repro-1-replay.html"));

    // Closed-loop proof 1: `anabasis run <repro-1.yaml>` against the SAME buggy server -> exit 1 (Fail)!
    let run_buggy_out = tmp.path().join("repro-run-buggy");
    let (rcode, _rout, rjson, rerr) = run_bin(&[
        "--config",
        buggy_cfg.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        repro_yaml_path.to_str().unwrap(),
        "--out",
        run_buggy_out.to_str().unwrap(),
    ]);
    assert_eq!(
        rcode, 1,
        "closed-loop `anabasis run repro-1.yaml` on buggy server must exit 1 (Fail):\nstdout:\n{rjson}\nstderr:\n{rerr}\nyaml:\n{raw_yaml}"
    );
    assert_eq!(rjson["outcome"], "fail");

    // Closed-loop proof 2: the EXACT same `repro-1.yaml` PASSES (exit 0, conforms) on a clean server!
    let clean_server = WalletServer::start(WalletMode::Clean);
    let clean_dir = tmp.path().join("clean-cfg-dir");
    std::fs::create_dir_all(&clean_dir).unwrap();
    let clean_cfg = write_wallet_config(&clean_dir, clean_server.port);
    let run_clean_out = tmp.path().join("repro-run-clean");
    let (ccode, _cout, cjson, cerr) = run_bin(&[
        "--config",
        clean_cfg.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        repro_yaml_path.to_str().unwrap(),
        "--out",
        run_clean_out.to_str().unwrap(),
    ]);
    assert_eq!(
        ccode, 0,
        "shrunk repro-1.yaml must PASS on clean server:\nstdout:\n{cjson}\nstderr:\n{cerr}\nyaml:\n{raw_yaml}"
    );
    assert_eq!(cjson["outcome"], "pass");
    assert_eq!(cjson["formal"]["status"], "conforms");
}

/// A forbidden call: the report line, and a repro that fails on its own and passes on a clean API.
#[test]
fn explore_asks_for_what_the_model_forbids_and_its_repro_stands_alone() {
    let cases = [
        (
            WalletMode::RefundWithoutApproval,
            "the API answered 200 and changed available from 6 to 9",
        ),
        (
            WalletMode::RefusedRefundTakesEffect,
            "the API answered 409 and changed available from 6 to 9",
        ),
        // Two refunds at once would find it too, so this one runs without concurrency.
        (
            WalletMode::RefundCrashes,
            "the API did not refuse it: expected status one of [2xx, 4xx], got 500",
        ),
    ];
    for (mode, answer) in cases {
        let server = WalletServer::start(mode);
        let tmp = tempfile::tempdir().unwrap();
        let cfg = write_wallet_config(tmp.path(), server.port);
        let map_path = tmp.path().join("action_map.yaml");
        std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();
        let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
        let workdir = tmp.path().join("workdir");
        let out_dir = tmp.path().join("out");
        let run = |cfg: &Path, args: &[&str]| {
            let global = ["--config", cfg.to_str().unwrap(), "--workdir"];
            let workdir = [workdir.to_str().unwrap()];
            run_bin(&[&global[..], &workdir[..], args].concat())
        };
        let (code, _, json, stderr) = run(
            &cfg,
            &[
                "explore",
                "--spec",
                wallet_tla.to_str().unwrap(),
                "--map",
                map_path.to_str().unwrap(),
                "--concurrency",
                "0",
                "--out",
                out_dir.to_str().unwrap(),
            ],
        );
        assert_eq!(code, 1, "{mode:?}: {json}\n{stderr}");
        assert!(json["forbidden_calls"].as_u64().unwrap() > 0);
        let bug = &json["shrunk_repros"][0];
        let summary = bug["summary"].as_str().unwrap();
        assert!(summary.starts_with("Refund(t"), "{summary}");
        assert!(summary.contains("where the model forbids it (status[t] = "));
        assert!(summary.contains(answer), "{summary}");
        assert!(!summary.contains('\n'));
        // A 500 comes in any state the refund is not possible in; the others need an open one.
        let steps = bug["shrunk_steps"].as_u64().unwrap();
        let crash = mode == WalletMode::RefundCrashes;
        assert_eq!(steps, if crash { 1 } else { 2 }, "{mode:?}: {bug}");

        let repro = out_dir.join("repro-1.yaml");
        let yaml = std::fs::read_to_string(&repro).unwrap();
        let (code, _, json, stderr) = run(&cfg, &["run", repro.to_str().unwrap()]);
        assert_eq!(code, 1, "{mode:?}: {json}\n{stderr}\n{yaml}");
        let clean = WalletServer::start(WalletMode::Clean);
        let clean_dir = tmp.path().join("clean");
        std::fs::create_dir_all(&clean_dir).unwrap();
        let clean_cfg = write_wallet_config(&clean_dir, clean.port);
        let (code, _, json, stderr) = run(&clean_cfg, &["run", repro.to_str().unwrap()]);
        assert_eq!(code, 0, "{mode:?}: {json}\n{stderr}\n{yaml}");
    }
}

// -----------------------------------------------------------------------------
// E2E Test 3: Buggy API with concurrent OpenAndDebit overdraft (available < 0)
// -----------------------------------------------------------------------------

#[test]
fn explore_discovers_concurrent_overdraft_and_shrinks_to_single_race_step() {
    let buggy_server = WalletServer::start(WalletMode::ConcurrentOverdraft);
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = write_wallet_config(tmp.path(), buggy_server.port);
    let map_path = tmp.path().join("action_map.yaml");
    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("explore-bug-overdraft");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    // Override InitialBalance = 5 so only 1 OpenAndDebit (Required=4) is legally allowed.
    let overdraft_cfg = tmp.path().join("Overdraft.cfg");
    std::fs::write(
        &overdraft_cfg,
        r#"SPECIFICATION Spec
CONSTANTS
    Txs = {t1, t2}
    InitialBalance = 5
    Amount = 3
    Fee = 1
INVARIANTS
    AvailableNeverNegative
    DebitAtMostOnce
    RefundAtMostOnce
"#,
    )
    .unwrap();

    let (code, _stdout, json, stderr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--cfg",
        overdraft_cfg.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "25",
        "--max-depth",
        "6",
        "--concurrency",
        "0.5",
        "--seed",
        "7",
        "--shrink-budget",
        "20",
        "--out",
        out_dir.to_str().unwrap(),
    ]);

    assert_eq!(
        code, 1,
        "expected explore to discover concurrent overdraft race (exit 1):\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["bugs_found"], 1);
    let bug = &json["shrunk_repros"][0];
    let original_steps = bug["original_steps"].as_u64().unwrap();
    let shrunk_steps = bug["shrunk_steps"].as_u64().unwrap();
    assert!(shrunk_steps <= original_steps);
    assert_eq!(
        shrunk_steps, 1,
        "concurrent overdraft should shrink to 1 single http_concurrent step, got {shrunk_steps}"
    );

    let repro_yaml_path = out_dir.join("repro-1.yaml");
    assert!(repro_yaml_path.is_file());
    assert!(out_dir.join("repro-1-replay.html").is_file());

    // Closed-loop proof: `anabasis run repro-1.yaml` reproduces exit 1 (Fail)!
    let run_out = tmp.path().join("repro-overdraft-run");
    let (rcode, _, rjson, rerr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        repro_yaml_path.to_str().unwrap(),
        "--out",
        run_out.to_str().unwrap(),
    ]);
    assert_eq!(
        rcode, 1,
        "closed-loop run of overdraft repro-1.yaml must exit 1:\nstdout:\n{rjson}\nstderr:\n{rerr}"
    );
    assert_eq!(rjson["outcome"], "fail");
}

// -----------------------------------------------------------------------------
// E2E Test 4: Invalid inputs (exit 3) & unreachable service (exit 2)
// -----------------------------------------------------------------------------

#[test]
fn explore_invalid_inputs_exit_3_and_unreachable_service_exit_2() {
    let tmp = tempfile::tempdir().unwrap();
    let dead_port = free_loopback_port();
    let cfg_path = write_wallet_config(tmp.path(), dead_port);
    let map_path = tmp.path().join("action_map.yaml");
    let workdir = tmp.path().join("workdir");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();

    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");

    // Invalid flags -> exit 3
    for bad_args in [
        vec!["--iterations", "0"],
        vec!["--max-depth", "0"],
        vec!["--concurrency", "-0.1"],
        vec!["--concurrency", "1.5"],
        vec!["--max-bugs", "0"],
    ] {
        let mut args = vec![
            "--config",
            cfg_path.to_str().unwrap(),
            "--workdir",
            workdir.to_str().unwrap(),
            "explore",
            "--spec",
            wallet_tla.to_str().unwrap(),
            "--map",
            map_path.to_str().unwrap(),
        ];
        args.extend(bad_args.iter().copied());
        let (code, _, _, stderr) = run_bin(&args);
        assert_eq!(
            code, 3,
            "expected exit 3 for {bad_args:?}, got {code}; stderr={stderr}"
        );
    }

    // Missing .tla -> exit 3
    let missing_tla = tmp.path().join("DoesNotExist.tla");
    let (code, _, _, _) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        missing_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
    ]);
    assert_eq!(code, 3);

    // Invalid action_map.yaml -> exit 3
    let bad_map = tmp.path().join("bad_map.yaml");
    std::fs::write(&bad_map, "not_valid_key: true\n").unwrap();
    let (code, _, _, _) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        bad_map.to_str().unwrap(),
    ]);
    assert_eq!(code, 3);

    // Valid inputs against unreachable loopback port (fast timeout=1s) -> exit 2 (Inconclusive)
    let fast_cfg_path = tmp.path().join("anabasis-down.yaml");
    std::fs::write(
        &fast_cfg_path,
        format!(
            r#"version: 2
services:
  wallet:
    url: http://127.0.0.1:{dead_port}
    healthcheck:
      path: /health
      status: 200
      timeout_s: 1
"#
        ),
    )
    .unwrap();
    let down_out = tmp.path().join("explore-down");
    let (code, _, json, stderr) = run_bin(&[
        "--config",
        fast_cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "1",
        "--out",
        down_out.to_str().unwrap(),
    ]);
    assert_eq!(
        code, 2,
        "expected exit 2 (Inconclusive) for unreachable service:\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["bugs_found"], 0);
    assert_eq!(json["inconclusive_runs"], 1);
}

// -----------------------------------------------------------------------------
// E2E Test 5: Formal invariant violation (`formal_invariant` + `invariant_name`)
// and strict shrinking (`shrunk_steps < original_steps`)
// -----------------------------------------------------------------------------

#[test]
fn explore_reports_formal_invariant_name_and_strictly_shrinks_trace() {
    // Use a TLA+ spec whose Next permits debiting below 0 so `everystate::conform`
    // explicitly classifies the overdraft state as `FormalStatus::Invariant`
    // ("AvailableNeverNegative"), and verify `explore` records `formal_invariant`,
    // `invariant_name == "AvailableNeverNegative"`, and shrinks a multi-step trace.
    let server = WalletServer::start(WalletMode::ConcurrentOverdraft);
    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = write_wallet_config(tmp.path(), server.port);
    let workdir = tmp.path().join("workdir");
    let out_dir = tmp.path().join("explore-inv");

    let tla_path = tmp.path().join("WalletInv.tla");
    let tla_cfg_path = tmp.path().join("WalletInv.cfg");
    let map_path = tmp.path().join("inv_map.yaml");

    std::fs::write(
        &tla_path,
        r#"---- MODULE WalletInv ----
EXTENDS Integers
CONSTANTS Txs
VARIABLES available, status, debits, refunds
vars == <<available, status, debits, refunds>>

Init ==
    /\ available = 5
    /\ status = [t \in Txs |-> "NONE"]
    /\ debits = [t \in Txs |-> 0]
    /\ refunds = [t \in Txs |-> 0]

OpenAndDebit(t) ==
    /\ status[t] = "NONE"
    /\ available' = available - 4
    /\ status' = [status EXCEPT ![t] = "PROCESSING"]
    /\ debits' = [debits EXCEPT ![t] = @ + 1]
    /\ UNCHANGED refunds

Approve(t) ==
    /\ status[t] = "PROCESSING"
    /\ status' = [status EXCEPT ![t] = "APPROVED"]
    /\ UNCHANGED <<available, debits, refunds>>

Next == \E t \in Txs : OpenAndDebit(t) \/ Approve(t)
Spec == Init /\ [][Next]_vars
AvailableNeverNegative == available >= 0
====
"#,
    )
    .unwrap();

    std::fs::write(
        &tla_cfg_path,
        "SPECIFICATION Spec\nCONSTANTS\n  Txs = {t1, t2}\nINVARIANT AvailableNeverNegative\n",
    )
    .unwrap();

    std::fs::write(
        &map_path,
        r#"id_prefix: wallet-inv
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
        t1: { from: probe.wallet_state.status.t1 }
        t2: { from: probe.wallet_state.status.t2 }
      debits:
        t1: { from: probe.wallet_state.debits.t1, as: int }
        t2: { from: probe.wallet_state.debits.t2, as: int }
      refunds:
        t1: { from: probe.wallet_state.refunds.t1, as: int }
        t2: { from: probe.wallet_state.refunds.t2, as: int }
calls:
  OpenAndDebit:
    POST: wallet/tx/open
    body: { tx: "{{param.0}}" }
    expect: [200, 409]
    refused: [409]
  Approve:
    POST: wallet/tx/approve
    body: { tx: "{{param.0}}" }
    expect: 200
"#,
    )
    .unwrap();

    let (code, _, json, stderr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "explore",
        "--spec",
        tla_path.to_str().unwrap(),
        "--cfg",
        tla_cfg_path.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "20",
        "--max-depth",
        "6",
        "--concurrency",
        "0.6",
        "--seed",
        "11",
        "--shrink-budget",
        "20",
        "--out",
        out_dir.to_str().unwrap(),
    ]);

    assert_eq!(
        code, 1,
        "expected formal invariant violation (exit 1):\nstdout:\n{json}\nstderr:\n{stderr}"
    );
    assert_eq!(json["bugs_found"], 1);
    let bug = &json["shrunk_repros"][0];
    assert_eq!(bug["kind"], "formal_invariant");
    assert_eq!(bug["formal_status"], "invariant");
    assert_eq!(bug["invariant_name"], "AvailableNeverNegative");
    assert_eq!(bug["shrunk_steps"], 1);
    assert!(bug["shrunk_steps"].as_u64().unwrap() <= bug["original_steps"].as_u64().unwrap());

    // Closed-loop verification via `anabasis run`.
    let repro_yaml = out_dir.join("repro-1.yaml");
    let (rcode, _, rjson, rerr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "--workdir",
        workdir.to_str().unwrap(),
        "run",
        repro_yaml.to_str().unwrap(),
    ]);
    assert_eq!(rcode, 1, "repro-1.yaml must fail on buggy server: {rerr}");
    assert_eq!(rjson["outcome"], "fail");
    assert_eq!(rjson["formal"]["status"], "invariant");
}

/// The service of this project says on disk when it starts.
#[test]
fn an_action_map_with_errors_is_refused_with_all_of_them_before_a_service_starts() {
    let tmp = tempfile::tempdir().unwrap();
    let example = repo_root().join("examples/python-wallet");
    let map = r#"
requires: { services: [wallet] }
formal:
  probes: { s: { type: http, service: wallet, method: GET, path: /state } }
  initial: { probes: [s], state: { available: { from: probe.s.available } } }
calls:
  OpenAndDebit: { POST: wallet/tx/open, expect: { json: { ok: true } } }
  Refund: { POST: wallet/tx/refund, persona: PERSONA, expect: 200 }
internal:
  - Approve: { GET: wallet/state, expect: 200, interval_s: 0.05 }
  - FailAndReverse: { GET: wallet/state, expect: { body: [{ path: a, exists: true }] } }
"#;
    let started = tmp.path().join("started");
    let config = format!(
        "version: 2\nservices:\n  wallet:\n    start: \"touch {}\"\n    port: 1\n    healthcheck: {{ path: /health, timeout_s: 1 }}\n",
        started.display()
    );
    let (config_path, map_path) = (
        tmp.path().join("anabasis.yaml"),
        tmp.path().join("map.yaml"),
    );
    std::fs::write(&config_path, config).unwrap();
    let explore = |map: &str| {
        std::fs::write(&map_path, map).unwrap();
        let tla = example.join("WalletLedger.tla");
        let [config, map, tla] = [&config_path, &map_path, &tla].map(|p| p.to_str().unwrap());
        let (code, _, _, stderr) =
            run_bin(&["--config", config, "explore", "--spec", tla, "--map", map]);
        assert_eq!(code, 3, "{stderr}");
        assert!(!started.exists(), "a service was started");
        stderr
    };
    let stderr = explore(&map.replace("persona: PERSONA, ", ""));
    for part in [
        "3 problems",
        "calls.OpenAndDebit: unknown field `json`",
        "internal.Approve: invalid type: floating point `0.05`",
        "internal.FailAndReverse: missing field `status`",
    ] {
        assert!(stderr.contains(part), "{part}\n{stderr}");
    }
    // What does not agree with `anabasis.yaml` is found then too.
    let map = map
        .replace("{ json: { ok: true } }", "200")
        .replace("0.05", "1");
    let map = map.replace("expect: { body", "expect: { status: 200, body");
    let stderr = explore(&map.replace("PERSONA", "nobody"));
    assert!(
        stderr.contains("calls.Refund: ") && stderr.contains("nobody"),
        "{stderr}"
    );
}

// -----------------------------------------------------------------------------
// `--require`, `--swarm`, `--budget-min` and `--dry-run`
// -----------------------------------------------------------------------------

/// `anabasis explore` on the wallet model with `extra` flags after the common ones.
fn explore_wallet(cfg: &Path, tmp: &Path, out: &Path, extra: &[&str]) -> (i32, Value, String) {
    let map_path = tmp.join("action_map.yaml");
    std::fs::write(&map_path, wallet_action_map_yaml()).unwrap();
    let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
    let mut args = vec![
        "--config",
        cfg.to_str().unwrap(),
        "--workdir",
        tmp.to_str().unwrap(),
        "explore",
        "--spec",
        wallet_tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--out",
        out.to_str().unwrap(),
    ];
    args.extend_from_slice(extra);
    let (code, _, json, stderr) = run_bin(&args);
    (code, json, stderr)
}

/// A walk of one step opens a transaction and goes no further: `Refund` is never reached, every
/// run conforms, and without `--require` that is exit 0 and a line in `gaps` nobody reads.
#[test]
fn explore_required_action_never_seen_is_exit_4_where_it_was_green() {
    let server = WalletServer::start(WalletMode::Clean);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_wallet_config(tmp.path(), server.port);
    let shallow = [
        "--iterations",
        "4",
        "--max-depth",
        "1",
        "--seed",
        "7",
        "--concurrency",
        "0",
    ];
    fn with<'a>(shallow: &[&'a str], more: &[&'a str]) -> Vec<&'a str> {
        [shallow, more].concat()
    }

    let (code, json, stderr) = explore_wallet(
        &cfg,
        tmp.path(),
        &tmp.path().join("a"),
        &with(&shallow, &[]),
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(json["covered_actions"], json!(["OpenAndDebit"]));
    assert!(
        json["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["action"] == "Refund")
    );
    assert!(json.get("missing_required").is_none());

    let out = tmp.path().join("b");
    let (code, json, stderr) = explore_wallet(
        &cfg,
        tmp.path(),
        &out,
        &with(&shallow, &["--require", "Refund"]),
    );
    assert_eq!(code, 4, "{json}\n{stderr}");
    assert_eq!(json["bugs_found"], 0);
    assert_eq!(json["required_actions"], json!(["Refund"]));
    assert_eq!(json["missing_required"][0]["action"], "Refund");
    let why = json["missing_required"][0]["reason"].as_str().unwrap();
    assert!(why.contains("no walk that conforms got to it"), "{why}");
    assert!(stderr.contains("NOT GREEN"), "{stderr}");
    let on_disk: Value =
        serde_json::from_str(&std::fs::read_to_string(out.join("explore.json")).unwrap()).unwrap();
    assert_eq!(on_disk["missing_required"][0]["action"], "Refund");

    // What the service was seen doing is required without trouble, and listing it twice is fine.
    let (code, json, stderr) = explore_wallet(
        &cfg,
        tmp.path(),
        &tmp.path().join("c"),
        &with(
            &shallow,
            &["--require", "OpenAndDebit", "--require", "OpenAndDebit"],
        ),
    );
    assert_eq!(code, 0, "{json}\n{stderr}");
    assert_eq!(json["required_actions"], json!(["OpenAndDebit"]));
    assert!(json.get("missing_required").is_none());

    // A name the model lacks is refused before a service is asked anything.
    let (code, json, stderr) = explore_wallet(
        &cfg,
        tmp.path(),
        &tmp.path().join("d"),
        &with(&shallow, &["--require", "Refnd"]),
    );
    assert_eq!(code, 3, "{json}\n{stderr}");
    assert!(
        stderr.contains("'Refnd' is not an action of the model"),
        "{stderr}"
    );
}

#[test]
fn explore_dry_run_walks_without_a_service_and_budget_zero_is_refused() {
    // No server is started: a dry run asks nothing of the service.
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_wallet_config(tmp.path(), free_loopback_port());
    let dry = [
        "--dry-run",
        "--iterations",
        "10",
        "--max-depth",
        "6",
        "--seed",
        "7",
    ];
    let (code, plan, stderr) = explore_wallet(&cfg, tmp.path(), &tmp.path().join("x"), &dry);
    assert_eq!(code, 0, "{plan}\n{stderr}");
    assert_eq!(plan["walks"], 10);
    assert_eq!(plan["swarm"], false);
    assert_eq!(plan["total_actions"], 4);
    assert!(plan["transitions"].as_u64().unwrap() > 4, "{plan}");
    assert!(plan["actions"].as_array().unwrap().len() >= 3, "{plan}");

    // The same seed reaches the same: the plan is the walks, not a sample of them.
    let (_, again, _) = explore_wallet(&cfg, tmp.path(), &tmp.path().join("y"), &dry);
    assert_eq!(plan, again);

    let swarm = [dry.as_slice(), &["--swarm"]].concat();
    let (code, swarmed, stderr) = explore_wallet(&cfg, tmp.path(), &tmp.path().join("z"), &swarm);
    assert_eq!(code, 0, "{swarmed}\n{stderr}");
    assert_eq!(swarmed["swarm"], true);
    let (_, swarmed_again, _) = explore_wallet(&cfg, tmp.path(), &tmp.path().join("w"), &swarm);
    assert_eq!(swarmed, swarmed_again);

    let (code, _, stderr) = explore_wallet(
        &cfg,
        tmp.path(),
        &tmp.path().join("v"),
        &["--budget-min", "0"],
    );
    assert_eq!(code, 3, "{stderr}");
    assert!(
        stderr.contains("--budget-min must be at least 1"),
        "{stderr}"
    );
}

/// With `--swarm` the same seed gives the same walks, the race is still found, and its repro still
/// fails on its own and passes on a clean service.
#[test]
fn explore_swarm_finds_the_race_and_its_repro_stands_alone() {
    let buggy = WalletServer::start(WalletMode::DoubleRefundRace);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_wallet_config(tmp.path(), buggy.port);
    let out = tmp.path().join("swarm");
    let (code, json, stderr) = explore_wallet(
        &cfg,
        tmp.path(),
        &out,
        &[
            "--swarm",
            "--iterations",
            "60",
            "--max-depth",
            "8",
            "--concurrency",
            "0.5",
            "--seed",
            "7",
            "--shrink-budget",
            "20",
        ],
    );
    assert_eq!(code, 1, "{json}\n{stderr}");
    assert_eq!(json["swarm"], true);
    assert_eq!(json["bugs_found"], 1);

    let repro = out.join("repro-1.yaml");
    let (rcode, _, rjson, rerr) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "--workdir",
        tmp.path().to_str().unwrap(),
        "run",
        repro.to_str().unwrap(),
        "--out",
        tmp.path().join("repro-buggy").to_str().unwrap(),
    ]);
    assert_eq!(rcode, 1, "{rjson}\n{rerr}");

    let clean = WalletServer::start(WalletMode::Clean);
    let clean_dir = tmp.path().join("clean");
    std::fs::create_dir_all(&clean_dir).unwrap();
    let clean_cfg = write_wallet_config(&clean_dir, clean.port);
    let (ccode, _, cjson, cerr) = run_bin(&[
        "--config",
        clean_cfg.to_str().unwrap(),
        "--workdir",
        tmp.path().to_str().unwrap(),
        "run",
        repro.to_str().unwrap(),
        "--out",
        tmp.path().join("repro-clean").to_str().unwrap(),
    ]);
    assert_eq!(ccode, 0, "{cjson}\n{cerr}");
}

// -----------------------------------------------------------------------------
// Walks without an answer
// -----------------------------------------------------------------------------

/// A walk that the environment cut short is made again. If that fails too, it has no answer, and
/// the other walks passing does not make it green.
#[test]
fn explore_with_a_walk_the_environment_cut_short_is_exit_2_unless_accepted() {
    let tmp = tempfile::tempdir().unwrap();
    let flags = ["--iterations", "4", "--concurrency", "0", "--seed", "7"];
    let explore = |drops: usize, name: &str, more: &[&str]| {
        let server = WalletServer::start_dropping(WalletMode::Clean, drops);
        let cfg = write_wallet_config(tmp.path(), server.port);
        let extra = [&flags[..], more].concat();
        explore_wallet(&cfg, tmp.path(), &tmp.path().join(name), &extra)
    };

    // Once: the second try answers, and the report says that there was one.
    let (code, json, stderr) = explore(1, "once", &[]);
    assert_eq!(code, 0, "{json}\n{stderr}");
    assert_eq!(json["status"], "pass");
    assert_eq!(json["inconclusive_runs"], 0);
    assert_eq!(json["repeated_walks"]["walks"], 1);
    assert_eq!(json["repeated_walks"]["answered"], 1);
    assert!(
        stderr.contains("| Repeated Walks | 1 made again"),
        "{stderr}"
    );

    // Both times: three walks passed, and one has no answer.
    let (code, json, stderr) = explore(2, "twice", &[]);
    assert_eq!(code, 2, "{json}\n{stderr}");
    assert_eq!(json["status"], "inconclusive");
    assert_eq!(json["bugs_found"], 0);
    assert_eq!(json["inconclusive_runs"], 1);
    assert_eq!(json["unanswered"][0]["cause"], "environment");
    assert_eq!(json["repeated_walks"]["answered"], 0);
    assert!(stderr.contains("1 of 4 walks gave no answer"), "{stderr}");

    let (code, json, stderr) = explore(2, "few", &["--allow-unanswered", "5%"]);
    assert_eq!(code, 2, "{json}\n{stderr}");
    let (code, json, stderr) = explore(2, "accepted", &["--allow-unanswered", "1"]);
    assert_eq!(code, 0, "{json}\n{stderr}");
    assert_eq!(json["status"], "pass");
    assert_eq!(json["inconclusive_runs"], 1);
    let (code, _, stderr) = explore(0, "bad", &["--allow-unanswered", "some"]);
    assert_eq!(code, 3, "{stderr}");
}

/// `explore` on `WalletOutbox`, whose unobserved deliveries multiply between two reads.
fn explore_outbox(
    mode: WalletMode,
    edit: impl Fn(String) -> String,
    formal: &str,
    seed: usize,
) -> (i32, Value, String) {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corpus");
    let server = WalletServer::start(mode);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_wallet_config(tmp.path(), server.port);
    let map = std::fs::read_to_string(fixtures.join("outbox.map.yaml")).unwrap();
    let map = map.replace("formal:\n", &format!("formal:\n{formal}"));
    let map_path = tmp.path().join("map.yaml");
    std::fs::write(&map_path, map).unwrap();
    let tla = std::fs::read_to_string(fixtures.join("WalletOutbox.tla")).unwrap();
    let tla_path = tmp.path().join("WalletOutbox.tla");
    std::fs::write(&tla_path, edit(tla)).unwrap();
    std::fs::copy(
        fixtures.join("WalletOutbox.cfg"),
        tmp.path().join("WalletOutbox.cfg"),
    )
    .unwrap();
    let (code, _, json, stderr) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "--workdir",
        tmp.path().to_str().unwrap(),
        "explore",
        "--spec",
        tla_path.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "12",
        "--seed",
        &seed.to_string(),
    ]);
    (code, json, stderr)
}

/// With 16 unobserved steps the checker passes its limit in most walks. It used to stop there, and
/// the few walks that passed made it green. Here the deliveries matter to an invariant, so they
/// cannot be left out, and fewer of them explain each walk.
#[test]
fn explore_answers_a_walk_that_fewer_unobserved_steps_explain() {
    for formal in ["", "  invariants: [SentInRange]\n"] {
        let (code, json, stderr) = explore_outbox(WalletMode::Clean, |t| t, formal, 7);
        assert_eq!(code, 0, "{json}\n{stderr}");
        assert_eq!(json["inconclusive_runs"], 0, "{stderr}");
        assert_eq!(json["bugs_found"], 0);
    }
}

/// What the checker could not judge is counted under `limit`, and is never green.
#[test]
fn explore_with_walks_over_the_limit_of_the_checker_is_exit_2() {
    let formal = "  limit: 2\n  invariants: [SentInRange]\n";
    let (code, json, stderr) = explore_outbox(WalletMode::Clean, |t| t, formal, 7);
    assert_eq!(code, 2, "{json}\n{stderr}");
    let without = json["inconclusive_runs"].as_u64().unwrap();
    assert!(without > 0 && without < 12, "some passed: {json}");
    assert_eq!(json["unanswered"][0]["cause"], "limit");
    assert_eq!(json["unanswered"][0]["walks"], without);
    let next = json["unanswered"][0]["next"].as_str().unwrap();
    assert!(next.contains("raise formal.limit"), "{next}");
}

/// The deliveries put the service in thousands of states, and `explore` made no forbidden call after
/// the first transaction: a refund nobody approved was green with each of these seeds.
#[test]
fn explore_asks_for_what_the_model_forbids_whatever_the_internal_actions_do() {
    for seed in [1, 2, 3, 7] {
        let bug = WalletMode::RefundWithoutApproval;
        let (code, json, stderr) = explore_outbox(bug, |t| t, "", seed);
        assert_eq!(code, 1, "seed {seed}: {json}\n{stderr}");
        let summary = json["shrunk_repros"][0]["summary"].as_str().unwrap();
        assert!(summary.contains("PROCESSING"), "{summary}");
        assert!(summary.contains("where the model forbids it"), "{summary}");

        let (code, json, stderr) = explore_outbox(WalletMode::Clean, |t| t, "", seed);
        assert_eq!(code, 0, "seed {seed}: {json}\n{stderr}");
        assert!(json.get("forbidden_skipped").is_none(), "{json}");
    }
}

/// What a call expects of the state after it is no part of its request, and does not keep the other
/// calls from being made.
#[test]
fn explore_makes_forbidden_calls_next_to_one_that_checks_its_answer_against_the_state() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corpus");
    let plain = "tx: \"{{param.0}}\" }, expect: 200 }";
    let checked = "tx: \"{{param.0}}\" }, expect: { status: 200, body: [{ path: available, equals: \"{{state.available}}\" }] } }";
    let map = std::fs::read_to_string(fixtures.join("outbox.map.yaml")).unwrap();
    let map = map.replacen(plain, checked, 1);
    assert!(map.contains("state.available}}"), "{map}");
    let server = WalletServer::start(WalletMode::RefundWithoutApproval);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_wallet_config(tmp.path(), server.port);
    let map_path = tmp.path().join("map.yaml");
    std::fs::write(&map_path, map).unwrap();
    let (code, _, json, stderr) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "--workdir",
        tmp.path().to_str().unwrap(),
        "explore",
        "--spec",
        fixtures.join("WalletOutbox.tla").to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "12",
        "--seed",
        "7",
    ]);
    assert_eq!(code, 1, "{json}\n{stderr}");
}

/// The model allows the call only after 260 steps that nobody sees, more than the checker may
/// assume. A service that took them is right, and is not accused.
#[test]
fn explore_does_not_accuse_a_service_that_may_have_gone_further_than_was_looked_at() {
    let server = WalletServer::start(WalletMode::Clean);
    let tmp = tempfile::tempdir().unwrap();
    let cfg = write_wallet_config(tmp.path(), server.port);
    let tla = tmp.path().join("Ticking.tla");
    let model = r#"---- MODULE Ticking ----
EXTENDS Integers
VARIABLES c, status
Init == c = 0 /\ status = "NONE"
Tick == c < 270 /\ c' = c + 1 /\ UNCHANGED status
Open == c >= 260 /\ status = "NONE" /\ status' = "PROCESSING" /\ UNCHANGED c
Spec == Init /\ [][Tick \/ Open]_<<c, status>>
====
"#;
    std::fs::write(&tla, model).unwrap();
    std::fs::write(tla.with_extension("cfg"), "SPECIFICATION Spec\n").unwrap();
    let map = r#"requires: { services: [wallet] }
formal:
  probes: { wallet_state: { type: http, service: wallet, method: GET, path: /state } }
  observe_defaults:
    probes: [wallet_state]
    state: { status: { from: probe.wallet_state.status.t1 } }
  initial: {}
calls:
  Open: { POST: wallet/tx/open, body: { tx: t1 }, expect: 200 }
internal: [Tick]
"#;
    let map_path = tmp.path().join("map.yaml");
    std::fs::write(&map_path, map).unwrap();
    let (code, _, json, stderr) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "--workdir",
        tmp.path().to_str().unwrap(),
        "explore",
        "--spec",
        tla.to_str().unwrap(),
        "--map",
        map_path.to_str().unwrap(),
        "--iterations",
        "6",
        "--seed",
        "7",
    ]);
    assert_eq!(code, 2, "{json}\n{stderr}");
    assert_eq!(json["bugs_found"], 0);
    assert_eq!(json["unanswered"][0]["cause"], "limit", "{json}");
    // Nor does a walk without an answer count as one that asked.
    assert_eq!(json["forbidden_calls"], 0, "{json}");
    assert_eq!(json["unique_states"], 0, "{json}");
}

/// Here a refund does depend on the deliveries, which the service may have made by the time it
/// arrives. The call is made as the last one of a walk, for the checker to judge, and what is passed
/// over is said.
#[test]
fn explore_says_which_forbidden_calls_it_could_not_make() {
    let guard = "    /\\ refunds[t] = 0\n";
    let staged = |tla: String| {
        assert!(tla.contains(guard));
        let delivered = "    /\\ \\A c \\in Channels : sent[t][c] = Steps\n";
        tla.replace(
            "    /\\ status[t] = \"APPROVED\"\n",
            &format!("    /\\ status[t] = \"APPROVED\"\n{delivered}"),
        )
    };
    let mut passed_over = 0;
    for seed in 1..=4 {
        let (code, json, stderr) = explore_outbox(WalletMode::Clean, staged, "", seed);
        assert_ne!(code, 1, "seed {seed}: a false alarm: {json}\n{stderr}");
        for skipped in json["forbidden_skipped"].as_array().into_iter().flatten() {
            passed_over += 1;
            assert_eq!(skipped["action"], "Refund");
            assert!(stderr.contains("## Forbidden Calls Not Made"), "{stderr}");
        }
        let bug = WalletMode::RefundWithoutApproval;
        let (_, json, _) = explore_outbox(bug, staged, "", seed);
        let asked = json["forbidden_calls"].as_u64().unwrap();
        assert!(asked > 0, "{json}");
    }
    assert!(passed_over > 0);
}

/// `run` over the same model: the clean service gets its answer, and a refund nobody approved is
/// caught. When the deliveries matter to an invariant they cannot be left out, and then it is no
/// proof of a bug: with more of them than the checker could search, the service might be right.
#[test]
fn a_run_over_the_limit_passes_only_with_a_behavior_that_explains_it() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/corpus");
    let tmp = tempfile::tempdir().unwrap();
    for file in ["WalletOutbox.tla", "WalletOutbox.cfg"] {
        std::fs::copy(fixtures.join(file), tmp.path().join(file)).unwrap();
    }
    let yaml = std::fs::read_to_string(fixtures.join("refund-before-approval.yaml")).unwrap();
    let hidden = "WalletOutbox.cfg\n  hidden: 16\n  hidden_actions: [Deliver]";
    let matter = "\n  invariants: [SentInRange]";
    let bug = WalletMode::RefundWithoutApproval;
    for (name, mode, more, exit, status, says) in [
        ("a", WalletMode::Clean, "", 0, "conforms", "Without Deliver"),
        ("b", bug, "", 1, "mismatch", "Without Deliver"),
        ("c", WalletMode::Clean, matter, 0, "conforms", "up to 0"),
        ("d", bug, matter, 2, "limit", "explains the trace"),
    ] {
        let spec = yaml
            .replace("WalletLedger.tla", "WalletOutbox.tla")
            .replace("WalletLedger.cfg", &format!("{hidden}{more}"));
        // With both transactions open, the orders of their deliveries pass the limit.
        let refund = spec.find("  - type: http\n    name: refund").unwrap();
        let (before, refund) = spec.split_at(refund);
        let (head, open) = before.split_at(before.find("  - type: http").unwrap());
        let spec = [head, open, &open.replace("t1", "t2"), refund].concat();
        let spec_path = tmp.path().join("spec.yaml");
        std::fs::write(&spec_path, spec).unwrap();
        let server = WalletServer::start(mode);
        let cfg = write_wallet_config(tmp.path(), server.port);
        let out = tmp.path().join(name);
        let (code, _, json, stderr) = run_bin(&[
            "--config",
            cfg.to_str().unwrap(),
            "--workdir",
            tmp.path().to_str().unwrap(),
            "run",
            spec_path.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ]);
        assert_eq!(code, exit, "{name}: {json}\n{stderr}");
        assert_eq!(json["formal"]["status"], status, "{name}");
        let formal = std::fs::read_to_string(out.join("formal.json")).unwrap();
        assert!(formal.contains(says), "{name}: {formal}");
    }
}
