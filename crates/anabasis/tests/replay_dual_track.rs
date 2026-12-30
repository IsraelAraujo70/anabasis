use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anabasis::config::FormalDefaults;
use anabasis::formal::{
    FormalReport, FormalStatus, ProjectedObservation, check_formal_trace, write_formal_report,
};
use anabasis::replay::{
    FORMAT_VERSION, FormalEntryKind, FormalTrack, HTML_FILE, INDEX_FILE, MARKDOWN_FILE,
    MAX_MARKDOWN_CHARS, PlannedStep, ReplayCommand, ReplayExecution, ReplayIndex,
    regenerate_replay, try_write_replay_files, write_replay_files,
};
use anabasis::runner::FORGED_IP_NOTICE;
use anabasis::spec::{FormalMode, FormalSpec, ReproductionSpec, Role};
use serde_json::{Value, json};

const REPLAY_HTML_TEMPLATE: &str = include_str!("../../anabasis-runner/src/replay.html");

fn formal_fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("formal")
}

fn wallet_formal_spec(constants: BTreeMap<String, Value>) -> FormalSpec {
    FormalSpec {
        spec: "WalletLedger.tla".to_string(),
        cfg: Some("WalletLedger.cfg".to_string()),
        specification: None,
        init: None,
        next: None,
        constants,
        invariants: Vec::new(),
        hidden: Some(1),
        hidden_actions: vec!["OpenAndDebit".to_string()],
        stutter: Some(true),
        limit: Some(50_000),
        constraints: Some(true),
        mode: FormalMode::Strict,
        probes: BTreeMap::new(),
        observe_defaults: None,
        initial: None,
    }
}

fn wallet_defaults() -> FormalDefaults {
    FormalDefaults {
        library_paths: vec!["lib".to_string()],
        default_hidden: 0,
        default_stutter: true,
        default_limit: 50_000,
        priority_models: Vec::new(),
    }
}

fn sample_index(
    command: ReplayCommand,
    verdict: &str,
    executions: Vec<ReplayExecution>,
) -> ReplayIndex {
    ReplayIndex {
        format: FORMAT_VERSION,
        command,
        id: "r-wallet-01".into(),
        title: "Merchant B cannot read Merchant A charge".into(),
        source: "PR #42 / WalletLedger.tla".into(),
        verdict: verdict.into(),
        notices: Vec::new(),
        planned_steps: vec![
            PlannedStep {
                name: "Merchant A creates charge".into(),
                kind: "http".into(),
                role: Role::Setup,
            },
            PlannedStep {
                name: "Merchant B reads charge".into(),
                kind: "http".into(),
                role: Role::Proof,
            },
            PlannedStep {
                name: "Final ledger state".into(),
                kind: "sql".into(),
                role: Role::Proof,
            },
        ],
        executions,
    }
}

fn sample_exec(
    label: &str,
    side: &str,
    outcome: &str,
    steps: Option<&str>,
    formal: Option<&str>,
) -> ReplayExecution {
    ReplayExecution {
        label: label.into(),
        side: side.into(),
        sha: Some("a1b2c3d4e5f60718293a4b5c6d7e8f9012345678".into()),
        outcome: outcome.into(),
        summary: "'Merchant B reads charge': expected status 403, got 200".into(),
        duration_ms: 1234,
        steps: steps.map(str::to_string),
        formal: formal.map(str::to_string),
        cause: None,
    }
}

fn http_step(step: u64, name: &str, role: &str, verdict: &str, status: u64, body: Value) -> Value {
    json!({
        "step": step,
        "type": "http",
        "name": name,
        "role": role,
        "verdict": verdict,
        "detail": format!("status {status}"),
        "duration_ms": 14,
        "sent": {
            "service": "public-api",
            "provider": null,
            "method": "GET",
            "path": "/v1/charges/1",
            "persona": "merchantB",
            "headers": {},
            "body": null
        },
        "received": {
            "status": status,
            "body": body
        }
    })
}

fn write_steps(dir: &Path, sub: &str, lines: &[Value]) {
    let sub_dir = dir.join(sub);
    std::fs::create_dir_all(&sub_dir).unwrap();
    let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(sub_dir.join("steps.jsonl"), body).unwrap();
}

fn extract_embedded_json(html: &str) -> Value {
    let open = r#"<script id="replay-data" type="application/json">"#;
    let after = html
        .split_once(open)
        .expect("embedded replay-data script tag")
        .1;
    let json_text = after.split_once("</script>").expect("closing script tag").0;
    serde_json::from_str(json_text).expect("valid embedded JSON payload")
}

// -----------------------------------------------------------------------------
// 1. HTML security invariants (XSS, CSP, zero external assets, redaction)
// -----------------------------------------------------------------------------

