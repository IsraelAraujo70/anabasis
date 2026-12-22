//! End-to-end CLI tests for Slice 7:
//! 1. `anabasis init` (Level 1 & Level 2, overwrite refusal exit 3, `--force`) + `anabasis validate`.
//! 2. `anabasis validate` on single spec, suite directory, broken TLA+ model, and `--no-formal`.
//! 3. `examples/moneria-api/anabasis.yaml` Level 2 template config validation.
//! 4. `examples/python-wallet/` end-to-end: `anabasis validate` + `anabasis suite` against the
//!    real Python 3 stdlib wallet server verifying `Pass`, `formal_coverage`, uncovered-action
//!    witnesses, and `replay.html`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::config::ProjectConfig;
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

#[test]
fn cli_init_and_validate_level1_and_level2() {
    for level in ["1", "2"] {
        let tmp = tempfile::tempdir().unwrap();
        let dir_str = tmp.path().to_str().unwrap();

        let (code, _stdout, json, stderr) = run_bin(&["init", "--dir", dir_str, "--level", level]);
        assert_eq!(code, 0, "init --level {level} failed: {stderr}");
        assert_eq!(json["level"], level.parse::<u64>().unwrap());
        assert!(tmp.path().join("anabasis.yaml").is_file());
        assert!(tmp.path().join("specs/health.yaml").is_file());

        // Second init without --force must exit 3.
        let (code2, _, _, stderr2) = run_bin(&["init", "--dir", dir_str, "--level", level]);
        assert_eq!(code2, 3, "expected exit 3 on overwrite refusal: {stderr2}");
        assert!(stderr2.contains("--force"), "stderr: {stderr2}");

        // Overwrite with --force exits 0.
        let (code3, _, _, stderr3) =
            run_bin(&["init", "--dir", dir_str, "--level", level, "--force"]);
        assert_eq!(code3, 0, "init --force failed: {stderr3}");

        // `anabasis validate` on generated config + specs directory exits 0.
        let cfg_str = tmp.path().join("anabasis.yaml");
        let specs_str = tmp.path().join("specs");
        let (vcode, _vout, vjson, verr) = run_bin(&[
            "--config",
            cfg_str.to_str().unwrap(),
            "validate",
            specs_str.to_str().unwrap(),
        ]);
        assert_eq!(vcode, 0, "validate failed: {verr}");
        assert_eq!(vjson["valid"], true);
        assert_eq!(vjson["level"], level.parse::<u64>().unwrap());
        assert_eq!(vjson["specs"].as_array().unwrap().len(), 1);
    }

    // Invalid level returns exit 3.
    let tmp = tempfile::tempdir().unwrap();
    let (code, _, _, _) = run_bin(&[
        "init",
        "--dir",
        tmp.path().to_str().unwrap(),
        "--level",
        "9",
    ]);
    assert_eq!(code, 3);
}

#[test]
fn cli_validate_refuses_invalid_formal_unless_no_formal() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_str = tmp.path().to_str().unwrap();
    let (code, _, _, stderr) = run_bin(&["init", "--dir", dir_str]);
    assert_eq!(code, 0, "{stderr}");

    std::fs::write(tmp.path().join("Broken.tla"), "NOT A VALID TLA MODULE").unwrap();
    let bad_spec = tmp.path().join("specs/broken.yaml");
    std::fs::write(
        &bad_spec,
        r#"id: broken-formal
title: References broken TLA+
source: test
formal:
  spec: Broken.tla
steps:
  - type: http
    name: health
    service: api
    method: GET
    path: /health
    expect:
      status: 200
"#,
    )
    .unwrap();

    let cfg = tmp.path().join("anabasis.yaml");
    let (code_strict, _, _, stderr_strict) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "validate",
        bad_spec.to_str().unwrap(),
    ]);
    assert_eq!(
        code_strict, 3,
        "expected exit 3 on broken TLA+, stderr: {stderr_strict}"
    );

    let (code_skip, _, json_skip, stderr_skip) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "validate",
        bad_spec.to_str().unwrap(),
        "--no-formal",
    ]);
    assert_eq!(code_skip, 0, "validate --no-formal failed: {stderr_skip}");
    assert_eq!(json_skip["valid"], true);
    assert_eq!(json_skip["formal_checked"], false);
}

