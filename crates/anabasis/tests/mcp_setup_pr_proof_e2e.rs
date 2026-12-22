//! End-to-end CLI & subprocess tests for Slice 14B:
//! 1. `anabasis setup` (stack detection, `formal.library_paths`, `--agents auto|both|none`,
//!    `.gitignore` idempotency, `.mcp.json` safe merge + conflict refusal without `--force`,
//!    and immediate `anabasis validate` pass).
//! 2. `anabasis pr-proof` CLI (build + `--verify` intact exit 0, 1-byte tamper exit 1,
//!    failing/inconclusive exit 1/2, invalid input exit 3).
//! 3. `anabasis mcp` real child process over stdio JSON-RPC 2.0 (both newline-delimited
//!    and `Content-Length` framing): `initialize`, `notifications/initialized`, `ping`,
//!    `tools/list` (all 13 tools + schemas), `tools/call` (`anabasis_setup`,
//!    `anabasis_validate`, `anabasis_doctor`, `anabasis_pr_proof`), JSON-RPC error codes,
//!    and clean EOF shutdown.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use anabasis::mcp::{PROTOCOL_VERSION, TOOL_NAMES};
use anabasis::suite::{SuiteItem, SuiteOutput, SuiteStatus};
use serde_json::{Value, json};

const ANABASIS_BIN: &str = env!("CARGO_BIN_EXE_anabasis");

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

fn write_suite_json(path: &Path, status: SuiteStatus, replay_rel: Option<&str>) {
    let dir = path.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    let item: SuiteItem = serde_json::from_value(json!({
        "id": "wallet-transfer",
        "title": "Wallet transfer preserves total balance",
        "tags": ["wallet"],
        "file": dir.join("wallet-transfer.yaml"),
        "status": status,
        "summary": "all steps verified",
        "replay": replay_rel,
        "forged_ip": false,
        "attempts": 1,
        "duration_ms": 85
    }))
    .unwrap();

    let passed = usize::from(status == SuiteStatus::Pass);
    let failed = usize::from(status == SuiteStatus::Fail);
    let flaky = usize::from(status == SuiteStatus::Flaky);
    let inconclusive = usize::from(status == SuiteStatus::Inconclusive);
    let not_run = usize::from(status == SuiteStatus::NotRun);

    let suite = SuiteOutput {
        sha: Some("abcdef1234567890".to_string()),
        dir: dir.to_path_buf(),
        out_dir: dir.to_path_buf(),
        parallel: 1,
        budget_min: None,
        duration_ms: 85,
        total: 1,
        passed,
        failed,
        flaky,
        inconclusive,
        not_run,
        causes: Default::default(),
        phase_totals: Default::default(),
        skipped_subdirs: vec![],
        forged_ip_specs: vec![],
        items: vec![item],
        formal_coverage: vec![],
        formal_coverage_warnings: vec![],
    };

    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(&suite).unwrap()),
    )
    .unwrap();
}

// =============================================================================
// 1. `anabasis setup` E2E
// =============================================================================