#[test]
fn html_escapes_script_close_comments_and_xss_payloads_with_exact_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let attack =
        "</script><script>alert(1)</script><!--<img src=x onerror=alert(2)>&amp;\u{2028}\u{2029}";

    write_steps(
        dir.path(),
        "run",
        &[http_step(
            1,
            attack,
            "proof",
            "mismatch",
            200,
            json!({ "evil": attack }),
        )],
    );

    let mut idx = sample_index(
        ReplayCommand::Run,
        "Fail",
        vec![sample_exec(
            "run",
            "run",
            "Fail",
            Some("run/steps.jsonl"),
            None,
        )],
    );
    idx.title = format!("Title {attack} __DATA__");
    idx.notices = vec![format!("Notice {attack}")];

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    let html = std::fs::read_to_string(&outputs.html_path).unwrap();

    // No extra <script>, </script>, or <img> tags injected by untrusted payloads.
    assert_eq!(
        html.matches("<script").count(),
        REPLAY_HTML_TEMPLATE.matches("<script").count()
    );
    assert_eq!(
        html.matches("</script>").count(),
        REPLAY_HTML_TEMPLATE.matches("</script>").count()
    );
    assert_eq!(
        html.matches("<img").count(),
        REPLAY_HTML_TEMPLATE.matches("<img").count()
    );
    assert!(
        html.contains("&lt;/script&gt;"),
        "title must be HTML-escaped"
    );
    assert!(html.contains("default-src 'none'"));
    assert!(!html.contains("innerHTML"));
    assert!(!html.contains("http://"));
    assert!(!html.contains("https://"));

    // Embedded JSON round-trips the exact untrusted strings safely.
    let data = extract_embedded_json(&html);
    assert_eq!(data["title"], json!(idx.title));
    assert_eq!(data["executions"][0]["steps"][0]["name"], json!(attack));
    assert_eq!(
        data["executions"][0]["steps"][0]["received"]["body"]["evil"],
        json!(attack)
    );
}

#[test]
fn secrets_and_jwts_in_index_steps_and_formal_are_scrubbed() {
    let dir = tempfile::tempdir().unwrap();
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";

    write_steps(
        dir.path(),
        "run",
        &[http_step(
            1,
            &format!("step with {jwt}"),
            "proof",
            "match",
            200,
            json!({
                "accessToken": "super-secret-value",
                "note": format!("bearer {jwt}")
            }),
        )],
    );

    let mut idx = sample_index(
        ReplayCommand::Run,
        "Pass",
        vec![sample_exec(
            "run",
            "run",
            "Pass",
            Some("run/steps.jsonl"),
            None,
        )],
    );
    idx.title = format!("Replay {jwt}");
    idx.executions[0].summary = format!("Saw {jwt}");

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    for path in [
        &outputs.index_path,
        &outputs.html_path,
        &outputs.markdown_path,
    ] {
        let content = std::fs::read_to_string(path).unwrap();
        assert!(!content.contains(jwt), "JWT leaked in {}", path.display());
        assert!(
            !content.contains("super-secret-value"),
            "secret field leaked in {}",
            path.display()
        );
    }
}

// -----------------------------------------------------------------------------
// 2. Path traversal, absolute paths, symlink escapes, malformed lines
// -----------------------------------------------------------------------------

#[test]
fn rejects_traversal_and_absolute_paths_for_steps_and_formal() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_steps(
        outside.path(),
        "ext",
        &[http_step(1, "outside", "proof", "match", 200, json!({}))],
    );
    std::fs::write(outside.path().join("ext/formal.json"), "{}").unwrap();

    for bad in [
        "../ext/steps.jsonl".to_string(),
        outside.path().join("ext/steps.jsonl").display().to_string(),
        "./before-1/../../ext/steps.jsonl".to_string(),
        "before-1\\steps.jsonl".to_string(),
        String::new(),
    ] {
        let idx = sample_index(
            ReplayCommand::Run,
            "Pass",
            vec![sample_exec("run", "run", "Pass", Some(&bad), None)],
        );
        let err = write_replay_files(dir.path(), &idx).unwrap_err();
        assert!(
            format!("{err:#}").contains("relative paths"),
            "steps '{bad}': {err:#}"
        );
        assert!(!dir.path().join(HTML_FILE).exists());
        assert!(!dir.path().join(INDEX_FILE).exists());
    }

    // Valid steps, bad formal path.
    write_steps(
        dir.path(),
        "run",
        &[http_step(1, "ok", "proof", "match", 200, json!({}))],
    );
    for bad in [
        "../ext/formal.json".to_string(),
        outside.path().join("ext/formal.json").display().to_string(),
        "./run/../../ext/formal.json".to_string(),
        String::new(),
    ] {
        let idx = sample_index(
            ReplayCommand::Run,
            "Pass",
            vec![sample_exec(
                "run",
                "run",
                "Pass",
                Some("run/steps.jsonl"),
                Some(&bad),
            )],
        );
        let err = write_replay_files(dir.path(), &idx).unwrap_err();
        assert!(
            format!("{err:#}").contains("relative paths"),
            "formal '{bad}': {err:#}"
        );
        assert!(!dir.path().join(HTML_FILE).exists());
    }
}

