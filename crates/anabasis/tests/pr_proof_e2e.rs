use std::collections::BTreeMap;
use std::path::Path;

use anabasis::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use anabasis::formal::{
    CoveredAction, ModelCoverageReport, UncoveredAction, WitnessBudget, WitnessStatus, WitnessStep,
};
use anabasis::mutant::MutantVerdict;
use anabasis::mutant_suite::{
    CleanStatus, MutantClassification, MutantSuiteOutput, MutantSuiteScores, MutantSuiteVerdict,
};
use anabasis::pair::PairVerdict;
use anabasis::pr_proof::{
    AuditRule, EvidenceKind, LayerStatus, MAX_PR_PROOF_MARKDOWN_CHARS, PrProofOptions,
    PrProofStatus, build_pr_proof, verify_pr_proof,
};
use anabasis::suite::{FormalModelCoverage, SuiteItem, SuiteOutput, SuiteStatus};
use serde_json::{Value, json};

fn write_json(path: &Path, val: &Value) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(
        path,
        format!("{}\n", serde_json::to_string_pretty(val).unwrap()),
    )
    .unwrap();
}

fn make_model_coverage(
    spec: &str,
    total_actions: usize,
    covered: &[&str],
    uncovered: &[(&str, &[&str])],
) -> FormalModelCoverage {
    let pct = if total_actions == 0 {
        100.0
    } else {
        (covered.len() as f64 / total_actions as f64) * 100.0
    };
    FormalModelCoverage {
        spec: spec.to_string(),
        risk: None,
        priority: false,
        report: ModelCoverageReport {
            spec_path: format!("models/{spec}"),
            cfg_path: None,
            total_actions,
            covered_actions: covered
                .iter()
                .map(|a| CoveredAction {
                    action: (*a).to_string(),
                    executions: 2,
                    spec_ids: vec!["transfer-flow".to_string()],
                })
                .collect(),
            inferred_actions: Vec::new(),
            simulated_actions: Vec::new(),
            uncovered_actions: uncovered
                .iter()
                .map(|(action, steps)| {
                    let mut witness_steps = vec![WitnessStep {
                        action: None,
                        action_label: None,
                        state: BTreeMap::new(),
                    }];
                    for s in *steps {
                        witness_steps.push(WitnessStep {
                            action: Some((*s).to_string()),
                            action_label: Some((*s).to_string()),
                            state: BTreeMap::new(),
                        });
                    }
                    UncoveredAction {
                        action: (*action).to_string(),
                        status: WitnessStatus::Found,
                        unreachable_within_budget: false,
                        witness: Some(witness_steps),
                        states_explored: 12,
                    }
                })
                .collect(),
            coverage_pct: pct,
            budget: WitnessBudget::default(),
            states_explored: 12,
        },
    }
}

fn make_suite_output(
    dir: &Path,
    sha: &str,
    statuses: &[(&str, SuiteStatus, Option<&str>)],
    formal_coverage: Vec<FormalModelCoverage>,
) -> SuiteOutput {
    let items: Vec<SuiteItem> = statuses
        .iter()
        .map(|(id, status, replay)| {
            serde_json::from_value(json!({
                "id": id,
                "title": format!("Spec {id}"),
                "tags": [],
                "file": dir.join(format!("{id}.yaml")),
                "status": status,
                "summary": format!("summary for {id}"),
                "replay": replay,
                "forged_ip": false,
                "attempts": 1,
                "duration_ms": 150,
            }))
            .unwrap()
        })
        .collect();
    let count = |s: SuiteStatus| items.iter().filter(|i| i.status == s).count();
    SuiteOutput {
        sha: Some(sha.to_string()),
        dir: dir.to_path_buf(),
        out_dir: dir.to_path_buf(),
        parallel: 2,
        budget_min: None,
        duration_ms: 420,
        total: items.len(),
        out_of: None,
        passed: count(SuiteStatus::Pass),
        failed: count(SuiteStatus::Fail),
        flaky: count(SuiteStatus::Flaky),
        inconclusive: count(SuiteStatus::Inconclusive),
        not_run: count(SuiteStatus::NotRun),
        causes: Default::default(),
        phase_totals: Default::default(),
        skipped_subdirs: vec![],
        forged_ip_specs: vec![],
        items,
        formal_coverage,
        uncovered_by_risk: vec![],
        formal_coverage_warnings: vec![],
    }
}