#[test]
fn moneria_api_level2_example_config_parses_and_validates() {
    let cfg_path = repo_root().join("examples/moneria-api/anabasis.yaml");
    let cfg = ProjectConfig::load(&cfg_path).expect("examples/moneria-api/anabasis.yaml valid");
    assert!(cfg.is_level2());
    assert!(cfg.services.contains_key("public-api"));
    assert!(cfg.services.contains_key("backoffice-api"));
    assert_eq!(cfg.personas.len(), 5);
    assert!(cfg.database.is_some());
    assert!(cfg.redis.is_some());
    assert!(cfg.slots.is_some());
    assert!(cfg.lifecycle.is_some());

    let (code, _, json, stderr) = run_bin(&["--config", cfg_path.to_str().unwrap(), "validate"]);
    assert_eq!(code, 0, "moneria-api validate failed: {stderr}");
    assert_eq!(json["valid"], true);
    assert_eq!(json["level"], 2);
}

#[test]
fn python_wallet_example_validates_and_passes_suite_with_formal_coverage() {
    let example_dir = repo_root().join("examples/python-wallet");
    let cfg_path = example_dir.join("anabasis.yaml");
    let specs_dir = example_dir.join("specs");

    // 1. Offline validation always runs (no python3 required).
    let (vcode, _vout, vjson, verr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "validate",
        specs_dir.to_str().unwrap(),
    ]);
    assert_eq!(vcode, 0, "python-wallet validate failed: {verr}");
    assert_eq!(vjson["valid"], true);
    assert_eq!(vjson["specs"].as_array().unwrap().len(), 2);
    assert_eq!(vjson["formal_models"].as_array().unwrap().len(), 2);

    // 2. Live suite run against Python 3 stdlib server.
    let has_python3 = Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_python3 {
        eprintln!("skipping live python-wallet suite: python3 not found on PATH");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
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
    assert_eq!(scode, 0, "python-wallet suite failed:\nstderr:\n{serr}");
    assert_eq!(sjson["total"], 2);
    assert_eq!(sjson["passed"], 2);
    assert_eq!(sjson["failed"], 0);

    // Verify formal coverage & uncovered-action witness (`Refund`) in suite.json.
    let coverage = sjson["formal_coverage"]
        .as_array()
        .expect("formal_coverage array");
    assert_eq!(coverage.len(), 1);
    let model_cov = &coverage[0];
    assert_eq!(model_cov["spec"], "WalletLedger.tla");
    assert_eq!(model_cov["covered_actions"].as_array().unwrap().len(), 3);
    assert_eq!(model_cov["total_actions"], 4);

    let uncovered = model_cov["uncovered_actions"]
        .as_array()
        .expect("uncovered_actions array");
    assert_eq!(uncovered.len(), 1);
    assert_eq!(uncovered[0]["action"], "Refund");
    assert_eq!(uncovered[0]["status"], "found");
    assert!(
        !uncovered[0]["witness"].as_array().unwrap().is_empty(),
        "expected concrete witness for uncovered action Refund"
    );

    // Verify suite.json, suite.md, and per-run replay.html + formal.json were generated.
    assert!(out_dir.join("suite.json").is_file());
    assert!(out_dir.join("suite.md").is_file());

    let items = sjson["items"].as_array().expect("suite items");
    assert_eq!(items.len(), 2);
    for item in items {
        assert_eq!(item["status"], "Pass");
        assert_eq!(item["formal"]["status"], "conforms");
        let steps_file = Path::new(item["evidence"].as_str().expect("item evidence path"));
        let evidence_dir = steps_file.parent().expect("evidence dir");
        let replay_html = evidence_dir.join("replay.html");
        assert!(
            replay_html.is_file(),
            "expected replay.html at {}",
            replay_html.display()
        );
        let formal_json = evidence_dir.join("formal.json");
        assert!(
            formal_json.is_file(),
            "expected formal.json at {}",
            formal_json.display()
        );
    }

    // 3. Compile and independently verify a Proof-Carrying PR Bundle from suite.json.
    let proof_dir = tmp.path().join("proof-out");
    let (pcode, _pout, pjson, perr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "pr-proof",
        "--suite",
        out_dir.join("suite.json").to_str().unwrap(),
        "--out",
        proof_dir.to_str().unwrap(),
    ]);
    assert_eq!(pcode, 0, "python-wallet pr-proof failed:\nstderr:\n{perr}");
    assert_eq!(pjson["overall_status"], "verified");
    assert!(proof_dir.join("pr-proof.json").is_file());
    assert!(proof_dir.join("pr-proof.md").is_file());

    let (pvcode, _pvout, pvjson, pverr) = run_bin(&[
        "pr-proof",
        "--verify",
        proof_dir.join("pr-proof.json").to_str().unwrap(),
    ]);
    assert_eq!(
        pvcode, 0,
        "python-wallet pr-proof --verify failed:\nstderr:\n{pverr}"
    );
    assert_eq!(pvjson["valid"], true);
    assert_eq!(pvjson["bundle_hash_valid"], true);
    assert_eq!(pvjson["manifest_valid"], true);

    // 4. Killer showcase: `anabasis explore` against `--buggy-race` discovers the
    //    TOCTOU double-debit race (exit 1), auto-shrinks it, and emits dual-track replay.html.
    let buggy_cfg = example_dir.join("anabasis-buggy.yaml");
    let explore_workdir = tmp.path().join("explore-workdir");
    let explore_out = tmp.path().join("explore-out");
    let (ecode, _eout, ejson, eerr) = run_bin(&[
        "--config",
        buggy_cfg.to_str().unwrap(),
        "--workdir",
        explore_workdir.to_str().unwrap(),
        "explore",
        "--spec",
        example_dir.join("WalletLedger.tla").to_str().unwrap(),
        "--cfg",
        example_dir.join("WalletLedger.cfg").to_str().unwrap(),
        "--map",
        example_dir.join("action-map.yaml").to_str().unwrap(),
        "--seed",
        "42",
        "--iterations",
        "20",
        "--concurrency",
        "0.6",
        "--out",
        explore_out.to_str().unwrap(),
    ]);
    assert_eq!(
        ecode, 1,
        "expected explore against --buggy-race to exit 1, got {ecode}\nstderr:\n{eerr}\njson:\n{ejson}"
    );
    assert!(
        ejson["bugs_found"].as_u64().unwrap_or(0) >= 1,
        "expected at least 1 discovered bug: {ejson}"
    );
    assert!(explore_out.join("explore.json").is_file());
    assert!(explore_out.join("explore.md").is_file());
    assert!(explore_out.join("repro-1.yaml").is_file());
    assert!(explore_out.join("repro-1-replay.html").is_file());
}