#[cfg(unix)]
#[test]
fn rejects_symlinks_escaping_evidence_dir_for_steps_and_formal() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write_steps(
        outside.path(),
        "secret",
        &[http_step(
            1,
            "secret step",
            "proof",
            "match",
            200,
            json!({}),
        )],
    );
    std::fs::write(outside.path().join("secret/formal.json"), "{}").unwrap();

    // 1) Subdirectory symlink escaping evidence_dir for steps.jsonl
    symlink(outside.path().join("secret"), dir.path().join("run")).unwrap();
    let idx = sample_index(
        ReplayCommand::Run,
        "Pass",
        vec![sample_exec(
            "run",
            "run",
            "Pass",
            Some("run/steps.jsonl"),
            None,
        )],
    );
    let err = write_replay_files(dir.path(), &idx).unwrap_err();
    assert!(format!("{err:#}").contains("outside"), "{err:#}");
    assert!(!dir.path().join(HTML_FILE).exists());

    // 2) File symlink escaping evidence_dir for steps.jsonl
    std::fs::remove_file(dir.path().join("run")).unwrap();
    std::fs::create_dir(dir.path().join("run")).unwrap();
    symlink(
        outside.path().join("secret/steps.jsonl"),
        dir.path().join("run/steps.jsonl"),
    )
    .unwrap();
    let err = write_replay_files(dir.path(), &idx).unwrap_err();
    assert!(format!("{err:#}").contains("outside"), "{err:#}");

    // 3) Valid steps.jsonl, file symlink escaping evidence_dir for formal.json
    std::fs::remove_file(dir.path().join("run/steps.jsonl")).unwrap();
    write_steps(
        dir.path(),
        "run",
        &[http_step(1, "inside", "proof", "match", 200, json!({}))],
    );
    symlink(
        outside.path().join("secret/formal.json"),
        dir.path().join("run/formal.json"),
    )
    .unwrap();
    let idx_formal = sample_index(
        ReplayCommand::Run,
        "Pass",
        vec![sample_exec(
            "run",
            "run",
            "Pass",
            Some("run/steps.jsonl"),
            Some("run/formal.json"),
        )],
    );
    let err = write_replay_files(dir.path(), &idx_formal).unwrap_err();
    assert!(format!("{err:#}").contains("outside"), "{err:#}");

    // 4) Directory in place of formal.json rejected
    std::fs::remove_file(dir.path().join("run/formal.json")).unwrap();
    std::fs::create_dir(dir.path().join("run/formal.json")).unwrap();
    let err = write_replay_files(dir.path(), &idx_formal).unwrap_err();
    assert!(format!("{err:#}").contains("regular file"), "{err:#}");
    assert!(!dir.path().join(HTML_FILE).exists());
}

