//! Planted-bug corpus: a small wallet service with bugs that can be switched on, and what each
//! `anabasis` command has to say about each of them, with the default configuration.

mod support;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use serde_json::Value;
use support::wallet::{WalletMode, WalletServer};

#[derive(Clone, Copy)]
enum Cmd {
    /// `anabasis run <fixtures/corpus/NAME.yaml>`
    Run(&'static str),
    /// `anabasis explore` on the wallet model, with a fixed seed.
    Explore,
    /// The same, with an action map that declares every action idempotent.
    ExploreIdempotent,
    /// The same, with `fixtures/corpus/NAME.map.yaml`.
    ExploreMap(&'static str),
}

struct Row {
    bug: WalletMode,
    cmd: Cmd,
    exit: i32,
    /// `run`: the status in `formal.json`. `explore`: the number of bugs found.
    expect: &'static str,
}

const fn row(bug: WalletMode, cmd: Cmd, exit: i32, expect: &'static str) -> Row {
    Row {
        bug,
        cmd,
        exit,
        expect,
    }
}

use Cmd::{Explore, ExploreIdempotent, ExploreMap, Run};
use WalletMode::{
    AcksWithoutEffect, ApproveRevivesFailed, ApprovesByItself, Clean, DoubleDebitRace,
    DoubleRefundRace, FailsByItself, IdempotentReplay, LostUpdate, RecordsRejections,
    RefundCrashes, RefundWithoutApproval, RefusedOpenTakesEffect, RefusedRefundTakesEffect,
    RefusesApproval, RejectedOpenDebits,
};

const CORPUS: &[Row] = &[
    // The clean service raises no alarm.
    row(Clean, Run("lifecycle"), 0, "conforms"),
    row(Clean, Run("refund-before-approval"), 0, "conforms"),
    row(Clean, Run("concurrent-open-two"), 0, "conforms"),
    row(Clean, Run("concurrent-open-same"), 0, "conforms"),
    row(Clean, Run("concurrent-open-two-refusable"), 0, "conforms"),
    row(Clean, Run("refund-before-approval-tied"), 0, "conforms"),
    row(Clean, Run("refund-behind-a-request"), 0, "conforms"),
    row(Clean, Run("approval-seen-by-a-read"), 0, "conforms"),
    row(Clean, Run("approval-of-the-other"), 0, "conforms"),
    row(Clean, Explore, 0, "0"),
    row(Clean, ExploreIdempotent, 0, "0"),
    row(IdempotentReplay, ExploreIdempotent, 0, "0"),
    // Each bug is found by the spec that exercises it.
    row(
        RefundWithoutApproval,
        Run("refund-before-approval"),
        1,
        "mismatch",
    ),
    row(
        RefundWithoutApproval,
        Run("refund-before-approval-named"),
        1,
        "mismatch",
    ),
    // The approval that never came, hidden behind the name of a group that has it. The name is
    // refused, in a spec and in a map; with only what is internal listed, the bug is found.
    row(RefundWithoutApproval, Run("approve-grouped"), 2, "error"),
    row(
        RefundWithoutApproval,
        ExploreMap("approve-grouped"),
        3,
        "null",
    ),
    row(
        RefundWithoutApproval,
        Run("approve-grouped-named"),
        1,
        "mismatch",
    ),
    // The approval nobody gave, where a spec could make it pass. An observation without an action is
    // no step, a read has to show the action it names, the answer to a request decides, and an
    // action says its parameters. Where the spec says too little, there is no verdict on the service.
    row(
        RefundWithoutApproval,
        Run("refund-behind-a-request"),
        1,
        "mismatch",
    ),
    row(
        RefundWithoutApproval,
        Run("approval-named-by-a-read"),
        2,
        "trace-error",
    ),
    row(
        RefundWithoutApproval,
        Run("approval-next-to-another-change"),
        2,
        "trace-error",
    ),
    row(
        RefundWithoutApproval,
        Run("approval-named-by-one-of-two-reads"),
        2,
        "trace-error",
    ),
    row(
        RefundWithoutApproval,
        Run("approval-written-in-the-spec"),
        2,
        "trace-error",
    ),
    row(
        RefusesApproval,
        Run("approval-seen-by-a-read"),
        1,
        "mismatch",
    ),
    row(
        RefundWithoutApproval,
        Run("approval-whatever-the-answer"),
        3,
        "",
    ),
    row(RefundWithoutApproval, Run("approval-of-any"), 2, "error"),
    row(
        RefundWithoutApproval,
        Run("approval-of-the-other"),
        1,
        "mismatch",
    ),
    row(AcksWithoutEffect, Run("reads-nothing"), 3, ""),
    row(AcksWithoutEffect, Run("reads-only-at-the-start"), 3, ""),
    row(LostUpdate, Run("concurrent-open-two"), 1, "mismatch"),
    row(DoubleDebitRace, Run("concurrent-open-same"), 1, "mismatch"),
    // An answer that does not agree with what happened.
    row(AcksWithoutEffect, Run("concurrent-open-two"), 1, "mismatch"),
    row(
        RefusedOpenTakesEffect,
        Run("concurrent-open-two-refusable"),
        1,
        "mismatch",
    ),
    row(
        RefundWithoutApproval,
        Run("refund-before-approval-tied"),
        1,
        "mismatch",
    ),
    row(
        RefusedRefundTakesEffect,
        Run("refund-before-approval-tied"),
        1,
        "mismatch",
    ),
    // `explore` asks for what the model forbids.
    row(RefundWithoutApproval, Explore, 1, "1"),
    row(RefundWithoutApproval, ExploreIdempotent, 1, "1"),
    row(ApproveRevivesFailed, Explore, 1, "1"),
    row(RefusedRefundTakesEffect, Explore, 1, "1"),
    row(RefundCrashes, Explore, 1, "1"),
    // A replay answered 200 is a bug until the action map says it may be.
    row(IdempotentReplay, Explore, 1, "1"),
    // A 422 that is a step of the model, and not a refusal. The map has to say so.
    row(RecordsRejections, ExploreMap("rejects"), 0, "0"),
    row(RejectedOpenDebits, ExploreMap("rejects"), 1, "1"),
    row(RecordsRejections, ExploreMap("rejects-unsaid"), 3, "null"),
    // The service has to approve by itself, and never does: `Clean` only approves when asked. A map
    // that calls a read "Approve" would count it as covered and find nothing, so it is refused. One
    // that says how to see the approval finds the bug.
    row(Clean, ExploreMap("approve-only-read"), 3, "null"),
    row(Clean, ExploreMap("approve-internal"), 1, "1"),
    row(ApprovesByItself, ExploreMap("approve-internal"), 0, "0"),
    // An approval may find the transaction already failed. What comes after one is still explored.
    row(FailsByItself, ExploreMap("fail-internal"), 0, "0"),
    row(FailsByItself, ExploreMap("fail-internal-refusable"), 0, "0"),
    row(DoubleRefundRace, ExploreMap("fail-internal"), 1, "1"),
    // A refusal is right only when something may have disabled the approval, and nothing did.
    row(RefusesApproval, ExploreMap("fail-internal"), 1, "1"),
    row(
        RefusesApproval,
        ExploreMap("fail-internal-refusable"),
        1,
        "1",
    ),
];

/// Runs one row against a fresh service and returns what the command answered.
fn answer(row: &Row, seed: u32, iterations: u32) -> (i32, String, String) {
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let example = tests.join("../../../examples/python-wallet");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for file in ["WalletLedger.tla", "WalletLedger.cfg", "action-map.yaml"] {
        std::fs::copy(example.join(file), dir.join(file)).unwrap();
    }
    for file in ["WalletSystem.tla", "WalletRejects.tla", "WalletRejects.cfg"] {
        std::fs::copy(tests.join("fixtures/corpus").join(file), dir.join(file)).unwrap();
    }
    // Every corpus spec sends the two racing requests, so the first one can wait long for its
    // rival; explore also opens transactions alone.
    // A refund alone waits too, so there the rival, which comes with it, gets less.
    let window = if row.bug == DoubleRefundRace {
        500
    } else {
        20_000
    };
    let server = WalletServer::start_with_window(row.bug, Duration::from_millis(window));
    let port = server.port;
    let config = format!(
        "version: 2\nservices:\n  wallet:\n    url: http://127.0.0.1:{port}\n    healthcheck: {{ path: /health, status: 200, timeout_s: 30 }}\n"
    );
    std::fs::write(dir.join("anabasis.yaml"), config).unwrap();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_anabasis"));
    cmd.current_dir(dir);
    match row.cmd {
        Run(name) => {
            let file = format!("{name}.yaml");
            std::fs::copy(tests.join("fixtures/corpus").join(&file), dir.join(&file)).unwrap();
            cmd.args(["run", &file]);
        }
        Explore | ExploreIdempotent | ExploreMap(_) => {
            if let ExploreMap(name) = row.cmd {
                let map = tests.join(format!("fixtures/corpus/{name}.map.yaml"));
                std::fs::copy(map, dir.join("action-map.yaml")).unwrap();
            }
            if let ExploreIdempotent = row.cmd {
                let map = std::fs::read_to_string(dir.join("action-map.yaml")).unwrap();
                let map = map.replace("expect: 200 }", "expect: 200, effect_optional: true }");
                std::fs::write(dir.join("action-map.yaml"), map).unwrap();
            }
            let (model, cfg) = match row.cmd {
                ExploreMap("approve-grouped") => ("WalletSystem.tla", "WalletLedger.cfg"),
                ExploreMap("rejects" | "rejects-unsaid") => {
                    ("WalletRejects.tla", "WalletRejects.cfg")
                }
                _ => ("WalletLedger.tla", "WalletLedger.cfg"),
            };
            cmd.args(["explore", "--spec", model, "--cfg", cfg, "--map"]);
            cmd.args(["action-map.yaml", "--seed", &seed.to_string()]);
            cmd.args(["--iterations", &iterations.to_string()]);
            cmd.args(["--max-depth", "8", "--concurrency", "0.35", "--out", "out"]);
        }
    }
    let out = cmd.output().expect("run anabasis");
    let json: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
    let got = match row.cmd {
        Run(_) => json["formal"]["status"].as_str().unwrap_or("").to_string(),
        Explore | ExploreIdempotent | ExploreMap(_) => json["bugs_found"].to_string(),
    };
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code().unwrap_or(-1), got, log)
}

#[test]
fn every_planted_bug_gets_its_expected_answer() {
    let mut wrong = Vec::new();
    for row in CORPUS {
        let (exit, got, log) = answer(row, 7, 12);
        if (exit, got.as_str()) != (row.exit, row.expect) {
            let cmd = match row.cmd {
                Run(name) => format!("run {name}"),
                Explore => "explore".to_string(),
                ExploreIdempotent => "explore, idempotent".to_string(),
                ExploreMap(name) => format!("explore, {name}"),
            };
            wrong.push(format!(
                "{:?} / {cmd}: expected exit {} and '{}', got exit {exit} and '{got}'\n{log}",
                row.bug, row.exit, row.expect
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

/// Time passes because the test says so, which tells nothing about the service.
#[test]
fn a_simulated_action_is_reported_apart_with_every_other_gap() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/python-wallet");
    let dir = tempfile::tempdir().unwrap();
    for file in ["WalletLedger.tla", "WalletLedger.cfg"] {
        std::fs::copy(example.join(file), dir.path().join(file)).unwrap();
    }
    let server = WalletServer::start(Clean);
    let config = format!(
        "version: 2\nservices:\n  wallet:\n    url: http://127.0.0.1:{}\n    healthcheck: {{ path: /health, status: 200, timeout_s: 30 }}\nclock: {{ kind: file, path: clock.json }}\n",
        server.port
    );
    std::fs::write(dir.path().join("anabasis.yaml"), config).unwrap();
    // The balance does not tell a transaction approved from one that is not.
    let map = r#"
requires: { services: [wallet] }
formal:
  probes:
    wallet_state: { type: http, service: wallet, method: GET, path: /state }
  initial: { probes: [wallet_state], state: { available: { from: probe.wallet_state.available } } }
calls:
  OpenAndDebit: { POST: wallet/tx/open, body: { tx: "{{param.0}}" }, expect: 200 }
internal: [Refund]
simulated:
  Approve: { type: clock, action: { advance: { seconds: 60 } } }
"#;
    std::fs::write(dir.path().join("map.yaml"), map).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .current_dir(dir.path())
        .args(["explore", "--spec", "WalletLedger.tla", "--map", "map.yaml"])
        .args(["--iterations", "8", "--seed", "7", "--concurrency", "0"])
        .output()
        .unwrap();
    let log = [&out.stdout[..], &out.stderr[..]].concat();
    let log = String::from_utf8_lossy(&log);
    let report: Value =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {log}"));
    assert_eq!(out.status.code(), Some(0), "{log}");
    assert_eq!(
        report["covered_actions"],
        serde_json::json!(["OpenAndDebit"]),
        "{log}"
    );
    assert_eq!(report["simulated_actions"], serde_json::json!(["Approve"]));
    assert_eq!(report["coverage_pct"], 25.0);
    let gaps: Vec<(&str, &str)> = report["gaps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["action"].as_str().unwrap(), g["reason"].as_str().unwrap()))
        .collect();
    let [(approve, simulated), (fail, unmapped), (refund, internal)] = gaps[..] else {
        panic!("{gaps:?}");
    };
    assert_eq!(
        [approve, fail, refund],
        ["Approve", "FailAndReverse", "Refund"]
    );
    assert!(simulated.starts_with("simulated"), "{simulated}");
    assert!(internal.contains("give it a wait"), "{internal}");
    assert_eq!(unmapped, "not in the action map");
}

/// Without a burst, a 200 that lost its effect would conform, and the clean service would not.
#[test]
fn a_concurrent_step_observed_without_a_burst_is_refused() {
    let fixture = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/corpus/concurrent-open-two.yaml"
    );
    let yaml = std::fs::read_to_string(fixture).unwrap();
    let (before, _) = yaml.split_once("    observe:\n      burst:").unwrap();
    let dir = tempfile::tempdir().unwrap();
    for file in ["WalletLedger.tla", "WalletLedger.cfg"] {
        let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/python-wallet");
        std::fs::copy(example.join(file), dir.path().join(file)).unwrap();
    }
    std::fs::write(
        dir.path().join("anabasis.yaml"),
        "version: 2\nservices:\n  wallet: { url: \"http://127.0.0.1:9\" }\n",
    )
    .unwrap();
    // The first one inherits its state from `observe_defaults`.
    for observe in ["{}", "{ action: OpenAndDebit, params: [t1] }"] {
        let spec = format!("{before}    observe: {observe}\n");
        std::fs::write(dir.path().join("spec.yaml"), spec).unwrap();
        for command in ["validate", "run"] {
            let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
                .current_dir(dir.path())
                .args([command, "spec.yaml"])
                .output()
                .unwrap();
            let log = [out.stdout, out.stderr].concat();
            let log = String::from_utf8_lossy(&log);
            assert_eq!(out.status.code(), Some(3), "{command} {observe}: {log}");
            for part in ["needs burst", "request 2: POST /tx/open", "use null"] {
                assert!(log.contains(part), "{command} {observe}: {log}");
            }
        }
    }
}

/// Slow, so not part of the suite: `cargo test --test corpus -- --ignored`.
#[test]
#[ignore = "runs explore 100 times"]
fn a_clean_service_raises_no_alarm_with_any_seed() {
    let clean = [
        row(Clean, Explore, 0, "0"),
        row(IdempotentReplay, ExploreIdempotent, 0, "0"),
        row(ApprovesByItself, ExploreMap("approve-internal"), 0, "0"),
        row(FailsByItself, ExploreMap("fail-internal"), 0, "0"),
        row(FailsByItself, ExploreMap("fail-internal-refusable"), 0, "0"),
        row(RecordsRejections, ExploreMap("rejects"), 0, "0"),
    ];
    for row in &clean {
        // Waiting for the service takes a second each time.
        let iterations = if let ExploreMap(_) = row.cmd { 8 } else { 60 };
        for seed in 1..=20 {
            let (exit, bugs, log) = answer(row, seed, iterations);
            assert_eq!(
                (exit, &*bugs),
                (0, "0"),
                "{:?}, seed {seed}\n{log}",
                row.bug
            );
        }
    }
}