#[test]
fn cli_validate_rejects_multi_statement_sql_write_and_sleep_role_with_exit_3() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_str = tmp.path().to_str().unwrap();
    let (code, _, _, stderr) = run_bin(&["init", "--dir", dir_str]);
    assert_eq!(code, 0, "{stderr}");

    let cfg = tmp.path().join("anabasis.yaml");

    // 1. Multi-statement sql_write fails with exit 3 and clear actionable error.
    let multi_sql_spec = tmp.path().join("specs/multi-sql.yaml");
    std::fs::write(
        &multi_sql_spec,
        r#"id: multi-sql-write
title: Multi-statement sql_write
source: test
steps:
  - type: sql_write
    name: seed acquirer and account provider
    role: setup
    statement: |
      INSERT INTO "Acquirer" (id) VALUES ('a1');
      DELETE FROM "AccountProvider" WHERE id = 'p1';
      INSERT INTO "AccountProvider" (id) VALUES ('p2');
  - type: http
    name: health
    service: api
    method: GET
    path: /health
    expect:
      status: 200
"#,
    )
    .unwrap();

    let (code_multi, _, _, stderr_multi) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "validate",
        multi_sql_spec.to_str().unwrap(),
    ]);
    assert_eq!(
        code_multi, 3,
        "expected exit 3 on multi-statement sql_write, stderr: {stderr_multi}"
    );
    assert!(
        stderr_multi.contains("sql_write")
            && stderr_multi.contains("found 3")
            && stderr_multi.contains("separate sql_write steps"),
        "unexpected stderr: {stderr_multi}"
    );

    // 2. `role: setup` on `sleep` fails with exit 3 and clear message.
    let sleep_role_spec = tmp.path().join("specs/sleep-role.yaml");
    std::fs::write(
        &sleep_role_spec,
        r#"id: sleep-role
title: Sleep step with role
source: test
steps:
  - type: sleep
    name: pause
    role: setup
    seconds: 1
  - type: http
    name: health
    service: api
    method: GET
    path: /health
    expect:
      status: 200
"#,
    )
    .unwrap();

    let (code_sleep, _, _, stderr_sleep) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "validate",
        sleep_role_spec.to_str().unwrap(),
    ]);
    assert_eq!(
        code_sleep, 3,
        "expected exit 3 on sleep with role, stderr: {stderr_sleep}"
    );
    assert!(
        stderr_sleep.contains("sleep step does not accept 'role'"),
        "unexpected stderr: {stderr_sleep}"
    );

    // 3. Valid spec with multi-statement fixture and single-statement sql_write passes (exit 0).
    let valid_sql_spec = tmp.path().join("specs/valid-sql.yaml");
    std::fs::write(
        &valid_sql_spec,
        r#"id: valid-sql
title: Valid fixture and single-statement sql_write
source: test
requires:
  fixtures:
    - name: multi-statement fixture
      sql: |
        INSERT INTO t VALUES (1);
        DELETE FROM t WHERE id = 1;
steps:
  - type: sql_write
    name: single write with semicolon in string
    role: setup
    statement: "INSERT INTO t (label) VALUES ('a;b;c'); -- ok"
  - type: http
    name: health
    service: api
    method: GET
    path: /health
    expect:
      status: 200
"#,
    )
    .unwrap();

    let (code_ok, _, json_ok, stderr_ok) = run_bin(&[
        "--config",
        cfg.to_str().unwrap(),
        "validate",
        valid_sql_spec.to_str().unwrap(),
    ]);
    assert_eq!(code_ok, 0, "expected exit 0, stderr: {stderr_ok}");
    assert_eq!(json_ok["valid"], true);
}