#[test]
fn rejects_malformed_jsonl_unknown_step_type_and_bad_format_version() {
    let dir = tempfile::tempdir().unwrap();
    let idx = sample_index(
        ReplayCommand::Run,
        "Pass",
        vec![sample_exec(
            "run",
            "run",
            "Pass",
            Some("run/steps.jsonl"),
            None,
        )],
    );
    let good = http_step(1, "ok", "proof", "match", 200, json!({}));

    let bad_lines = [
        json!({"step": 1}),
        json!({"step": "1", "type": "http", "name": "a", "role": "proof", "verdict": "match"}),
        json!({"step": 1, "type": "unknown_exec", "name": "a", "role": "proof", "verdict": "match"}),
        json!({"step": 1, "type": "http", "name": "a", "role": "admin", "verdict": "match"}),
        json!({"step": 1, "type": "http", "name": "a", "role": "proof", "verdict": "maybe"}),
        json!([1, 2, 3]),
    ];

    for bad in bad_lines {
        write_steps(dir.path(), "run", &[good.clone(), bad.clone()]);
        let err = write_replay_files(dir.path(), &idx).unwrap_err();
        assert!(
            format!("{err:#}").contains("line 2"),
            "expected line 2 error for {bad}: {err:#}"
        );
    }

    // Broken JSON syntax
    std::fs::write(dir.path().join("run/steps.jsonl"), "{not valid json\n").unwrap();
    assert!(write_replay_files(dir.path(), &idx).is_err());

    // Unsupported format version in replay.json
    std::fs::write(dir.path().join(INDEX_FILE), r#"{"format": 99}"#).unwrap();
    assert!(regenerate_replay(dir.path()).is_err());

    // try_write_replay_files returns None without panicking on missing files
    assert_eq!(
        try_write_replay_files(&dir.path().join("missing"), &idx),
        None
    );
}

// -----------------------------------------------------------------------------
// 3. Pair / Mutant / Flaky / Startup-failure / Regenerate / from_spec
// -----------------------------------------------------------------------------

#[test]
fn pair_replay_roundtrips_regenerates_and_handles_startup_failure() {
    let dir = tempfile::tempdir().unwrap();
    write_steps(
        dir.path(),
        "before-1",
        &[
            http_step(
                1,
                "Merchant A creates charge",
                "setup",
                "match",
                201,
                json!({}),
            ),
            http_step(
                2,
                "Merchant B reads charge",
                "proof",
                "mismatch",
                200,
                json!({"id": "chg_1"}),
            ),
        ],
    );
    write_steps(
        dir.path(),
        "after-1",
        &[
            http_step(
                1,
                "Merchant A creates charge",
                "setup",
                "match",
                201,
                json!({}),
            ),
            http_step(
                2,
                "Merchant B reads charge",
                "proof",
                "match",
                403,
                json!({"code": "FORBIDDEN"}),
            ),
            json!({
                "step": 3,
                "type": "sql",
                "name": "Final ledger state",
                "role": "proof",
                "verdict": "match",
                "detail": "1 row",
                "duration_ms": 5,
                "sent": { "query": "SELECT id FROM charges" },
                "received": { "rows": [{ "id": "chg_1" }] }
            }),
        ],
    );

    let mut failed_startup = sample_exec("after 2", "after", "Inconclusive", None, None);
    failed_startup.summary = "postgres template clone failed: connection refused".into();

    let idx = sample_index(
        ReplayCommand::Pair,
        "Valid",
        vec![
            sample_exec(
                "before 1",
                "before",
                "Fail",
                Some("before-1/steps.jsonl"),
                None,
            ),
            sample_exec(
                "after 1",
                "after",
                "Pass",
                Some("after-1/steps.jsonl"),
                None,
            ),
            failed_startup,
        ],
    );

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    assert_eq!(outputs.html_path, dir.path().join(HTML_FILE));
    assert_eq!(outputs.markdown_path, dir.path().join(MARKDOWN_FILE));

    let html = std::fs::read_to_string(&outputs.html_path).unwrap();
    let data = extract_embedded_json(&html);
    assert_eq!(data["executions"][0]["steps"].as_array().unwrap().len(), 2);
    assert_eq!(data["executions"][1]["steps"][1]["received"]["status"], 403);
    assert_eq!(data["executions"][2]["steps"], json!([]));
    assert!(
        data["executions"][2]["summary"]
            .as_str()
            .unwrap()
            .contains("connection refused")
    );

    let md = std::fs::read_to_string(&outputs.markdown_path).unwrap();
    assert!(
        md.contains("| 2 | ✗ | **Merchant B reads charge** | `GET /v1/charges/1` (merchantB) → 200 | status 200 |"),
        "{md}"
    );
    assert!(md.contains("| 3 | · | 1 step not run |"), "{md}");
    assert!(
        md.contains("No steps ran: postgres template clone failed: connection refused"),
        "{md}"
    );
    let before_pos = md
        .find("before 1 · step 2 (mismatch)")
        .expect("before detail");
    let after_pos = md.find("after 1 · step 2 (match)").expect("after detail");
    assert!(before_pos < after_pos, "{md}");

    // Regenerate from replay.json reproduces identical files.
    std::fs::remove_file(&outputs.html_path).unwrap();
    std::fs::remove_file(&outputs.markdown_path).unwrap();
    let regen = regenerate_replay(dir.path()).unwrap();
    assert_eq!(std::fs::read_to_string(&regen.html_path).unwrap(), html);
    assert_eq!(std::fs::read_to_string(&regen.markdown_path).unwrap(), md);
}

#[test]
fn flaky_execution_surfaces_anomalous_run_in_markdown_and_embedded_json() {
    let dir = tempfile::tempdir().unwrap();
    write_steps(
        dir.path(),
        "clean-1",
        &[http_step(
            1,
            "Check charge",
            "proof",
            "match",
            200,
            json!({"ok": true}),
        )],
    );
    write_steps(
        dir.path(),
        "clean-2",
        &[http_step(
            1,
            "Check charge",
            "proof",
            "mismatch",
            500,
            json!({"err": "boom"}),
        )],
    );

    let idx = sample_index(
        ReplayCommand::Mutant,
        "Flaky",
        vec![
            sample_exec(
                "clean 1",
                "clean",
                "Pass",
                Some("clean-1/steps.jsonl"),
                None,
            ),
            sample_exec(
                "clean 2",
                "clean",
                "Fail",
                Some("clean-2/steps.jsonl"),
                None,
            ),
        ],
    );

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    let md = std::fs::read_to_string(&outputs.markdown_path).unwrap();
    // Both distinct outcomes on the same side receive their own step table.
    assert_eq!(md.matches("| # | | Step |").count(), 2, "{md}");
    assert!(md.contains("clean 2 · step 1 (mismatch)"), "{md}");
    assert!(md.contains("\"err\": \"boom\""), "{md}");
}

#[test]
fn index_from_spec_records_forged_ip_notice_and_redacts_jwts() {
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature";
    let yaml = format!(
        r#"
id: forged-ip-demo
title: Forged IP check {jwt}
source: PR #99
requires:
  forge_origin_ip: true
steps:
  - type: sql
    name: prepare
    role: setup
    query: SELECT 1
    expect: []
  - type: http
    name: verify
    service: api
    method: GET
    path: /check
    headers:
      x-forwarded-for: "203.0.113.5"
    expect:
      status: 200
"#
    );
    let spec: ReproductionSpec = serde_yaml::from_str(&yaml).unwrap();
    let idx = ReplayIndex::from_spec(
        ReplayCommand::Run,
        &spec,
        "Pass",
        vec!["extra note".into()],
        Vec::new(),
    );
    assert_eq!(idx.title, "Forged IP check <redacted-jwt>");
    assert_eq!(
        idx.notices,
        vec![FORGED_IP_NOTICE.to_string(), "extra note".to_string()]
    );
    assert_eq!(idx.planned_steps.len(), 2);
    assert_eq!(idx.planned_steps[0].kind, "sql");
    assert_eq!(idx.planned_steps[0].role, Role::Setup);
    assert_eq!(idx.planned_steps[1].kind, "http");
    assert_eq!(idx.planned_steps[1].role, Role::Proof);
}

// -----------------------------------------------------------------------------
// 4. Markdown neutralization & hard 60,000-character ceiling
// -----------------------------------------------------------------------------

#[test]
fn markdown_neutralizes_mentions_issues_links_html_table_pipes_and_fences() {
    let dir = tempfile::tempdir().unwrap();
    let body = json!({
        "text": "breaks ``` fence and pings @alice\n```` four ticks"
    });
    let mut step1 = http_step(
        1,
        "step with @bob and #123 and | pipe",
        "proof",
        "mismatch",
        500,
        body,
    );
    step1["detail"] = json!("redirected to http://evil.example/phish and WWW.evil.example");

    let mut step2 = http_step(2, "route with pipe", "proof", "match", 200, json!({}));
    step2["sent"]["path"] =
        json!("/x\\|![img](https://evil.example/p.png) @charlie `tick` | <img src=x>");

    write_steps(dir.path(), "before-1", &[step1, step2]);

    let mut idx = sample_index(
        ReplayCommand::Pair,
        "Fail",
        vec![sample_exec(
            "before 1",
            "before",
            "Fail",
            Some("before-1/steps.jsonl"),
            None,
        )],
    );
    idx.title = "Alert @team/eng on #42 <b>bold</b> | pipe".into();
    idx.executions[0].summary =
        "ping @someone `tick`, visit https://evil.example/x and www.evil.example".into();

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    let md = std::fs::read_to_string(&outputs.markdown_path).unwrap();

    let autolink_re = regex::Regex::new(r"[@#][0-9A-Za-z]").unwrap();
    let inline_code_re = regex::Regex::new(r"`[^`]*`").unwrap();
    let mut active_fence: Option<String> = None;

    for line in md.lines() {
        let ticks = line.len() - line.trim_start_matches('`').len();
        match &active_fence {
            Some(f) if line == f => {
                active_fence = None;
                continue;
            }
            Some(_) => continue,
            None if ticks >= 3 => {
                active_fence = Some("`".repeat(ticks));
                continue;
            }
            None => {}
        }
        let outside_code = inline_code_re.replace_all(line, "");
        assert!(!outside_code.contains('`'), "unmatched backtick in: {line}");
        assert!(
            !autolink_re.is_match(&outside_code),
            "unneutralized @mention or #issue in: {line}"
        );
        assert!(
            !outside_code.contains("<b>") && !outside_code.contains("<img"),
            "raw HTML in: {line}"
        );
        assert!(
            !outside_code.contains("://"),
            "clickable URL scheme in: {line}"
        );
        assert!(
            !outside_code.to_ascii_lowercase().contains("www."),
            "clickable www link in: {line}"
        );
        assert!(!outside_code.contains("!["), "markdown image in: {line}");
    }
    assert!(active_fence.is_none(), "unclosed code fence:\n{md}");
    assert!(
        md.contains("\n`````json\n"),
        "expected 5-backtick fence:\n{md}"
    );

    // Every table row has exactly 6 `|` delimiters and zero `\|` escapes!
    for n in [1, 2] {
        let row = md
            .lines()
            .find(|l| l.starts_with(&format!("| {n} |")))
            .expect("table row");
        assert!(!row.contains("\\|"), "unexpected backslash-pipe in: {row}");
        assert_eq!(row.matches('|').count(), 6, "broken columns in: {row}");
    }
    let route_row = md.lines().find(|l| l.starts_with("| 2 |")).unwrap();
    assert!(
        route_row.contains(
            "`GET /x\\│![img](https://evil.example/p.png) @charlie 'tick' │ <img src=x>`"
        ),
        "{route_row}"
    );
}

#[test]
fn markdown_stays_under_60000_chars_under_giant_and_expanding_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let expanding = "@<&#|".repeat(200);
    let huge_body = json!({ "items": vec![expanding.clone(); 50] });

    let mut clean_steps: Vec<Value> = (0..6)
        .map(|i| http_step(0, &format!("setup {i}"), "setup", "match", 200, json!({})))
        .collect();
    clean_steps.extend((1..=80).map(|n| {
        let mut s = http_step(
            n,
            &format!("{n} {expanding}"),
            "proof",
            "match",
            200,
            huge_body.clone(),
        );
        s["detail"] = json!(expanding);
        s
    }));

    let mut mutant_steps = clean_steps.clone();
    if let Some(last) = mutant_steps.last_mut() {
        last["verdict"] = json!("mismatch");
        last["received"]["status"] = json!(500);
    }

    write_steps(dir.path(), "clean-1", &clean_steps);
    write_steps(dir.path(), "mutant-1", &mutant_steps);

    let mut idx = sample_index(
        ReplayCommand::Mutant,
        "Kills",
        vec![
            sample_exec(
                "clean 1",
                "clean",
                "Pass",
                Some("clean-1/steps.jsonl"),
                None,
            ),
            sample_exec(
                "mutant 1",
                "mutant",
                "Fail",
                Some("mutant-1/steps.jsonl"),
                None,
            ),
        ],
    );
    idx.title = expanding.clone();
    idx.source = expanding.clone();
    idx.notices = vec![expanding.clone()];
    for e in &mut idx.executions {
        e.summary = expanding.clone();
    }

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    let md = std::fs::read_to_string(&outputs.markdown_path).unwrap();
    assert!(
        md.chars().count() <= MAX_MARKDOWN_CHARS,
        "markdown length {} exceeded {MAX_MARKDOWN_CHARS}",
        md.chars().count()
    );
    assert!(md.contains("| 0 | ✓ | 6 setup steps matched |"), "{md}");
    assert!(md.contains("rows omitted; see `replay.html`"), "{md}");
    assert!(
        md.contains("mutant 1 · step 80 (mismatch)"),
        "decisive mismatch missing"
    );
    assert!(
        md.contains("clean 1 · step 80 (match)"),
        "counterpart step missing"
    );

    // Extreme header overflow (400 executions) falls back cleanly under 60,000 chars.
    let dir2 = tempfile::tempdir().unwrap();
    let mut huge_idx = idx.clone();
    huge_idx.executions = (0..400)
        .map(|i| ReplayExecution {
            label: format!("run {i}"),
            side: "run".into(),
            sha: Some("a".repeat(40)),
            outcome: "Pass".into(),
            summary: expanding.clone(),
            duration_ms: 10,
            steps: None,
            formal: None,
            cause: None,
        })
        .collect();
    let out2 = write_replay_files(dir2.path(), &huge_idx).unwrap();
    let md2 = std::fs::read_to_string(&out2.markdown_path).unwrap();
    assert!(md2.chars().count() <= MAX_MARKDOWN_CHARS);
    assert!(
        md2.contains("exceeded the 60000-character Markdown limit"),
        "{md2}"
    );
}

