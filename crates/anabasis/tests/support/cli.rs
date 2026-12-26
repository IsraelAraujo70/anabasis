#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

pub const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates/")
        .parent()
        .expect("repo root")
        .to_path_buf()
}

pub fn fixtures_formal_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("formal")
}

pub fn display_path_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    if cfg!(windows) {
        s.replace('\\', "/")
    } else {
        s.into_owned()
    }
}

pub fn run_bin(args: &[&str]) -> (i32, String, Value, String) {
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

pub fn run_cli(config: &Path, args: &[&str]) -> (i32, String, Value, String) {
    let output = Command::new(ANABASIS_BIN)
        .arg("--config")
        .arg(config)
        .args(args)
        .output()
        .expect("spawn anabasis CLI");
    let code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let parsed = serde_json::from_str(&stdout).unwrap_or(Value::Null);
    (code, stdout, parsed, stderr)
}

pub fn git_ok(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {} failed in {}: {}",
        args.join(" "),
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

pub fn git_commit_all(repo: &Path, message: &str) -> String {
    git_ok(repo, &["add", "."]);
    git_ok(
        repo,
        &[
            "-c",
            "user.email=ci@example.test",
            "-c",
            "user.name=ci",
            "commit",
            "-q",
            "-m",
            message,
        ],
    );
    git_ok(repo, &["rev-parse", "HEAD"])
}

pub fn write_isolated_wallet_config(dir: &Path, port: u16) -> PathBuf {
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
  default_hidden: 0
  default_stutter: true
  default_limit: 50000
"#
    );
    std::fs::write(&cfg_path, cfg).unwrap();
    cfg_path
}

pub const WALLET_ACTION_MAP_YAML: &str = r#"id_prefix: wallet-synth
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
"#;
