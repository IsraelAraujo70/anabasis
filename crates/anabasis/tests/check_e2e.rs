//! End-to-end tests of `anabasis check` through the real binary: exit codes,
//! JSON on stdout, Markdown on stderr, `--out` files, selection and shards, and
//! the MCP tool.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

fn wallet_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/python-wallet")
}

fn run(args: &[&str]) -> Output {
    Command::new(ANABASIS_BIN)
        .args(args)
        .output()
        .expect("run anabasis")
}

fn json(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).expect("stdout is JSON")
}

fn code(out: &Output) -> i32 {
    out.status.code().expect("exit code")
}

#[test]
fn the_python_wallet_manifest_holds_one_model_and_catches_the_other() {
    let dir = tempfile::tempdir().unwrap();
    let manifest = wallet_dir().join("checks.yaml");
    let out = run(&[
        "check",
        "--manifest",
        manifest.to_str().unwrap(),
        "--out",
        dir.path().to_str().unwrap(),
    ]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let report = json(&out);
    assert_eq!(
        (report["total"].as_u64(), report["ok"].as_u64()),
        (Some(2), Some(2))
    );
    assert_eq!(report["checks"][0]["actual"]["verdict"], "pass");
    assert_eq!(
        report["checks"][1]["actual"]["invariant"],
        "AvailableNeverNegative"
    );
    assert_eq!(
        report["checks"][1]["expect"]["violates"],
        "AvailableNeverNegative"
    );
    assert!(dir.path().join("check.json").is_file());
    let md = std::fs::read_to_string(dir.path().join("check.md")).unwrap();
    assert!(md.contains("PASS (every check as expected)"), "{md}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("# Anabasis Check Report"));
}

#[test]
fn a_violated_single_model_exits_one_and_prints_the_steps() {
    let model = wallet_dir().join("WalletLedgerNoGuard.tla");
    let out = run(&["check", model.to_str().unwrap()]);
    assert_eq!(code(&out), 1);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("State 1: Initial state"), "{stderr}");
    assert!(stderr.contains("State 3: Action OpenAndDebit"), "{stderr}");
    assert!(stderr.contains("available = -3"), "{stderr}");
    let report = json(&out);
    assert_eq!(report["checks"][0]["trace_len"], 3);
    assert_eq!(report["checks"][0]["trace"][2]["state"]["available"], "-3");
}

#[test]
fn a_state_limit_exits_two() {
    let model = wallet_dir().join("WalletLedger.tla");
    let out = run(&["check", model.to_str().unwrap(), "--max-states", "3"]);
    assert_eq!(code(&out), 2, "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(json(&out)["checks"][0]["actual"]["budget"], "max_states");
}

#[test]
fn invalid_input_exits_three() {
    let manifest = wallet_dir().join("checks.yaml");
    let manifest = manifest.to_str().unwrap();
    let model = wallet_dir().join("WalletLedger.tla");
    let model = model.to_str().unwrap();
    for args in [
        vec!["check"],
        vec!["check", model, "--manifest", manifest],
        vec!["check", "/nonexistent/Nope.tla"],
        vec!["check", "--manifest", "/nonexistent/checks.yaml"],
        vec!["check", "--manifest", manifest, "--name", "nope"],
        vec!["check", "--manifest", manifest, "--shard", "3/2"],
        vec!["check", "--manifest", manifest, "--cfg", "x.cfg"],
        vec!["check", model, "--tag", "smoke"],
        vec!["check", model, "--name", "WalletLedger"],
        vec!["check", model, "--shard", "1/1"],
        vec!["check", model, "--jobs", "0"],
        vec!["check", model, "--bogus"],
        vec!["--bogus"],
    ] {
        let out = run(&args);
        assert_eq!(
            code(&out),
            3,
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn version_flag_prints_package_name_and_exits_zero() {
    let out = run(&["--version"]);
    assert_eq!(code(&out), 0, "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("anabasis "),
        "unexpected --version output: {stdout:?}"
    );
}

#[test]
fn selection_and_shards_pick_a_deterministic_slice() {
    let manifest = wallet_dir().join("checks.yaml");
    let manifest = manifest.to_str().unwrap();
    let names = |extra: &[&str]| -> Vec<String> {
        let mut args = vec!["check", "--manifest", manifest];
        args.extend_from_slice(extra);
        let out = run(&args);
        assert_eq!(code(&out), 0, "{extra:?}");
        json(&out)["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(names(&["--tag", "regression"]), ["wallet-ledger-no-guard"]);
    assert_eq!(names(&["--exclude-tag", "regression"]), ["wallet-ledger"]);
    assert_eq!(names(&["--name", "wallet-*"]).len(), 2);
    assert_eq!(names(&["--dir", "."]).len(), 2);
    let (a, b) = (names(&["--shard", "1/2"]), names(&["--shard", "2/2"]));
    assert_eq!(a, names(&["--shard", "1/2"]));
    let mut both: Vec<String> = a.into_iter().chain(b).collect();
    both.sort();
    assert_eq!(both, ["wallet-ledger", "wallet-ledger-no-guard"]);
    let whole = run(&["check", "--manifest", manifest, "--name", "wallet-*"]);
    assert!(json(&whole)["out_of"].is_null(), "nothing was left out");
    let part = run(&["check", "--manifest", manifest, "--shard", "1/2"]);
    assert_eq!(json(&part)["out_of"], 2);
}

#[test]
fn the_mcp_tool_runs_a_manifest() {
    let manifest = wallet_dir().join("checks.yaml");
    let mut child = Command::new(ANABASIS_BIN)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start mcp");
    let call = serde_json::json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "anabasis_check", "arguments": { "manifest": manifest } }
    });
    writeln!(child.stdin.take().unwrap(), "{call}").unwrap();
    let out = child.wait_with_output().expect("mcp output");
    let reply: serde_json::Value =
        serde_json::from_slice(out.stdout.split(|b| *b == b'\n').next().unwrap()).unwrap();
    let text = reply.to_string();
    assert!(text.contains("wallet-ledger-no-guard"), "{text}");
    assert!(
        reply["result"]["isError"] != serde_json::Value::Bool(true),
        "{text}"
    );
}

#[test]
fn mid_search_memory_limit_in_subprocess_is_inconclusive_with_progress() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Big.tla"),
        "---- MODULE Big ----\nEXTENDS Naturals\nVARIABLES a, b, c, d\n\
         Init == a = 0 /\\ b = 0 /\\ c = 0 /\\ d = 0\n\
         Next == (a < 80 /\\ a' = a + 1 /\\ UNCHANGED <<b, c, d>>)\n\
              \\/ (b < 80 /\\ b' = b + 1 /\\ UNCHANGED <<a, c, d>>)\n\
              \\/ (c < 80 /\\ c' = c + 1 /\\ UNCHANGED <<a, b, d>>)\n\
              \\/ (d < 80 /\\ d' = d + 1 /\\ UNCHANGED <<a, b, c>>)\n\
         Spec == Init /\\ [][Next]_<<a, b, c, d>>\n====\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("Big.cfg"), "SPECIFICATION Spec\n").unwrap();

    for workers in ["1", "4"] {
        let out = Command::new(ANABASIS_BIN)
            .args([
                "check",
                dir.path().join("Big.tla").to_str().unwrap(),
                "--workers",
                workers,
                "--max-memory-mb",
                "80",
                "--timeout-s",
                "30",
            ])
            .output()
            .expect("run anabasis check");
        assert_eq!(
            out.status.code(),
            Some(2),
            "workers={workers}: expected exit 2, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse check json");
        let item = &report["checks"][0];
        assert_eq!(item["status"], "budget", "workers={workers}: {item}");
        assert_eq!(
            item["actual"]["budget"], "max_memory",
            "workers={workers}: {item}"
        );
        assert!(
            item["distinct_states"].as_u64().unwrap_or(0) > 0,
            "workers={workers}: expected mid-search progress before hitting ceiling: {item}"
        );
    }
}

#[test]
fn small_checks_still_pass_after_a_large_check_hits_memory_limit() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Huge.tla"),
        "---- MODULE Huge ----\nEXTENDS Naturals\nVARIABLES a, b, c, d, e, log\n\
         Init == a = 0 /\\ b = 0 /\\ c = 0 /\\ d = 0 /\\ e = 0 /\\ log = [k \\in 1..8 |-> 0]\n\
         Next == (a < 49 /\\ a' = a + 1 /\\ log' = [log EXCEPT ![1] = a] /\\ UNCHANGED <<b, c, d, e>>)\n\
              \\/ (b < 49 /\\ b' = b + 1 /\\ log' = [log EXCEPT ![2] = b] /\\ UNCHANGED <<a, c, d, e>>)\n\
              \\/ (c < 49 /\\ c' = c + 1 /\\ log' = [log EXCEPT ![3] = c] /\\ UNCHANGED <<a, b, d, e>>)\n\
              \\/ (d < 49 /\\ d' = d + 1 /\\ log' = [log EXCEPT ![4] = d] /\\ UNCHANGED <<a, b, c, e>>)\n\
              \\/ (e < 49 /\\ e' = e + 1 /\\ log' = [log EXCEPT ![5] = e] /\\ UNCHANGED <<a, b, c, d>>)\n\
         Spec == Init /\\ [][Next]_<<a, b, c, d, e, log>>\n====\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("Huge.cfg"), "SPECIFICATION Spec\n").unwrap();
    std::fs::write(
        dir.path().join("Small.tla"),
        "---- MODULE Small ----\nEXTENDS Naturals\nVARIABLE x\n\
         Init == x = 0\n\
         Next == x < 10 /\\ x' = x + 1\n\
         Spec == Init /\\ [][Next]_x\n\
         Safe == x <= 10\n====\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("Small.cfg"),
        "SPECIFICATION Spec\nINVARIANT Safe\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("checks.yaml"),
        "version: 1\nchecks:\n\
         - { name: huge-1, spec: Huge.tla, cfg: Huge.cfg, expect: pass }\n\
         - { name: small-1, spec: Small.tla, cfg: Small.cfg, expect: pass }\n\
         - { name: small-2, spec: Small.tla, cfg: Small.cfg, expect: pass }\n\
         - { name: small-3, spec: Small.tla, cfg: Small.cfg, expect: pass }\n",
    )
    .unwrap();

    let out = Command::new(ANABASIS_BIN)
        .args([
            "check",
            "--manifest",
            dir.path().join("checks.yaml").to_str().unwrap(),
            "--jobs",
            "1",
            "--workers",
            "4",
            "--max-memory-mb",
            "120",
            "--timeout-s",
            "30",
        ])
        .output()
        .expect("run anabasis check");
    assert_eq!(
        out.status.code(),
        Some(2),
        "expected exit 2 because huge-1 hit budget, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).expect("parse check json");
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 4);
    assert_eq!(checks[0]["name"], "huge-1");
    assert_eq!(checks[0]["status"], "budget");
    assert_eq!(checks[0]["actual"]["budget"], "max_memory");
    assert!(checks[0]["distinct_states"].as_u64().unwrap_or(0) > 0);
    for (idx, name) in [(1, "small-1"), (2, "small-2"), (3, "small-3")] {
        assert_eq!(checks[idx]["name"], name);
        assert_eq!(
            checks[idx]["status"], "ok",
            "{name} must still pass after huge-1 hit max_memory: {}",
            checks[idx]
        );
        assert_eq!(checks[idx]["actual"]["verdict"], "pass");
        assert_eq!(checks[idx]["distinct_states"], 11);
    }
}

#[test]
fn multi_rule_early_violation_then_memory_limit_in_subprocess_never_reports_pass() {
    let dir = tempfile::tempdir().unwrap();
    let flow = r#"
import { flow, limits, many, mutant, never, one, POST, refused } from 'anabasis'
limits({ states: 50_000_000, memoryMb: 4096 })
const items = many('Item', 6, { n: 0, a: 0, b: 0 })
const s = one('S', { early: 0 })
const bug = mutant('unbounded growth', 'early', 'never_hit')
flow('grow', items, async (it) => {
  await POST('/grow', { it })
  if (!bug) return refused()
  it.n += 1
  it.a += 1
  it.b += 1
  if (it.n >= 2) s.early += 1
})
never('early', () => s.early > 0)
never('never_hit', () => s.early < 0)
"#;
    let flow_path = dir.path().join("cross_budget.ts");
    std::fs::write(&flow_path, flow).unwrap();

    for workers in ["1", "4"] {
        let out = Command::new(ANABASIS_BIN)
            .args([
                "check",
                flow_path.to_str().unwrap(),
                "--workers",
                workers,
                "--max-memory-mb",
                "80",
                "--max-states",
                "50000000",
                "--timeout-s",
                "30",
            ])
            .output()
            .expect("run anabasis check");
        assert_eq!(
            out.status.code(),
            Some(2),
            "workers={workers}: expected exit 2, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse check json");
        let checks = report["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 3, "workers={workers}: {report}");
        assert_eq!(
            checks[0]["status"], "ok",
            "workers={workers}: {}",
            checks[0]
        );
        assert_eq!(checks[0]["actual"]["verdict"], "pass");
        assert_eq!(
            checks[1]["status"], "ok",
            "workers={workers}: {}",
            checks[1]
        );
        assert_eq!(checks[1]["actual"]["verdict"], "violates");
        assert_eq!(checks[1]["actual"]["invariant"], "Never_early");
        assert_eq!(
            checks[2]["status"], "budget",
            "workers={workers}: rule 2 must be Budget, never Pass: {}",
            checks[2]
        );
        assert_eq!(checks[2]["actual"]["verdict"], "budget");
        assert_eq!(checks[2]["actual"]["budget"], "max_memory");
        assert!(
            checks[2]["distinct_states"].as_u64().unwrap_or(0) > 0,
            "workers={workers}: expected mid-search progress before hitting ceiling: {}",
            checks[2]
        );
    }
}