// -----------------------------------------------------------------------------
// 5. Dual-Track tests with real `everystate::conform` FormalReport
// -----------------------------------------------------------------------------

#[test]
fn dual_track_conforming_trace_with_hidden_and_stutter_steps() {
    let dir = tempfile::tempdir().unwrap();
    let formal_spec = wallet_formal_spec(BTreeMap::new());
    let defaults = wallet_defaults();
    let roots = vec![formal_fixtures_dir()];

    // Observation 1 (initial): available=5, status[t1]="NONE"
    // Observation 2 (step 2): action Approve(t1) -> everystate infers OpenAndDebit(t1) as a HIDDEN step!
    // Observation 3 (step 3): no action, same state -> matched as STUTTER!
    let observations = vec![
        ProjectedObservation {
            action: None,
            params: None,
            burst: Vec::new(),
            state: BTreeMap::from([
                ("available".into(), json!(5)),
                ("status".into(), json!({"t1": "NONE", "...": 0})),
                ("debits".into(), json!({"t1": 0, "...": 0})),
            ]),
            step_index: Some(0),
            step_name: Some("initial".into()),
            actors: Vec::new(),
            read: None,
        },
        ProjectedObservation {
            action: Some("Approve".into()),
            params: Some(json!(["t1"])),
            burst: Vec::new(),
            state: BTreeMap::from([
                ("available".into(), json!(3)),
                ("status".into(), json!({"t1": "APPROVED", "...": 0})),
                ("debits".into(), json!({"t1": 1, "...": 0})),
            ]),
            step_index: Some(2),
            step_name: Some("Confirm settlement".into()),
            actors: Vec::new(),
            read: None,
        },
        ProjectedObservation {
            action: None,
            params: None,
            burst: Vec::new(),
            state: BTreeMap::from([
                ("available".into(), json!(3)),
                ("status".into(), json!({"t1": "APPROVED", "...": 0})),
            ]),
            step_index: Some(3),
            step_name: Some("Verify unchanged balance".into()),
            actors: Vec::new(),
            read: None,
        },
    ];

    let report = check_formal_trace(&formal_spec, &defaults, &roots, &observations)
        .expect("formal check should succeed");
    assert_eq!(report.status, FormalStatus::Conforms);
    assert!(
        report
            .behavior
            .iter()
            .any(|b| b.observation_index.is_none() && b.action.as_deref() == Some("OpenAndDebit")),
        "expected inferred hidden OpenAndDebit step in behavior: {:?}",
        report.behavior
    );
    assert!(
        report.behavior.iter().any(|b| b.stutter),
        "expected stutter step in behavior: {:?}",
        report.behavior
    );

    write_steps(
        dir.path(),
        "run",
        &[
            json!({
                "step": 0,
                "type": "formal_observe",
                "name": "initial",
                "role": "setup",
                "verdict": "match",
                "detail": "captured initial formal observation",
                "duration_ms": 2,
                "sent": {"probes": ["wallet"]},
                "received": {"probe_count": 1}
            }),
            http_step(
                1,
                "Open transfer",
                "setup",
                "match",
                202,
                json!({"tx": "t1"}),
            ),
            http_step(
                2,
                "Confirm settlement",
                "proof",
                "match",
                200,
                json!({"status": "APPROVED", "available": 3}),
            ),
            json!({
                "step": 3,
                "type": "sql",
                "name": "Verify unchanged balance",
                "role": "proof",
                "verdict": "match",
                "detail": "available = 3",
                "duration_ms": 4,
                "sent": {"query": "SELECT available FROM wallet"},
                "received": {"rows": [{"available": 3}]}
            }),
        ],
    );
    write_formal_report(&dir.path().join("run/formal.json"), &report, &[]).unwrap();

    let idx = sample_index(
        ReplayCommand::Run,
        "Pass",
        vec![sample_exec(
            "run",
            "run",
            "Pass",
            Some("run/steps.jsonl"),
            Some("run/formal.json"),
        )],
    );

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    let html = std::fs::read_to_string(&outputs.html_path).unwrap();
    let data = extract_embedded_json(&html);

    // Exact round-trip of FormalReport inside replay.html
    let roundtrip: FormalReport =
        serde_json::from_value(data["executions"][0]["formal"].clone()).unwrap();
    assert_eq!(roundtrip, report.redacted(&[]));

    // Verify dual-track linkage via step_index
    let track: FormalTrack =
        serde_json::from_value(data["executions"][0]["formal_track"].clone()).unwrap();
    assert!(
        track
            .entries
            .iter()
            .any(|e| e.kind == FormalEntryKind::Init)
    );
    let hidden_entry = track
        .entries
        .iter()
        .find(|e| e.kind == FormalEntryKind::Hidden)
        .expect("hidden formal track entry");
    assert_eq!(hidden_entry.action.as_deref(), Some("OpenAndDebit"));
    assert_eq!(hidden_entry.step_index, None);
    assert_eq!(
        hidden_entry.linked_step_index,
        Some(2),
        "hidden step must bridge into concrete step 2"
    );
    assert!(hidden_entry.changed_vars.contains(&"available".to_string()));

    let step2_links = track.step_links.get(&2).expect("step 2 formal links");
    assert!(
        step2_links.len() >= 2,
        "step 2 should link both hidden OpenAndDebit and observed Approve: {step2_links:?}"
    );
    assert!(track.step_links.contains_key(&0));
    assert!(track.step_links.contains_key(&3));

    // Verify Markdown formal summary
    let md = std::fs::read_to_string(&outputs.markdown_path).unwrap();
    assert!(md.contains("### Formal Trace (TLA+) — run"), "{md}");
    assert!(md.contains("`conforms`"), "{md}");
    assert!(md.contains("`OpenAndDebit`"), "{md}");
    assert!(md.contains("`Approve`"), "{md}");
    assert!(md.contains("hidden"), "{md}");
    assert!(md.contains("stutter"), "{md}");
}