#[test]
fn cli_setup_both_mcp_stack_detection_merge_and_validate() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let dir_str = dir.to_str().unwrap();

    // Populate fake repo markers: package.json + formal/ + pre-existing .mcp.json & .gitignore.
    std::fs::write(dir.join("package.json"), r#"{"name":"demo-api"}"#).unwrap();
    std::fs::create_dir_all(dir.join("formal")).unwrap();
    std::fs::write(dir.join("formal/Demo.tla"), "---- MODULE Demo ----\n====\n").unwrap();
    std::fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
    std::fs::write(
        dir.join(".mcp.json"),
        r#"{
  "mcpServers": {
    "existing-server": {
      "command": "node",
      "args": ["server.js"]
    }
  }
}
"#,
    )
    .unwrap();

    let (code, _stdout, json, stderr) =
        run_bin(&["setup", "--dir", dir_str, "--agents", "both", "--mcp"]);
    assert_eq!(code, 0, "setup failed:\nstderr: {stderr}");

    // Verify structured JSON output fields.
    assert_eq!(json["gitignore_updated"], true);
    let stack = json["detected_stack"].as_array().unwrap();
    assert!(stack.iter().any(|v| v == "node"), "stack: {stack:?}");
    assert!(stack.iter().any(|v| v == "tla+"), "stack: {stack:?}");
    assert_eq!(json["skills_written"].as_array().unwrap().len(), 2);
    assert!(json["mcp_config_path"].is_string());

    // Verify all expected files were created.
    let cfg_path = dir.join("anabasis.yaml");
    let spec_path = dir.join("specs/health.yaml");
    let agents_skill = dir.join(".agents/skills/anabasis/SKILL.md");
    let claude_skill = dir.join(".claude/skills/anabasis/SKILL.md");
    let mcp_path = dir.join(".mcp.json");

    assert!(cfg_path.is_file());
    assert!(spec_path.is_file());
    assert!(agents_skill.is_file());
    assert!(claude_skill.is_file());
    assert!(mcp_path.is_file());

    // Verify generated anabasis.yaml includes formal.library_paths: ["formal"].
    let cfg_text = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        cfg_text.contains(r#"library_paths: ["formal"]"#),
        "expected formal.library_paths in anabasis.yaml:\n{cfg_text}"
    );

    // Verify .gitignore preserved existing content and added .anabasis/.
    let gitignore = std::fs::read_to_string(dir.join(".gitignore")).unwrap();
    assert_eq!(gitignore, "dist/\n.anabasis/\n");

    // Verify SKILL.md has valid frontmatter and key workflow instructions.
    for skill_file in [&agents_skill, &claude_skill] {
        let skill = std::fs::read_to_string(skill_file).unwrap();
        assert!(skill.starts_with("---\nname: anabasis\n"));
        assert!(skill.contains("anabasis pr-proof"));
        assert!(skill.contains("replay.html"));
        assert!(skill.contains("<redacted>"));
    }

    // Verify .mcp.json safely merged without losing `existing-server`.
    let mcp_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&mcp_path).unwrap()).unwrap();
    assert_eq!(mcp_json["mcpServers"]["existing-server"]["command"], "node");
    assert_eq!(mcp_json["mcpServers"]["anabasis"]["command"], "anabasis");
    assert_eq!(mcp_json["mcpServers"]["anabasis"]["args"], json!(["mcp"]));

    // Generated config + specs/ must immediately pass `anabasis validate` (exit 0).
    let (vcode, _vout, vjson, verr) = run_bin(&[
        "--config",
        cfg_path.to_str().unwrap(),
        "validate",
        dir.join("specs").to_str().unwrap(),
    ]);
    assert_eq!(vcode, 0, "validate failed:\nstderr: {verr}");
    assert_eq!(vjson["valid"], true);
    assert_eq!(vjson["specs"].as_array().unwrap().len(), 1);
    assert_eq!(vjson["specs"][0]["id"], "health-check");

    // Re-running setup without --force must refuse with exit 3.
    let (code_refuse, _, _, err_refuse) =
        run_bin(&["setup", "--dir", dir_str, "--agents", "both", "--mcp"]);
    assert_eq!(
        code_refuse, 3,
        "expected exit 3 without --force, stderr: {err_refuse}"
    );
    assert!(err_refuse.contains("--force"), "{err_refuse}");

    // Re-running with --force succeeds and keeps .gitignore idempotent (gitignore_updated = false).
    let (code_force, _, json_force, err_force) = run_bin(&[
        "setup", "--dir", dir_str, "--agents", "both", "--mcp", "--force",
    ]);
    assert_eq!(code_force, 0, "setup --force failed: {err_force}");
    assert_eq!(json_force["gitignore_updated"], false);
}