#[test]
fn cli_validate_refuses_hidden_steps_without_their_actions_exit_3() {
    let example = repo_root().join("examples/python-wallet");
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    for file in ["WalletLedger.tla", "WalletLedger.cfg"] {
        std::fs::copy(example.join(file), dir.join(file)).unwrap();
    }
    let config = std::fs::read_to_string(example.join("anabasis.yaml")).unwrap();
    let spec = std::fs::read_to_string(example.join("specs/happy-path.yaml")).unwrap();
    let validate = |default_hidden: u32, formal: &str| {
        let defaults = format!("default_hidden: {default_hidden}");
        let config = config.replace("default_hidden: 0", &defaults);
        std::fs::write(dir.join("anabasis.yaml"), config).unwrap();
        let spec = spec.replace("formal:\n", &format!("formal:\n{formal}"));
        std::fs::write(dir.join("spec.yaml"), spec).unwrap();
        let config = dir.join("anabasis.yaml");
        let spec = dir.join("spec.yaml");
        let args = ["validate", spec.to_str().unwrap()];
        let (code, _, _, stderr) =
            run_bin(&[&["--config", config.to_str().unwrap()], &args[..]].concat());
        (code, stderr)
    };
    assert_eq!(validate(0, "").0, 0);
    assert_eq!(validate(2, "  hidden_actions: [Approve]\n").0, 0);

    let refused = [
        (0, "  hidden: 1\n", "formal.hidden is 1"),
        (2, "", "formal.default_hidden in anabasis.yaml is 2"),
        (0, "  hidden: 1\n  hidden_actions: [Aprove]\n", "'Aprove'"),
    ];
    for (default_hidden, formal, message) in refused {
        let (code, stderr) = validate(default_hidden, formal);
        assert_eq!(code, 3, "{formal}: {stderr}");
        assert!(stderr.contains(message), "{stderr}");
        assert!(stderr.contains("hidden_actions"), "{stderr}");
    }
}