#[test]
fn dual_track_mismatch_includes_nearest_enabled_and_step_link() {
    let dir = tempfile::tempdir().unwrap();
    let formal_spec = wallet_formal_spec(BTreeMap::new());
    let defaults = wallet_defaults();
    let roots = vec![formal_fixtures_dir()];

    // Step 2 observes illegal available=99 on OpenAndDebit(t1) -> Mismatch with nearest & enabled
    let observations = vec![
        ProjectedObservation {
            action: None,
            params: None,
            burst: Vec::new(),
            state: BTreeMap::from([
                ("available".into(), json!(5)),
                ("status".into(), json!({"t1": "NONE", "...": 0})),
            ]),
            step_index: Some(0),
            step_name: Some("initial".into()),
            actors: Vec::new(),
            read: None,
        },
        ProjectedObservation {
            action: Some("OpenAndDebit".into()),
            params: Some(json!(["t1"])),
            burst: Vec::new(),
            state: BTreeMap::from([
                ("available".into(), json!(99)),
                ("status".into(), json!({"t1": "PROCESSING", "...": 0})),
            ]),
            step_index: Some(2),
            step_name: Some("Debit wallet".into()),
            actors: Vec::new(),
            read: None,
        },
    ];

    let report = check_formal_trace(&formal_spec, &defaults, &roots, &observations)
        .expect("formal check should return mismatch report");
    assert_eq!(report.status, FormalStatus::Mismatch);
    let diag = report.diagnostics.as_ref().expect("mismatch diagnostics");
    assert!(!diag.nearest.is_empty(), "expected nearest diffs");
    assert!(!diag.enabled.is_empty(), "expected enabled actions");
    assert_eq!(diag.step_index, Some(2));

    write_steps(
        dir.path(),
        "before-1",
        &[
            http_step(1, "Setup wallet", "setup", "match", 200, json!({})),
            http_step(
                2,
                "Debit wallet",
                "proof",
                "match",
                200,
                json!({"available": 99}),
            ),
        ],
    );
    write_formal_report(&dir.path().join("before-1/formal.json"), &report, &[]).unwrap();

    let idx = sample_index(
        ReplayCommand::Pair,
        "Valid",
        vec![sample_exec(
            "before 1",
            "before",
            "Fail",
            Some("before-1/steps.jsonl"),
            Some("before-1/formal.json"),
        )],
    );

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    let html = std::fs::read_to_string(&outputs.html_path).unwrap();
    let data = extract_embedded_json(&html);

    let roundtrip: FormalReport =
        serde_json::from_value(data["executions"][0]["formal"].clone()).unwrap();
    assert_eq!(roundtrip, report.redacted(&[]));

    let track: FormalTrack =
        serde_json::from_value(data["executions"][0]["formal_track"].clone()).unwrap();
    let failure_entry = track
        .entries
        .iter()
        .find(|e| e.kind == FormalEntryKind::Failure && e.is_failure)
        .expect("synthetic failure entry on mismatch");
    assert_eq!(failure_entry.step_index, Some(2));
    assert_eq!(failure_entry.linked_step_index, Some(2));
    assert!(track.step_links.contains_key(&2));

    let md = std::fs::read_to_string(&outputs.markdown_path).unwrap();
    assert!(md.contains("`mismatch`"), "{md}");
    assert!(
        md.contains("Failure point: observation #2 · step 2 (Debit wallet)"),
        "{md}"
    );
    assert!(md.contains("Nearest transitions:"), "{md}");
    assert!(md.contains("`available`"), "{md}");
    assert!(md.contains("Enabled actions:"), "{md}");
}