#[test]
fn cli_setup_agents_auto_and_mcp_conflict_refusal() {
    // Case A: clean dir -> installs only in .agents/skills/anabasis/SKILL.md
    let clean = tempfile::tempdir().unwrap();
    let (c1, _, j1, e1) = run_bin(&["setup", "--dir", clean.path().to_str().unwrap()]);
    assert_eq!(c1, 0, "{e1}");
    assert_eq!(j1["skills_written"].as_array().unwrap().len(), 1);
    assert!(
        clean
            .path()
            .join(".agents/skills/anabasis/SKILL.md")
            .is_file()
    );
    assert!(
        !clean
            .path()
            .join(".claude/skills/anabasis/SKILL.md")
            .exists()
    );

    // Case B: .claude/ exists and .agents/ does not -> installs only in .claude/
    let claude_dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(claude_dir.path().join(".claude")).unwrap();
    let (c2, _, j2, e2) = run_bin(&["setup", "--dir", claude_dir.path().to_str().unwrap()]);
    assert_eq!(c2, 0, "{e2}");
    assert_eq!(j2["skills_written"].as_array().unwrap().len(), 1);
    assert!(
        claude_dir
            .path()
            .join(".claude/skills/anabasis/SKILL.md")
            .is_file()
    );
    assert!(
        !claude_dir
            .path()
            .join(".agents/skills/anabasis/SKILL.md")
            .exists()
    );

    // Case C: conflicting .mcp.json entry refuses with exit 3 without --force
    let conflict = tempfile::tempdir().unwrap();
    std::fs::write(
        conflict.path().join(".mcp.json"),
        r#"{"mcpServers":{"anabasis":{"command":"other","args":[]}}}"#,
    )
    .unwrap();
    let (c3, _, _, e3) = run_bin(&[
        "setup",
        "--dir",
        conflict.path().to_str().unwrap(),
        "--agents",
        "none",
        "--mcp",
    ]);
    assert_eq!(c3, 3, "expected exit 3 on conflicting .mcp.json: {e3}");
    assert!(!conflict.path().join("anabasis.yaml").exists());
}