fn make_mutant_suite_output(
    dir: &Path,
    spec_id: &str,
    classifications: &[MutantClassification],
    verdict: MutantSuiteVerdict,
    min_score: Option<f64>,
    min_formal_score: Option<f64>,
) -> MutantSuiteOutput {
    let scores = MutantSuiteScores::from_classifications(classifications);
    MutantSuiteOutput {
        spec_id: spec_id.to_string(),
        spec_ids: vec![spec_id.to_string()],
        out_of: None,
        title: format!("Mutation suite for {spec_id}"),
        spec_path: dir.join(format!("{spec_id}.yaml")),
        mutants_dir: dir.join("mutants"),
        out_dir: dir.to_path_buf(),
        sha: "deadbeef1234567890abcdef".to_string(),
        has_formal: true,
        clean_status: CleanStatus::Pass,
        clean_reason: None,
        verdict,
        gate_failures: vec![],
        min_score,
        min_formal_score,
        budget_min: None,
        scores,
        duration_ms: 900,
        clean_runs: vec![],
        mutants: vec![],
        json_path: dir.join("mutant_suite.json"),
        markdown_path: dir.join("mutant_suite.md"),
    }
}

#[test]
fn full_pr_proof_bundle_with_tla_delta_pair_mutant_suite_explore_and_regression_gate() {
    let tmp = tempfile::tempdir().unwrap();
    let base_dir = tmp.path().join("baseline");
    let suite_dir = tmp.path().join("suite");
    let pair_dir = tmp.path().join("pair");
    let mutant_dir = tmp.path().join("mutant");
    let ms_dir = tmp.path().join("mutant-suite");
    let explore_dir = tmp.path().join("explore");
    let out_dir = tmp.path().join("out");

    // Baseline suite: Transfer.tla 3/21 (14.3%)
    let baseline = make_suite_output(
        &base_dir,
        "1111111111111111111111111111111111111111",
        &[("transfer-basic", SuiteStatus::Pass, None)],
        vec![make_model_coverage(
            "Transfer.tla",
            21,
            &["InitDebit", "Reserve", "FailDebit"],
            &[("Approve", &["InitDebit", "Approve"])],
        )],
    );
    let baseline_json = base_dir.join("baseline_suite.json");
    write_json(&baseline_json, &serde_json::to_value(&baseline).unwrap());

    // Current suite: Transfer.tla 8/21 (38.1%) (+23.8 pp)
    let suite = make_suite_output(
        &suite_dir,
        "abcdef1234567890abcdef1234567890abcdef12",
        &[
            ("transfer-basic", SuiteStatus::Pass, None),
            ("transfer-settle", SuiteStatus::Pass, None),
        ],
        vec![make_model_coverage(
            "Transfer.tla",
            21,
            &[
                "InitDebit",
                "Reserve",
                "FailDebit",
                "Approve",
                "Settle",
                "Refund",
                "Timeout",
                "Compensate",
            ],
            &[("Cancel", &["InitDebit", "Cancel"])],
        )],
    );
    let suite_json = suite_dir.join("suite.json");
    write_json(&suite_json, &serde_json::to_value(&suite).unwrap());

    // Pair evidence (Valid) with safe replay.html + replay.md
    std::fs::create_dir_all(&pair_dir).unwrap();
    let pair_replay_html = pair_dir.join("replay.html");
    let pair_replay_md = pair_dir.join("replay.md");
    std::fs::write(&pair_replay_html, "<!doctype html><title>Replay</title>").unwrap();
    std::fs::write(&pair_replay_md, "# Replay summary\n").unwrap();
    let pair_json = pair_dir.join("pair.json");
    write_json(
        &pair_json,
        &json!({
            "spec_id": "transfer-race-fix",
            "title": "Prevent double debit during concurrent transfer",
            "source": "PR #245",
            "before_sha": "1111111111111111111111111111111111111111",
            "after_sha": "abcdef1234567890abcdef1234567890abcdef12",
            "verdict": "Valid",
            "forged_ip": false,
            "runs": [],
            "reserve_ms": 10,
            "total_ms": 200,
            "evidence_dir": pair_dir,
            "card_path": pair_dir.join("card.md"),
            "replay": pair_replay_html,
        }),
    );

    // Single mutant evidence (Kills)
    let mutant_json = mutant_dir.join("mutant.json");
    write_json(
        &mutant_json,
        &json!({
            "spec_id": "transfer-race-fix",
            "title": "Single mutant",
            "sha": "abcdef1234567890abcdef1234567890abcdef12",
            "mutant": { "hash": "cafebabe1234" },
            "verdict": "Kills"
        }),
    );

    // Mutant suite (Formal Mutation Score: 100% combined, 75% formal, 75% concrete)
    let ms = make_mutant_suite_output(
        &ms_dir,
        "transfer-race-fix",
        &[
            MutantClassification::KilledByBoth,
            MutantClassification::KilledByBoth,
            MutantClassification::KilledByFormalOnly,
            MutantClassification::KilledByConcreteOnly,
        ],
        MutantSuiteVerdict::Pass,
        Some(90.0),
        Some(70.0),
    );
    let ms_json = ms_dir.join("mutant_suite.json");
    write_json(&ms_json, &serde_json::to_value(&ms).unwrap());

    // Explore summary (clean, 0 bugs)
    let explore_json = explore_dir.join("explore.json");
    write_json(
        &explore_json,
        &json!({
            "spec": "Transfer.tla",
            "iterations": 250,
            "unique_states": 142,
            "coverage_pct": 85.7,
            "bugs_found": 0,
            "shrunk_repros": []
        }),
    );

    let bundle = build_pr_proof(&PrProofOptions {
        suite: Some(suite_json.clone()),
        baseline_suite: Some(baseline_json.clone()),
        pairs: vec![pair_json],
        mutants: vec![mutant_json],
        mutant_suites: vec![ms_json],
        explore: Some(explore_json),
        sha: Some("abcdef1234567890abcdef1234567890abcdef12".to_string()),
        title: Some("Fix concurrent transfer double debit".to_string()),
        out_dir: out_dir.clone(),
        no_formal_regression: true,
    })
    .unwrap();

    assert_eq!(bundle.overall_status, PrProofStatus::Verified);
    assert_eq!(bundle.exit_code(), EXIT_OK);
    assert!(bundle.redaction_audit.clean);
    assert!(bundle.failure_reasons.is_empty());

    // Check exact TLA+ formal coverage delta: 3/21 (14.3%) -> 8/21 (38.1%) (+23.8 pp)
    let fc = bundle.formal_coverage.as_ref().unwrap();
    assert!(fc.has_baseline);
    assert!(!fc.any_regression);
    assert_eq!(fc.status, LayerStatus::Pass);
    assert_eq!(fc.models.len(), 1);
    let m = &fc.models[0];
    assert_eq!(m.spec, "Transfer.tla");
    assert_eq!(m.baseline_covered, Some(3));
    assert_eq!(m.baseline_total, Some(21));
    assert_eq!(m.baseline_pct, Some(14.3));
    assert_eq!(m.current_covered, 8);
    assert_eq!(m.current_total, 21);
    assert_eq!(m.current_pct, 38.1);
    assert_eq!(m.delta_pp, Some(23.8));
    assert_eq!(
        m.newly_covered_actions,
        vec!["Approve", "Compensate", "Refund", "Settle", "Timeout"]
    );
    assert!(m.lost_actions.is_empty());
    assert!(!m.regressed);

    // Check Formal Mutation Score exposure
    assert_eq!(bundle.mutant_suites.len(), 1);
    assert_eq!(bundle.mutant_suites[0].scores.combined_score_pct, 100.0);
    assert_eq!(bundle.mutant_suites[0].scores.formal_score_pct, 75.0);
    assert_eq!(bundle.mutant_suites[0].scores.concrete_score_pct, 75.0);

    // Check manifest includes all inputs + pair replay.html & replay.md
    assert!(
        bundle
            .manifest
            .iter()
            .any(|d| d.kind == EvidenceKind::Suite)
    );
    assert!(
        bundle
            .manifest
            .iter()
            .any(|d| d.kind == EvidenceKind::BaselineSuite)
    );
    assert!(bundle.manifest.iter().any(|d| d.kind == EvidenceKind::Pair));
    assert!(
        bundle
            .manifest
            .iter()
            .any(|d| d.kind == EvidenceKind::Mutant)
    );
    assert!(
        bundle
            .manifest
            .iter()
            .any(|d| d.kind == EvidenceKind::MutantSuite)
    );
    assert!(
        bundle
            .manifest
            .iter()
            .any(|d| d.kind == EvidenceKind::Explore)
    );
    assert!(
        bundle
            .manifest
            .iter()
            .any(|d| d.kind == EvidenceKind::ReplayHtml)
    );
    assert!(
        bundle
            .manifest
            .iter()
            .any(|d| d.kind == EvidenceKind::ReplayMd)
    );

    // Check rendered Markdown contains badge, delta, mutation score, and replay links
    let md = std::fs::read_to_string(&bundle.markdown_path).unwrap();
    assert!(md.contains("VERIFIED"), "{md}");
    assert!(md.contains("`CLEAN`"), "{md}");
    assert!(md.contains("3/21 (14.3%) → 8/21 (38.1%)"), "{md}");
    assert!(md.contains("+23.8 pp"), "{md}");
    assert!(md.contains("Formal **75.00%**"), "{md}");
    assert!(md.contains("Init → InitDebit → Cancel"), "{md}");
    assert!(md.contains("../pair/replay.html"), "{md}");
    assert!(md.chars().count() <= MAX_PR_PROOF_MARKDOWN_CHARS);

    // Verify the intact bundle passes `verify_pr_proof`
    let verification = verify_pr_proof(&bundle.json_path).unwrap();
    assert!(verification.valid, "{:?}", verification.errors);
    assert!(verification.bundle_hash_valid);
    assert!(verification.manifest_valid);
    assert!(verification.audit_clean);
    assert_eq!(verification.exit_code(), EXIT_OK);

    // Also verify passing the directory directly works
    let dir_verify = verify_pr_proof(&out_dir).unwrap();
    assert!(dir_verify.valid);

    // Now swap baseline and current to test formal regression blocked by `--no-formal-regression`
    let reg_out = tmp.path().join("out-regressed");
    let regressed_bundle = build_pr_proof(&PrProofOptions {
        suite: Some(baseline_json.clone()),
        baseline_suite: Some(suite_json.clone()),
        out_dir: reg_out,
        sha: Some("1111111111111111111111111111111111111111".to_string()),
        no_formal_regression: true,
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(regressed_bundle.overall_status, PrProofStatus::Failed);
    assert_eq!(regressed_bundle.exit_code(), EXIT_FAIL);
    let reg_fc = regressed_bundle.formal_coverage.as_ref().unwrap();
    assert!(reg_fc.any_regression);
    assert_eq!(reg_fc.status, LayerStatus::Fail);
    assert_eq!(reg_fc.models[0].delta_pp, Some(-23.8));
    assert_eq!(
        reg_fc.models[0].lost_actions,
        vec!["Approve", "Compensate", "Refund", "Settle", "Timeout"]
    );

    // Without `--no-formal-regression`, the same drop is reported without failing the gate
    let advisory_out = tmp.path().join("out-advisory");
    let advisory_bundle = build_pr_proof(&PrProofOptions {
        suite: Some(baseline_json),
        baseline_suite: Some(suite_json),
        out_dir: advisory_out,
        sha: Some("1111111111111111111111111111111111111111".to_string()),
        no_formal_regression: false,
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(advisory_bundle.overall_status, PrProofStatus::Verified);
    assert!(
        advisory_bundle
            .formal_coverage
            .as_ref()
            .unwrap()
            .any_regression
    );
}

#[test]
fn verify_pr_proof_detects_tampering_in_bundle_json_and_manifest_files() {
    let tmp = tempfile::tempdir().unwrap();
    let suite_dir = tmp.path().join("suite");
    let ms_dir = tmp.path().join("ms");
    let out_dir = tmp.path().join("out");

    let suite = make_suite_output(
        &suite_dir,
        "aaaa1111",
        &[("spec-a", SuiteStatus::Pass, None)],
        vec![],
    );
    let suite_json = suite_dir.join("suite.json");
    write_json(&suite_json, &serde_json::to_value(&suite).unwrap());

    // Mutant suite with 1 survived mutant (no threshold => Fail)
    let ms = make_mutant_suite_output(
        &ms_dir,
        "spec-a",
        &[
            MutantClassification::KilledByBoth,
            MutantClassification::Survived,
        ],
        MutantSuiteVerdict::Fail,
        None,
        None,
    );
    let ms_json = ms_dir.join("mutant_suite.json");
    write_json(&ms_json, &serde_json::to_value(&ms).unwrap());

    let bundle = build_pr_proof(&PrProofOptions {
        suite: Some(suite_json.clone()),
        mutant_suites: vec![ms_json],
        sha: Some("aaaa1111".to_string()),
        out_dir: out_dir.clone(),
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(bundle.overall_status, PrProofStatus::Failed);

    // Intact bundle verifies cleanly (hashes match + audit clean)
    let ok_verify = verify_pr_proof(&bundle.json_path).unwrap();
    assert!(ok_verify.valid, "{:?}", ok_verify.errors);
    assert!(ok_verify.bundle_hash_valid);
    assert!(ok_verify.manifest_valid);

    // Case A: Tamper 1 byte in `pr-proof.json` (`"survived": 1` -> `"survived": 0`)
    let original_bundle_text = std::fs::read_to_string(&bundle.json_path).unwrap();
    assert!(original_bundle_text.contains("\"survived\": 1"));
    let tampered_bundle_text =
        original_bundle_text.replacen("\"survived\": 1", "\"survived\": 0", 1);
    std::fs::write(&bundle.json_path, &tampered_bundle_text).unwrap();

    let tampered_json_res = verify_pr_proof(&bundle.json_path).unwrap();
    assert!(!tampered_json_res.valid);
    assert!(!tampered_json_res.bundle_hash_valid);
    assert_eq!(tampered_json_res.exit_code(), EXIT_FAIL);
    assert!(
        tampered_json_res
            .errors
            .iter()
            .any(|e| e.contains("bundle_sha256 mismatch")),
        "{:?}",
        tampered_json_res.errors
    );

    // Restore `pr-proof.json` and confirm it verifies again
    std::fs::write(&bundle.json_path, &original_bundle_text).unwrap();
    assert!(verify_pr_proof(&bundle.json_path).unwrap().valid);

    // Case B: Tamper 1 byte in a manifest file (`suite.json`)
    let mut suite_bytes = std::fs::read(&suite_json).unwrap();
    suite_bytes.push(b' ');
    std::fs::write(&suite_json, &suite_bytes).unwrap();

    let tampered_manifest_res = verify_pr_proof(&bundle.json_path).unwrap();
    assert!(!tampered_manifest_res.valid);
    assert!(tampered_manifest_res.bundle_hash_valid);
    assert!(!tampered_manifest_res.manifest_valid);
    assert_eq!(tampered_manifest_res.exit_code(), EXIT_FAIL);
    assert!(
        tampered_manifest_res
            .errors
            .iter()
            .any(|e| e.contains("file changed since the bundle was built")),
        "{:?}",
        tampered_manifest_res.errors
    );
}

#[test]
fn redaction_audit_flags_unredacted_jwt_pem_and_bearer_and_fails_bundle() {
    let tmp = tempfile::tempdir().unwrap();
    let pair_dir = tmp.path().join("pair");
    let out_dir = tmp.path().join("out");

    let raw_jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";
    let pem_header = "-----BEGIN RSA PRIVATE KEY-----";
    let bearer_secret = "sk_live_unredacted_987654321";

    let pair_json = pair_dir.join("pair.json");
    write_json(
        &pair_json,
        &json!({
            "spec_id": "leaked-spec",
            "title": format!("Leak test {raw_jwt}"),
            "before_sha": "11111111",
            "after_sha": "22222222",
            "verdict": "Valid",
            "notes": [
                pem_header,
                format!("Authorization: Bearer {bearer_secret}")
            ]
        }),
    );

    let bundle = build_pr_proof(&PrProofOptions {
        pairs: vec![pair_json],
        sha: Some("22222222".to_string()),
        out_dir,
        ..PrProofOptions::default()
    })
    .unwrap();

    assert_eq!(bundle.overall_status, PrProofStatus::FailedAudit);
    assert_eq!(bundle.overall_status.as_str(), "failed_audit");
    assert_eq!(bundle.exit_code(), EXIT_FAIL);
    assert!(!bundle.redaction_audit.clean);
    assert_eq!(bundle.redaction_audit.findings_count, 3);
    assert!(
        bundle
            .redaction_audit
            .findings
            .iter()
            .any(|f| f.rule == AuditRule::UnredactedJwt)
    );
    assert!(
        bundle
            .redaction_audit
            .findings
            .iter()
            .any(|f| f.rule == AuditRule::PemPrivateKey)
    );
    assert!(
        bundle
            .redaction_audit
            .findings
            .iter()
            .any(|f| f.rule == AuditRule::AuthorizationBearer)
    );

    // Raw secret material must NEVER leak into `pr-proof.json` or `pr-proof.md`
    let proof_json_text = std::fs::read_to_string(&bundle.json_path).unwrap();
    let proof_md_text = std::fs::read_to_string(&bundle.markdown_path).unwrap();
    assert!(proof_json_text.contains("\"overall_status\": \"failed_audit\""));
    assert!(!proof_json_text.contains(raw_jwt), "{proof_json_text}");
    assert!(
        !proof_json_text.contains(bearer_secret),
        "{proof_json_text}"
    );
    assert!(!proof_md_text.contains(raw_jwt), "{proof_md_text}");
    assert!(!proof_md_text.contains(bearer_secret), "{proof_md_text}");
    assert!(proof_md_text.contains("FAILED (AUDIT)"), "{proof_md_text}");

    // `verify_pr_proof` must fail verification on an audit-failed bundle
    let verification = verify_pr_proof(&bundle.json_path).unwrap();
    assert!(!verification.valid);
    assert!(!verification.audit_clean);
    assert_eq!(verification.overall_status, PrProofStatus::FailedAudit);
    assert_eq!(verification.exit_code(), EXIT_FAIL);

    // Also verify a raw JWT leaked inside a referenced `replay.html` fails redaction audit
    let replay_leak_dir = tmp.path().join("replay-leak");
    std::fs::create_dir_all(&replay_leak_dir).unwrap();
    let leaked_replay = replay_leak_dir.join("replay.html");
    std::fs::write(
        &leaked_replay,
        format!("<html><body>{raw_jwt}</body></html>"),
    )
    .unwrap();
    let clean_pair_json = replay_leak_dir.join("pair.json");
    write_json(
        &clean_pair_json,
        &json!({
            "spec_id": "clean-pair-dirty-replay",
            "verdict": "Valid",
            "replay": "replay.html"
        }),
    );
    let replay_leak_bundle = build_pr_proof(&PrProofOptions {
        pairs: vec![clean_pair_json],
        sha: Some("22222222".to_string()),
        out_dir: tmp.path().join("out-replay-leak"),
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(
        replay_leak_bundle.overall_status,
        PrProofStatus::FailedAudit
    );
    assert!(!replay_leak_bundle.redaction_audit.clean);
    assert_eq!(replay_leak_bundle.redaction_audit.findings_count, 1);
    assert!(
        !verify_pr_proof(&replay_leak_bundle.json_path)
            .unwrap()
            .valid
    );
}

#[test]
fn markdown_sanitizes_hostile_payloads_and_enforces_60k_ceiling() {
    let tmp = tempfile::tempdir().unwrap();
    let suite_dir = tmp.path().join("suite");
    let out_dir = tmp.path().join("out");

    let hostile_title = "@mention #123 </script><img src=x onerror=1> | evil | ```sh\nrm -rf /\n``` https://evil.test";

    // Build a huge suite with hundreds of specs and giant model coverage to exceed 60k chars
    let mut statuses = Vec::new();
    let mut ids = Vec::new();
    for i in 0..400 {
        ids.push(format!("spec-{i:03}-@mention-#123-|pipe|"));
    }
    for id in &ids {
        statuses.push((id.as_str(), SuiteStatus::Pass, None));
    }

    let mut cov_models = Vec::new();
    for i in 0..120 {
        let model_name = format!("Model{i:03}_@mention_#123_</script>_pipe|.tla");
        let long_action = format!("Action_{i}_{}", "X".repeat(300));
        let uncovered_action = format!("Gap_{i}_{}", "Y".repeat(300));
        cov_models.push(FormalModelCoverage {
            spec: model_name.clone(),
            risk: None,
            priority: false,
            report: ModelCoverageReport {
                spec_path: format!("tla/{model_name}"),
                cfg_path: None,
                total_actions: 2,
                covered_actions: vec![CoveredAction {
                    action: long_action,
                    executions: 1,
                    spec_ids: vec!["s1".to_string()],
                }],
                inferred_actions: Vec::new(),
                simulated_actions: Vec::new(),
                uncovered_actions: vec![UncoveredAction {
                    action: uncovered_action.clone(),
                    status: WitnessStatus::Found,
                    unreachable_within_budget: false,
                    witness: Some(vec![
                        WitnessStep {
                            action: None,
                            action_label: None,
                            state: BTreeMap::new(),
                        },
                        WitnessStep {
                            action: Some(uncovered_action),
                            action_label: Some("Step_@mention_#123_</script>|```".to_string()),
                            state: BTreeMap::new(),
                        },
                    ]),
                    states_explored: 10,
                }],
                coverage_pct: 50.0,
                budget: WitnessBudget::default(),
                states_explored: 10,
            },
        });
    }

    let suite = make_suite_output(&suite_dir, "cafebabe", &statuses, cov_models);
    let suite_json = suite_dir.join("suite.json");
    write_json(&suite_json, &serde_json::to_value(&suite).unwrap());

    let bundle = build_pr_proof(&PrProofOptions {
        suite: Some(suite_json),
        sha: Some("cafebabe".to_string()),
        title: Some(format!("{hostile_title} {}", "Z".repeat(50_000))),
        out_dir,
        ..PrProofOptions::default()
    })
    .unwrap();

    let md = std::fs::read_to_string(&bundle.markdown_path).unwrap();
    assert!(
        md.chars().count() <= MAX_PR_PROOF_MARKDOWN_CHARS,
        "pr-proof.md exceeded 60,000 chars: {}",
        md.chars().count()
    );
    assert!(!md.contains("@mention"), "unneutralized @mention in md");
    assert!(!md.contains("#123"), "unneutralized #123 in md");
    assert!(!md.contains("</script>"), "unneutralized </script> in md");
    assert!(!md.contains("```"), "unneutralized code fence in md");
    assert!(!md.contains("https://evil.test"), "unneutralized URL in md");
}

#[test]
fn replay_paths_reject_traversal_disallowed_ext_and_symlinks() {
    let tmp = tempfile::tempdir().unwrap();
    let outside_file = tmp.path().join("outside.html");
    std::fs::write(&outside_file, "<html>secret</html>").unwrap();

    // 1. Relative parent traversal (`../outside.html`)
    let dir1 = tmp.path().join("case1");
    let suite1 = make_suite_output(
        &dir1,
        "1111aaaa",
        &[("bad-rel", SuiteStatus::Fail, Some("../outside.html"))],
        vec![],
    );
    let suite1_json = dir1.join("suite.json");
    write_json(&suite1_json, &serde_json::to_value(&suite1).unwrap());
    let err = build_pr_proof(&PrProofOptions {
        suite: Some(suite1_json),
        out_dir: tmp.path().join("out1"),
        ..PrProofOptions::default()
    })
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("traversal"),
        "expected traversal error, got: {err:#}"
    );

    // 2. Absolute path escaping evidence directory
    let dir2 = tmp.path().join("case2");
    let pair2_json = dir2.join("pair.json");
    write_json(
        &pair2_json,
        &json!({
            "spec_id": "bad-abs",
            "verdict": "Valid",
            "replay": outside_file
        }),
    );
    let err = build_pr_proof(&PrProofOptions {
        pairs: vec![pair2_json],
        out_dir: tmp.path().join("out2"),
        ..PrProofOptions::default()
    })
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("escapes"),
        "expected escape error, got: {err:#}"
    );

    // 3. Disallowed file extension inside evidence directory
    let dir3 = tmp.path().join("case3");
    std::fs::create_dir_all(&dir3).unwrap();
    std::fs::write(dir3.join("steps.jsonl"), "{}\n").unwrap();
    let pair3_json = dir3.join("pair.json");
    write_json(
        &pair3_json,
        &json!({
            "spec_id": "bad-ext",
            "verdict": "Valid",
            "replay": "steps.jsonl"
        }),
    );
    let err = build_pr_proof(&PrProofOptions {
        pairs: vec![pair3_json],
        out_dir: tmp.path().join("out3"),
        ..PrProofOptions::default()
    })
    .unwrap_err();
    assert!(
        format!("{err:#}").contains(".html and .md"),
        "expected extension error, got: {err:#}"
    );

    // 4. Symlink file and symlinked intermediate directory (Unix)
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let dir4 = tmp.path().join("case4");
        std::fs::create_dir_all(dir4.join("replays")).unwrap();
        symlink(&outside_file, dir4.join("replays/evil.html")).unwrap();
        let suite4 = make_suite_output(
            &dir4,
            "1111aaaa",
            &[("sym-file", SuiteStatus::Fail, Some("replays/evil.html"))],
            vec![],
        );
        let suite4_json = dir4.join("suite.json");
        write_json(&suite4_json, &serde_json::to_value(&suite4).unwrap());
        let err = build_pr_proof(&PrProofOptions {
            suite: Some(suite4_json),
            out_dir: tmp.path().join("out4"),
            ..PrProofOptions::default()
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("symlink"),
            "expected symlink error, got: {err:#}"
        );

        let dir5 = tmp.path().join("case5");
        let outside_dir = tmp.path().join("outside-dir");
        std::fs::create_dir_all(&outside_dir).unwrap();
        std::fs::write(outside_dir.join("x.html"), "<html>x</html>").unwrap();
        std::fs::create_dir_all(&dir5).unwrap();
        symlink(&outside_dir, dir5.join("replays")).unwrap();
        let suite5 = make_suite_output(
            &dir5,
            "1111aaaa",
            &[("sym-dir", SuiteStatus::Fail, Some("replays/x.html"))],
            vec![],
        );
        let suite5_json = dir5.join("suite.json");
        write_json(&suite5_json, &serde_json::to_value(&suite5).unwrap());
        let err = build_pr_proof(&PrProofOptions {
            suite: Some(suite5_json),
            out_dir: tmp.path().join("out5"),
            ..PrProofOptions::default()
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("symlink"),
            "expected symlink dir error, got: {err:#}"
        );
    }
}

#[test]
fn verdict_matrix_covers_inconclusive_explore_findings_reported_and_open_bugs() {
    let tmp = tempfile::tempdir().unwrap();

    // 1. Inconclusive when suite has NotRun items -> exit 2
    let inc_dir = tmp.path().join("inc");
    let inc_suite = make_suite_output(
        &inc_dir,
        "1234abcd",
        &[
            ("s1", SuiteStatus::Pass, None),
            ("s2", SuiteStatus::NotRun, None),
        ],
        vec![],
    );
    let inc_json = inc_dir.join("suite.json");
    write_json(&inc_json, &serde_json::to_value(&inc_suite).unwrap());
    let inc_bundle = build_pr_proof(&PrProofOptions {
        suite: Some(inc_json),
        sha: Some("1234abcd".to_string()),
        out_dir: tmp.path().join("out-inc"),
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(inc_bundle.overall_status, PrProofStatus::Inconclusive);
    assert_eq!(inc_bundle.exit_code(), EXIT_INCONCLUSIVE);

    // 2. Explore classified as FindingsReported -> Verified (exit 0)
    let exp_ok_json = tmp.path().join("exp-reported/explore.json");
    write_json(
        &exp_ok_json,
        &json!({
            "spec": "Wallet.tla",
            "iterations": 100,
            "unique_states": 55,
            "coverage_pct": 70.0,
            "bugs_found": 1,
            "status": "FindingsReported",
            "shrunk_repros": [
                {
                    "id": "wallet-repro-1",
                    "path": "repros/wallet-1.yaml",
                    "invariant": "NonNegativeBalance",
                    "steps": 4
                }
            ]
        }),
    );
    let exp_ok_bundle = build_pr_proof(&PrProofOptions {
        explore: Some(exp_ok_json),
        sha: Some("1234abcd".to_string()),
        out_dir: tmp.path().join("out-exp-ok"),
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(exp_ok_bundle.overall_status, PrProofStatus::Verified);
    assert_eq!(exp_ok_bundle.exit_code(), EXIT_OK);
    assert_eq!(
        exp_ok_bundle.explore.as_ref().unwrap().status,
        LayerStatus::FindingsReported
    );

    // 3. Explore with open bugs (not FindingsReported) -> Failed (exit 1)
    let exp_fail_json = tmp.path().join("exp-fail/explore.json");
    write_json(
        &exp_fail_json,
        &json!({
            "spec": "Wallet.tla",
            "iterations": 100,
            "unique_states": 55,
            "bugs_found": 1,
            "shrunk_repros": ["repros/wallet-1.yaml"]
        }),
    );
    let exp_fail_bundle = build_pr_proof(&PrProofOptions {
        explore: Some(exp_fail_json),
        sha: Some("1234abcd".to_string()),
        out_dir: tmp.path().join("out-exp-fail"),
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(exp_fail_bundle.overall_status, PrProofStatus::Failed);
    assert_eq!(exp_fail_bundle.exit_code(), EXIT_FAIL);

    // 3b. No bug, but a required action was never seen done -> not a pass (exit 2)
    let exp_missing_json = tmp.path().join("exp-missing/explore.json");
    write_json(
        &exp_missing_json,
        &json!({
            "spec": "Wallet.tla",
            "iterations": 20,
            "unique_states": 30,
            "bugs_found": 0,
            "shrunk_repros": [],
            "required_actions": ["Refund"],
            "missing_required": [{ "action": "Refund", "reason": "no walk that conforms got to it" }]
        }),
    );
    let exp_missing_bundle = build_pr_proof(&PrProofOptions {
        explore: Some(exp_missing_json),
        sha: Some("1234abcd".to_string()),
        out_dir: tmp.path().join("out-exp-missing"),
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(
        exp_missing_bundle.overall_status,
        PrProofStatus::Inconclusive
    );
    assert_eq!(exp_missing_bundle.exit_code(), EXIT_INCONCLUSIVE);

    // 3c. No bug, and some walks without an answer -> not a pass, unless `explore` said it is one
    for (name, status, overall) in [
        ("old", None, PrProofStatus::Inconclusive),
        ("new", Some("inconclusive"), PrProofStatus::Inconclusive),
        ("accepted", Some("pass"), PrProofStatus::Verified),
    ] {
        let path = tmp
            .path()
            .join(format!("exp-unanswered-{name}/explore.json"));
        let mut report = json!({
            "spec": "Wallet.tla",
            "iterations": 25,
            "unique_states": 30,
            "bugs_found": 0,
            "inconclusive_runs": 13,
            "shrunk_repros": []
        });
        if let Some(status) = status {
            report["status"] = json!(status);
        }
        write_json(&path, &report);
        let bundle = build_pr_proof(&PrProofOptions {
            explore: Some(path),
            sha: Some("1234abcd".to_string()),
            out_dir: tmp.path().join(format!("out-exp-unanswered-{name}")),
            ..PrProofOptions::default()
        })
        .unwrap();
        assert_eq!(bundle.overall_status, overall, "{name}");
    }

    // 4. MutantSurvives / PairInconclusive priority check: Fail beats Inconclusive
    let pair_inc = tmp.path().join("pair-inc/pair.json");
    write_json(
        &pair_inc,
        &json!({ "spec_id": "p1", "verdict": PairVerdict::Inconclusive }),
    );
    let mut_surv = tmp.path().join("mut-surv/mutant.json");
    write_json(
        &mut_surv,
        &json!({ "spec_id": "m1", "verdict": MutantVerdict::Survives }),
    );
    let mixed_bundle = build_pr_proof(&PrProofOptions {
        pairs: vec![pair_inc],
        mutants: vec![mut_surv],
        sha: Some("1234abcd".to_string()),
        out_dir: tmp.path().join("out-mixed"),
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(mixed_bundle.overall_status, PrProofStatus::Failed);
    assert_eq!(mixed_bundle.exit_code(), EXIT_FAIL);

    // 5. Mutant-suite passing configured threshold with 1 survived mutant -> Verified (exit 0)
    let ms_dir = tmp.path().join("ms-threshold");
    let ms = make_mutant_suite_output(
        &ms_dir,
        "threshold-spec",
        &[
            MutantClassification::KilledByBoth,
            MutantClassification::KilledByBoth,
            MutantClassification::KilledByFormalOnly,
            MutantClassification::Survived,
        ],
        MutantSuiteVerdict::Pass,
        Some(70.0),
        Some(70.0),
    );
    let ms_json = ms_dir.join("mutant_suite.json");
    write_json(&ms_json, &serde_json::to_value(&ms).unwrap());
    let ms_bundle = build_pr_proof(&PrProofOptions {
        mutant_suites: vec![ms_json],
        sha: Some("1234abcd".to_string()),
        out_dir: tmp.path().join("out-ms-threshold"),
        ..PrProofOptions::default()
    })
    .unwrap();
    assert_eq!(ms_bundle.overall_status, PrProofStatus::Verified);
    assert_eq!(ms_bundle.exit_code(), EXIT_OK);
}