#[test]
fn dual_track_invariant_violation_links_counterexample_behavior() {
    let dir = tempfile::tempdir().unwrap();
    let constants = BTreeMap::from([
        ("InitialBalance".into(), json!(1)),
        ("Amount".into(), json!(1)),
        ("Fee".into(), json!(1)),
        ("AllowOverdraft".into(), json!(true)),
    ]);
    let formal_spec = wallet_formal_spec(constants);
    let defaults = wallet_defaults();
    let roots = vec![formal_fixtures_dir()];

    // OpenAndDebit(t1) takes available from 1 to -1 -> violates AvailableNeverNegative!
    let observations = vec![
        ProjectedObservation {
            action: None,
            params: None,
            burst: Vec::new(),
            state: BTreeMap::from([
                ("available".into(), json!(1)),
                ("status".into(), json!({"t1": "NONE", "...": 0})),
            ]),
            step_index: Some(0),
            step_name: Some("initial".into()),
            actors: Vec::new(),
            read: None,
        },
        ProjectedObservation {
            action: Some("OpenAndDebit".into()),
            params: Some(json!(["t1"])),
            burst: Vec::new(),
            state: BTreeMap::from([
                ("available".into(), json!(-1)),
                ("status".into(), json!({"t1": "PROCESSING", "...": 0})),
            ]),
            step_index: Some(1),
            step_name: Some("Overdraft transfer".into()),
            actors: Vec::new(),
            read: None,
        },
    ];

    let report = check_formal_trace(&formal_spec, &defaults, &roots, &observations)
        .expect("formal check should return invariant report");
    assert_eq!(report.status, FormalStatus::Invariant);
    let diag = report.diagnostics.as_ref().expect("invariant diagnostics");
    assert_eq!(
        diag.invariant_name.as_deref(),
        Some("AvailableNeverNegative")
    );

    write_steps(
        dir.path(),
        "mutant-1",
        &[http_step(
            1,
            "Overdraft transfer",
            "proof",
            "match",
            200,
            json!({"available": -1}),
        )],
    );
    write_formal_report(&dir.path().join("mutant-1/formal.json"), &report, &[]).unwrap();

    let idx = sample_index(
        ReplayCommand::Mutant,
        "Kills",
        vec![sample_exec(
            "mutant 1",
            "mutant",
            "Fail",
            Some("mutant-1/steps.jsonl"),
            Some("mutant-1/formal.json"),
        )],
    );

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    let html = std::fs::read_to_string(&outputs.html_path).unwrap();
    let data = extract_embedded_json(&html);

    let roundtrip: FormalReport =
        serde_json::from_value(data["executions"][0]["formal"].clone()).unwrap();
    assert_eq!(roundtrip, report.redacted(&[]));

    let track: FormalTrack =
        serde_json::from_value(data["executions"][0]["formal_track"].clone()).unwrap();
    let failing = track
        .entries
        .iter()
        .find(|e| e.is_failure)
        .expect("failing behavior entry");
    assert_eq!(failing.step_index, Some(1));
    assert_eq!(failing.state.get("available"), Some(&json!(-1)));
    assert!(track.step_links.contains_key(&1));

    let md = std::fs::read_to_string(&outputs.markdown_path).unwrap();
    assert!(md.contains("`invariant`"), "{md}");
    assert!(
        md.contains("Violated invariant: `AvailableNeverNegative`"),
        "{md}"
    );
    assert!(md.contains("step 1 (Overdraft transfer)"), "{md}");
}