#[test]
fn cli_setup_detects_moneria_insiderxl_and_empty_repo_layouts_without_clobbering_config() {
    // 1. moneria-api style repo with existing anabasis.yaml: `--agents claude` preserves config
    //    and writes SKILL.md pointing to real detected paths.
    let moneria = tempfile::tempdir().unwrap();
    let mroot = moneria.path();
    let existing_cfg = "version: 2\nservices:\n  public-api:\n    url: http://127.0.0.1:18080\n";
    std::fs::write(mroot.join("anabasis.yaml"), existing_cfg).unwrap();
    std::fs::create_dir_all(mroot.join("qa/anabasis/specs")).unwrap();
    std::fs::write(
        mroot.join("qa/anabasis/specs/formal-cash-out.yaml"),
        "id: formal-cash-out\ntitle: Cash out\nsteps: []\n",
    )
    .unwrap();
    std::fs::create_dir_all(mroot.join("qa/anabasis/action-maps")).unwrap();
    std::fs::write(
        mroot.join("qa/anabasis/action-maps/cash-out.yaml"),
        "spec: formal/cash-out/CashOut.tla\n",
    )
    .unwrap();
    std::fs::create_dir_all(mroot.join("formal/cash-out")).unwrap();
    std::fs::write(
        mroot.join("formal/cash-out/CashOut.tla"),
        "---- MODULE CashOut ----\n====\n",
    )
    .unwrap();

    let (mcode, _, mjson, merr) = run_bin(&[
        "setup",
        "--dir",
        mroot.to_str().unwrap(),
        "--agents",
        "claude",
    ]);
    assert_eq!(mcode, 0, "moneria setup failed:\nstderr: {merr}");
    assert_eq!(
        std::fs::read_to_string(mroot.join("anabasis.yaml")).unwrap(),
        existing_cfg
    );
    assert!(!mroot.join("specs/health.yaml").exists());
    assert_eq!(mjson["detected_layout"]["specs_dir"], "qa/anabasis/specs");
    assert_eq!(
        mjson["detected_layout"]["example_spec"],
        "qa/anabasis/specs/formal-cash-out.yaml"
    );
    assert_eq!(
        mjson["detected_layout"]["action_maps_dir"],
        "qa/anabasis/action-maps"
    );
    assert_eq!(
        mjson["detected_layout"]["example_action_map"],
        "qa/anabasis/action-maps/cash-out.yaml"
    );
    assert_eq!(
        mjson["detected_layout"]["example_tla"],
        "formal/cash-out/CashOut.tla"
    );

    let mskill = std::fs::read_to_string(mroot.join(".claude/skills/anabasis/SKILL.md")).unwrap();
    assert!(mskill.starts_with("---\nname: anabasis\n"));
    assert!(mskill.contains("qa/anabasis/specs/formal-cash-out.yaml"));
    assert!(mskill.contains("qa/anabasis/action-maps/cash-out.yaml"));
    assert!(mskill.contains("formal/cash-out/CashOut.tla"));
    assert!(mskill.contains("formal.observe_defaults"));
    assert!(!mskill.contains("action_map.yaml"));
    assert!(!mskill.contains("specs/spec.yaml"));

    // Running again without --force refuses to overwrite existing SKILL.md (exit 3).
    let (mcode2, _, _, merr2) = run_bin(&[
        "setup",
        "--dir",
        mroot.to_str().unwrap(),
        "--agents",
        "claude",
    ]);
    assert_eq!(mcode2, 3, "expected exit 3 on second run: {merr2}");
    assert!(merr2.contains("--force"), "{merr2}");

    // 2. InsiderXL style repo: anabasis/formal + anabasis/action-maps + formal/AuctionProxy.tla.
    let insider = tempfile::tempdir().unwrap();
    let iroot = insider.path();
    std::fs::create_dir_all(iroot.join("anabasis/formal")).unwrap();
    std::fs::write(
        iroot.join("anabasis/formal/auction-proxy-formal.yaml"),
        "id: auction-proxy-formal\ntitle: Auction proxy\nsteps: []\n",
    )
    .unwrap();
    std::fs::create_dir_all(iroot.join("anabasis/action-maps")).unwrap();
    std::fs::write(
        iroot.join("anabasis/action-maps/auction-proxy.yaml"),
        "spec: formal/AuctionProxy.tla\n",
    )
    .unwrap();
    std::fs::create_dir_all(iroot.join("formal")).unwrap();
    std::fs::write(
        iroot.join("formal/AuctionProxy.tla"),
        "---- MODULE AuctionProxy ----\n====\n",
    )
    .unwrap();

    let (icode, _, ijson, ierr) = run_bin(&[
        "setup",
        "--dir",
        iroot.to_str().unwrap(),
        "--agents",
        "both",
    ]);
    assert_eq!(icode, 0, "insiderxl setup failed:\nstderr: {ierr}");
    assert_eq!(ijson["detected_layout"]["specs_dir"], "anabasis/formal");
    assert_eq!(
        ijson["detected_layout"]["example_spec"],
        "anabasis/formal/auction-proxy-formal.yaml"
    );
    assert_eq!(
        ijson["detected_layout"]["example_action_map"],
        "anabasis/action-maps/auction-proxy.yaml"
    );
    assert_eq!(
        ijson["detected_layout"]["example_tla"],
        "formal/AuctionProxy.tla"
    );
    let iskill = std::fs::read_to_string(iroot.join(".agents/skills/anabasis/SKILL.md")).unwrap();
    assert!(iskill.contains("anabasis/formal/auction-proxy-formal.yaml"));
    assert!(iskill.contains("anabasis/action-maps/auction-proxy.yaml"));
    assert!(iskill.contains("formal/AuctionProxy.tla"));
    assert!(!iskill.contains("action_map.yaml"));
    assert!(!iskill.contains("specs/spec.yaml"));

    // 3. Empty/new repo: clean defaults.
    let fresh = tempfile::tempdir().unwrap();
    let froot = fresh.path();
    let (fcode, _, fjson, ferr) = run_bin(&["setup", "--dir", froot.to_str().unwrap()]);
    assert_eq!(fcode, 0, "fresh setup failed:\nstderr: {ferr}");
    assert_eq!(fjson["detected_layout"]["specs_dir"], "specs");
    assert_eq!(
        fjson["detected_layout"]["example_spec"],
        "specs/health.yaml"
    );
    assert_eq!(
        fjson["detected_layout"]["example_action_map"],
        "action-map.yaml"
    );
    assert_eq!(fjson["detected_layout"]["mutants_dir"], "mutants");
    assert_eq!(fjson["detected_layout"]["example_tla"], "formal/Model.tla");
    let fskill = std::fs::read_to_string(froot.join(".agents/skills/anabasis/SKILL.md")).unwrap();
    assert!(fskill.contains("specs/health.yaml"));
    assert!(fskill.contains("action-map.yaml"));
    assert!(fskill.contains("mutants/"));
    assert!(fskill.contains("formal/Model.tla"));
    assert!(!fskill.contains("action_map.yaml"));
    assert!(!fskill.contains("specs/spec.yaml"));
}

// =============================================================================
// 2. `anabasis pr-proof` CLI E2E
// =============================================================================