#[test]
fn dual_track_pair_compares_before_mismatch_against_after_conforms() {
    let dir = tempfile::tempdir().unwrap();
    let formal_spec = wallet_formal_spec(BTreeMap::new());
    let defaults = wallet_defaults();
    let roots = vec![formal_fixtures_dir()];

    let init_obs = ProjectedObservation {
        action: None,
        params: None,
        burst: Vec::new(),
        state: BTreeMap::from([
            ("available".into(), json!(5)),
            ("status".into(), json!({"t1": "NONE", "...": 0})),
            ("debits".into(), json!({"t1": 0, "...": 0})),
        ]),
        step_index: Some(0),
        step_name: Some("initial".into()),
        actors: Vec::new(),
        read: None,
    };

    let before_report = check_formal_trace(
        &formal_spec,
        &defaults,
        &roots,
        &[
            init_obs.clone(),
            ProjectedObservation {
                action: Some("OpenAndDebit".into()),
                params: Some(json!(["t1"])),
                burst: Vec::new(),
                state: BTreeMap::from([
                    ("available".into(), json!(5)), // forgot to debit!
                    ("status".into(), json!({"t1": "PROCESSING", "...": 0})),
                    ("debits".into(), json!({"t1": 1, "...": 0})),
                ]),
                step_index: Some(1),
                step_name: Some("Debit wallet".into()),
                actors: Vec::new(),
                read: None,
            },
        ],
    )
    .unwrap();
    assert_eq!(before_report.status, FormalStatus::Mismatch);

    let after_report = check_formal_trace(
        &formal_spec,
        &defaults,
        &roots,
        &[
            init_obs,
            ProjectedObservation {
                action: Some("OpenAndDebit".into()),
                params: Some(json!(["t1"])),
                burst: Vec::new(),
                state: BTreeMap::from([
                    ("available".into(), json!(3)),
                    ("status".into(), json!({"t1": "PROCESSING", "...": 0})),
                    ("debits".into(), json!({"t1": 1, "...": 0})),
                ]),
                step_index: Some(1),
                step_name: Some("Debit wallet".into()),
                actors: Vec::new(),
                read: None,
            },
        ],
    )
    .unwrap();
    assert_eq!(after_report.status, FormalStatus::Conforms);

    write_steps(
        dir.path(),
        "before-1",
        &[http_step(
            1,
            "Debit wallet",
            "proof",
            "match",
            200,
            json!({"available": 5}),
        )],
    );
    write_steps(
        dir.path(),
        "after-1",
        &[http_step(
            1,
            "Debit wallet",
            "proof",
            "match",
            200,
            json!({"available": 3}),
        )],
    );
    write_formal_report(
        &dir.path().join("before-1/formal.json"),
        &before_report,
        &[],
    )
    .unwrap();
    write_formal_report(&dir.path().join("after-1/formal.json"), &after_report, &[]).unwrap();

    let idx = sample_index(
        ReplayCommand::Pair,
        "Valid",
        vec![
            sample_exec(
                "before 1",
                "before",
                "Fail",
                Some("before-1/steps.jsonl"),
                Some("before-1/formal.json"),
            ),
            sample_exec(
                "after 1",
                "after",
                "Pass",
                Some("after-1/steps.jsonl"),
                Some("after-1/formal.json"),
            ),
        ],
    );

    let outputs = write_replay_files(dir.path(), &idx).unwrap();
    let html = std::fs::read_to_string(&outputs.html_path).unwrap();
    let data = extract_embedded_json(&html);

    let before_rt: FormalReport =
        serde_json::from_value(data["executions"][0]["formal"].clone()).unwrap();
    let after_rt: FormalReport =
        serde_json::from_value(data["executions"][1]["formal"].clone()).unwrap();
    assert_eq!(before_rt.status, FormalStatus::Mismatch);
    assert_eq!(after_rt.status, FormalStatus::Conforms);

    let md = std::fs::read_to_string(&outputs.markdown_path).unwrap();
    let before_sec = md
        .find("### Formal Trace (TLA+) — before 1")
        .expect("before formal section");
    let after_sec = md
        .find("### Formal Trace (TLA+) — after 1")
        .expect("after formal section");
    assert!(
        before_sec < after_sec,
        "non-conforming formal trace should be prioritized ahead of conforming trace:\n{md}"
    );
}