#[test]
fn cli_pr_proof_build_verify_tamper_and_exit_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let ev_dir = tmp.path().join("evidence");
    std::fs::create_dir_all(&ev_dir).unwrap();

    // Write passing suite.json + sibling replay.html
    std::fs::write(ev_dir.join("replay.html"), "<html><body>ok</body></html>").unwrap();
    let suite_path = ev_dir.join("suite.json");
    write_suite_json(&suite_path, SuiteStatus::Pass, Some("replay.html"));

    let out_dir = tmp.path().join("bundle");
    let (bcode, bstdout, bjson, berr) = run_bin(&[
        "pr-proof",
        "--suite",
        suite_path.to_str().unwrap(),
        "--sha",
        "112233445566",
        "--title",
        "Verify wallet transfer",
        "--out",
        out_dir.to_str().unwrap(),
    ]);
    assert_eq!(bcode, 0, "pr-proof build failed:\nstderr: {berr}");
    assert_eq!(bjson["overall_status"], "verified");
    assert_eq!(bjson["exit_code"], 0);
    assert!(out_dir.join("pr-proof.json").is_file());
    assert!(out_dir.join("pr-proof.md").is_file());
    assert_eq!(
        bstdout,
        std::fs::read_to_string(out_dir.join("pr-proof.json")).unwrap()
    );

    // `--verify` intact -> exit 0
    let proof_json_path = out_dir.join("pr-proof.json");
    let (vcode, _, vjson, verr) =
        run_bin(&["pr-proof", "--verify", proof_json_path.to_str().unwrap()]);
    assert_eq!(vcode, 0, "pr-proof --verify failed:\nstderr: {verr}");
    assert_eq!(vjson["valid"], true);
    assert_eq!(vjson["bundle_hash_valid"], true);
    assert_eq!(vjson["manifest_valid"], true);
    assert_eq!(vjson["audit_clean"], true);

    // Tamper 1 byte in pr-proof.json (change title) -> `--verify` exits 1
    let original = std::fs::read_to_string(&proof_json_path).unwrap();
    let tampered = original.replacen("Verify wallet transfer", "Verify wallet transfeR", 1);
    assert_ne!(original, tampered);
    std::fs::write(&proof_json_path, &tampered).unwrap();

    let (tcode, _, tjson, _) =
        run_bin(&["pr-proof", "--verify", proof_json_path.to_str().unwrap()]);
    assert_eq!(tcode, 1, "expected exit 1 on tampered pr-proof.json");
    assert_eq!(tjson["valid"], false);
    assert_eq!(tjson["bundle_hash_valid"], false);

    // Restore pr-proof.json, then tamper 1 byte in referenced suite.json -> `--verify` exits 1
    std::fs::write(&proof_json_path, &original).unwrap();
    let orig_suite = std::fs::read_to_string(&suite_path).unwrap();
    std::fs::write(&suite_path, format!("{orig_suite} ")).unwrap();
    let (mcode, _, mjson, _) =
        run_bin(&["pr-proof", "--verify", proof_json_path.to_str().unwrap()]);
    assert_eq!(mcode, 1, "expected exit 1 on tampered manifest artifact");
    assert_eq!(mjson["valid"], false);
    assert_eq!(mjson["manifest_valid"], false);

    // `--verify` on invalid JSON file -> exit 3
    let bad_file = tmp.path().join("bad.json");
    std::fs::write(&bad_file, "{broken json").unwrap();
    let (bad_code, _, _, _) = run_bin(&["pr-proof", "--verify", bad_file.to_str().unwrap()]);
    assert_eq!(bad_code, 3);

    // Build with inconclusive suite -> exit 2
    let inc_suite = tmp.path().join("inc/suite.json");
    write_suite_json(&inc_suite, SuiteStatus::Inconclusive, None);
    let (inc_code, _, inc_json, _) = run_bin(&[
        "pr-proof",
        "--suite",
        inc_suite.to_str().unwrap(),
        "--out",
        tmp.path().join("bundle-inc").to_str().unwrap(),
    ]);
    assert_eq!(inc_code, 2);
    assert_eq!(inc_json["overall_status"], "inconclusive");

    // Build with no evidence sources -> exit 3
    let (empty_code, _, _, _) = run_bin(&["pr-proof"]);
    assert_eq!(empty_code, 3);

    // Combining `--verify` with `--suite` -> exit 3
    let (mix_code, _, _, _) = run_bin(&[
        "pr-proof",
        "--verify",
        proof_json_path.to_str().unwrap(),
        "--suite",
        suite_path.to_str().unwrap(),
    ]);
    assert_eq!(mix_code, 3);
}

// =============================================================================
// 3. `anabasis mcp` real child-process JSON-RPC 2.0 stdio E2E
// =============================================================================

fn read_json_line(reader: &mut BufReader<impl Read>) -> Value {
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read MCP response line");
    assert!(n > 0, "unexpected EOF waiting for MCP response");
    serde_json::from_str(line.trim()).unwrap_or_else(|e| {
        panic!("invalid JSON from MCP server: {e}\nline: {line}");
    })
}

fn read_content_length_frame(reader: &mut BufReader<impl Read>) -> Value {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).expect("read MCP header");
        assert!(n > 0, "unexpected EOF reading Content-Length headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            content_length = Some(v.trim().parse().expect("valid Content-Length"));
        }
    }
    let len = content_length.expect("missing Content-Length header in response");
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).expect("read MCP body");
    serde_json::from_slice(&buf).expect("valid JSON in Content-Length body")
}

/// Spawns a tiny single-request loopback HTTP server on `127.0.0.1:0` responding `200 OK`
/// to `GET /health` so `anabasis_doctor` can be verified as `healthy: true`.
fn spawn_one_shot_health_server() -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback health server");
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            let _ = stream.flush();
        }
    });
    (port, handle)
}

#[test]
fn cli_mcp_full_stdio_session_setup_validate_doctor_pr_proof_and_eof() {
    let tmp = tempfile::tempdir().unwrap();
    let proj_dir = tmp.path().join("sample-repo");
    std::fs::create_dir_all(proj_dir.join("formal")).unwrap();
    std::fs::write(proj_dir.join("package.json"), r#"{"name":"sample"}"#).unwrap();

    let mut child = Command::new(ANABASIS_BIN)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn anabasis mcp");

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());

    // 1. `initialize` handshake
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "e2e-test", "version": "1.0" }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let init_resp = read_json_line(&mut stdout);
    assert_eq!(init_resp["jsonrpc"], "2.0");
    assert_eq!(init_resp["id"], 1);
    assert_eq!(init_resp["result"]["protocolVersion"], PROTOCOL_VERSION);
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "anabasis");
    assert!(init_resp["result"]["capabilities"]["tools"].is_object());

    // 2. `notifications/initialized` (MUST NOT emit a response!) followed by `ping`.
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        })
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "ping"
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let ping_resp = read_json_line(&mut stdout);
    assert_eq!(ping_resp["id"], 2, "notification should not have replied");
    assert_eq!(ping_resp["result"], json!({}));

    // 3. `tools/list` — verify all 13 tools and schemas.
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/list",
            "params": {}
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let list_resp = read_json_line(&mut stdout);
    assert_eq!(list_resp["id"], 3);
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 13);
    let actual_names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(actual_names, TOOL_NAMES);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object");
        assert!(tool["inputSchema"]["properties"].is_object());
    }

    // 4. `tools/call`: `anabasis_setup` on temp repo.
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "anabasis_setup",
                "arguments": {
                    "dir": proj_dir.to_str().unwrap(),
                    "agents": "both",
                    "mcp": true,
                    "level": 1
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let setup_resp = read_json_line(&mut stdout);
    assert_eq!(setup_resp["id"], 4);
    assert_eq!(setup_resp["result"]["isError"], false);
    let setup_payload: Value =
        serde_json::from_str(setup_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(setup_payload["tool"], "anabasis_setup");
    assert_eq!(setup_payload["exit_code"], 0);
    assert!(proj_dir.join("anabasis.yaml").is_file());
    assert!(proj_dir.join(".agents/skills/anabasis/SKILL.md").is_file());
    assert!(proj_dir.join(".claude/skills/anabasis/SKILL.md").is_file());
    assert!(proj_dir.join(".mcp.json").is_file());

    // 5. `tools/call`: `anabasis_validate` on the newly set up project.
    let cfg_path = proj_dir.join("anabasis.yaml");
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "anabasis_validate",
                "arguments": {
                    "config": cfg_path.to_str().unwrap(),
                    "target": proj_dir.join("specs").to_str().unwrap()
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let val_resp = read_json_line(&mut stdout);
    assert_eq!(val_resp["id"], 5);
    assert_eq!(val_resp["result"]["isError"], false);
    let val_payload: Value =
        serde_json::from_str(val_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(val_payload["exit_code"], 0);
    assert_eq!(val_payload["result"]["valid"], true);
    assert_eq!(val_payload["result"]["specs"].as_array().unwrap().len(), 1);

    // 6. `tools/call`: `anabasis_doctor` against a real loopback health server -> healthy=true, exit_code=0.
    let (port, server_handle) = spawn_one_shot_health_server();
    let healthy_cfg = tmp.path().join("doctor.yaml");
    std::fs::write(
        &healthy_cfg,
        format!(
            "version: 2\nservices:\n  api:\n    url: http://127.0.0.1:{port}\n    healthcheck:\n      path: /health\n      status: 200\n      timeout_s: 5\n"
        ),
    )
    .unwrap();

    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "anabasis_doctor",
                "arguments": {
                    "config": healthy_cfg.to_str().unwrap()
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let doc_resp = read_json_line(&mut stdout);
    server_handle.join().unwrap();
    assert_eq!(doc_resp["id"], 6);
    assert_eq!(doc_resp["result"]["isError"], false);
    let doc_payload: Value =
        serde_json::from_str(doc_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(doc_payload["exit_code"], 0);
    assert_eq!(doc_payload["result"]["healthy"], true);

    // 7. `tools/call`: `anabasis_pr_proof` build + verify over Content-Length framing!
    let suite_file = tmp.path().join("ev/suite.json");
    write_suite_json(&suite_file, SuiteStatus::Pass, None);
    let proof_out = tmp.path().join("mcp-proof");

    let build_msg = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {
            "name": "anabasis_pr_proof",
            "arguments": {
                "suite": suite_file.to_str().unwrap(),
                "out": proof_out.to_str().unwrap(),
                "sha": "cafebabe"
            }
        }
    })
    .to_string();
    write!(
        stdin,
        "Content-Length: {}\r\n\r\n{}",
        build_msg.len(),
        build_msg
    )
    .unwrap();
    stdin.flush().unwrap();

    let proof_resp = read_content_length_frame(&mut stdout);
    assert_eq!(proof_resp["id"], 7);
    assert_eq!(proof_resp["result"]["isError"], false);
    let proof_payload: Value =
        serde_json::from_str(proof_resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(proof_payload["exit_code"], 0);
    assert_eq!(proof_payload["result"]["overall_status"], "verified");

    // Verify via MCP tool call as well
    writeln!(
        stdin,
        "{}",
        json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "anabasis_pr_proof",
                "arguments": {
                    "verify": proof_out.join("pr-proof.json").to_str().unwrap()
                }
            }
        })
    )
    .unwrap();
    stdin.flush().unwrap();

    let verify_resp = read_json_line(&mut stdout);
    assert_eq!(verify_resp["id"], 8);
    assert_eq!(verify_resp["result"]["isError"], false);
    let verify_payload: Value = serde_json::from_str(
        verify_resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(verify_payload["exit_code"], 0);
    assert_eq!(verify_payload["result"]["valid"], true);

    // 8. JSON-RPC error handling (-32700, -32601, -32602).
    writeln!(stdin, "not valid json").unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 9, "method": "does/not/exist"})
    )
    .unwrap();
    writeln!(
        stdin,
        "{}",
        json!({"jsonrpc": "2.0", "id": 10, "method": "tools/call", "params": {"name": "anabasis_run", "arguments": {}}})
    )
    .unwrap();
    stdin.flush().unwrap();

    let err_parse = read_json_line(&mut stdout);
    assert_eq!(err_parse["error"]["code"], -32700);
    let err_method = read_json_line(&mut stdout);
    assert_eq!(err_method["id"], 9);
    assert_eq!(err_method["error"]["code"], -32601);
    let err_params = read_json_line(&mut stdout);
    assert_eq!(err_params["id"], 10);
    assert_eq!(err_params["error"]["code"], -32602);

    // 9. Clean EOF shutdown on stdin -> exit status 0.
    drop(stdin);
    let status = child.wait().expect("wait for anabasis mcp exit");
    assert!(
        status.success(),
        "anabasis mcp did not exit cleanly on EOF: {status:?}"
    );
}
