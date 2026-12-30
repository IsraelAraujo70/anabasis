use std::collections::BTreeMap;

use serde_json::json;

use crate::formal::{
    CoveredAction, ModelCoverageReport, UncoveredAction, WitnessBudget, WitnessStatus, WitnessStep,
};
use crate::suite::FormalModelCoverage;

use super::delta::coverage_pct;
use super::hash::{is_valid_sha256_hex, scan_bytes_for_secrets};
use super::markdown::{md_code_inner, md_prose};
use super::*;

fn make_model_cov(
    spec: &str,
    total_actions: usize,
    covered: &[&str],
    uncovered: &[&str],
) -> FormalModelCoverage {
    FormalModelCoverage {
        spec: spec.to_string(),
        risk: None,
        priority: false,
        report: ModelCoverageReport {
            spec_path: format!("tla/{spec}"),
            cfg_path: None,
            total_actions,
            covered_actions: covered
                .iter()
                .map(|a| CoveredAction {
                    action: (*a).to_string(),
                    executions: 1,
                    spec_ids: vec!["spec-1".to_string()],
                })
                .collect(),
            inferred_actions: Vec::new(),
            simulated_actions: Vec::new(),
            uncovered_actions: uncovered
                .iter()
                .map(|a| UncoveredAction {
                    action: (*a).to_string(),
                    status: WitnessStatus::Found,
                    unreachable_within_budget: false,
                    witness: Some(vec![
                        WitnessStep {
                            action: None,
                            action_label: None,
                            state: BTreeMap::new(),
                        },
                        WitnessStep {
                            action: Some((*a).to_string()),
                            action_label: Some((*a).to_string()),
                            state: BTreeMap::new(),
                        },
                    ]),
                    states_explored: 5,
                })
                .collect(),
            coverage_pct: coverage_pct(covered.len(), total_actions),
            budget: WitnessBudget::default(),
            states_explored: 5,
        },
    }
}

#[test]
fn formal_coverage_delta_calculates_exact_pp_gained_and_lost() {
    let baseline = vec![make_model_cov(
        "Transfer.tla",
        21,
        &["InitDebit", "Reserve", "FailDebit"],
        &["Approve", "Settle"],
    )];
    let current = vec![make_model_cov(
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
        &["Cancel"],
    )];

    let deltas = compute_formal_coverage_deltas(&current, Some(&baseline));
    assert_eq!(deltas.len(), 1);
    let d = &deltas[0];
    assert_eq!(d.spec, "Transfer.tla");
    assert_eq!(d.baseline_covered, Some(3));
    assert_eq!(d.baseline_total, Some(21));
    assert_eq!(d.baseline_pct, Some(14.3));
    assert_eq!(d.current_covered, 8);
    assert_eq!(d.current_total, 21);
    assert_eq!(d.current_pct, 38.1);
    assert_eq!(d.delta_pp, Some(23.8));
    assert_eq!(
        d.newly_covered_actions,
        vec!["Approve", "Compensate", "Refund", "Settle", "Timeout"]
    );
    assert!(d.lost_actions.is_empty());
    assert!(!d.regressed);
    assert_eq!(d.remaining_uncovered, 13);
    assert_eq!(d.remaining_witnesses.len(), 1);
    assert_eq!(
        d.remaining_witnesses[0].witness_path.as_deref(),
        Some("Init → Cancel")
    );
}

#[test]
fn formal_coverage_delta_detects_regression_on_lost_action_or_drop() {
    let baseline = vec![make_model_cov("Transfer.tla", 10, &["A", "B", "C"], &["D"])];
    let current = vec![make_model_cov("Transfer.tla", 10, &["A", "D"], &["B", "C"])];
    let deltas = compute_formal_coverage_deltas(&current, Some(&baseline));
    assert_eq!(deltas.len(), 1);
    assert!(deltas[0].regressed);
    assert_eq!(deltas[0].lost_actions, vec!["B", "C"]);
    assert_eq!(deltas[0].newly_covered_actions, vec!["D"]);
    assert_eq!(deltas[0].delta_pp, Some(-10.0));
}

#[test]
fn redaction_audit_detects_jwt_pem_and_bearer_but_allows_redacted_placeholders() {
    let clean_text = br#"{"authorization": "Bearer <redacted>", "jwt": "<redacted-jwt>"}"#;
    let (count, findings) = scan_bytes_for_secrets("clean.json", clean_text, 10);
    assert_eq!(count, 0);
    assert!(findings.is_empty());

    let dirty_text = concat!(
        "line1 ok\n",
        "token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U\n",
        "-----BEGIN RSA PRIVATE KEY-----\n",
        "Authorization: Bearer sk_live_secret_token_999\n",
    );
    let (count, findings) = scan_bytes_for_secrets("dirty.json", dirty_text.as_bytes(), 10);
    assert_eq!(count, 3);
    assert_eq!(findings[0].rule, AuditRule::UnredactedJwt);
    assert_eq!(findings[0].line, 2);
    assert_eq!(findings[1].rule, AuditRule::PemPrivateKey);
    assert_eq!(findings[1].line, 3);
    assert_eq!(findings[2].rule, AuditRule::AuthorizationBearer);
    assert_eq!(findings[2].line, 4);
}

#[test]
fn canonical_bundle_hash_is_key_order_independent_and_tamper_sensitive() {
    let a = json!({
        "bundle_sha256": "ignored-1",
        "z": 1,
        "a": {"k2": true, "k1": "hello"}
    });
    let b = json!({
        "a": {"k1": "hello", "k2": true},
        "z": 1,
        "bundle_sha256": "ignored-2"
    });
    let c = json!({
        "a": {"k1": "hello", "k2": false},
        "z": 1,
        "bundle_sha256": "ignored-1"
    });
    let ha = compute_bundle_sha256_from_value(&a).unwrap();
    let hb = compute_bundle_sha256_from_value(&b).unwrap();
    let hc = compute_bundle_sha256_from_value(&c).unwrap();
    assert_eq!(ha, hb);
    assert_ne!(ha, hc);
    assert!(is_valid_sha256_hex(&ha));
}

#[test]
fn markdown_sanitizers_neutralize_mentions_refs_html_pipes_and_fences() {
    let hostile = "@alice #123 </script><img src=x> | col | ```rust\nboom\n``` https://evil.test";
    let prose = md_prose(hostile, 400);
    assert!(!prose.contains("@alice"), "{prose}");
    assert!(!prose.contains("#123"), "{prose}");
    assert!(!prose.contains("</script>"), "{prose}");
    assert!(!prose.contains('|'), "{prose}");
    assert!(!prose.contains("```"), "{prose}");
    assert!(!prose.contains("https://"), "{prose}");

    let code = md_code_inner(hostile, 400);
    assert!(!code.contains("@alice"), "{code}");
    assert!(!code.contains("#123"), "{code}");
    assert!(!code.contains("</script>"), "{code}");
    assert!(!code.contains('|'), "{code}");
    assert!(!code.contains('`'), "{code}");
}

#[test]
fn validate_options_rejects_empty_sources_and_orphan_baseline() {
    let tmp = tempfile::tempdir().unwrap();
    let empty = PrProofOptions {
        out_dir: tmp.path().to_path_buf(),
        ..PrProofOptions::default()
    };
    let empty_err = format!("{:#}", build_pr_proof(&empty).unwrap_err());
    assert!(
        empty_err.contains("at least one evidence source"),
        "unexpected error for empty sources: {empty_err}"
    );

    let orphan_base = PrProofOptions {
        baseline_suite: Some(tmp.path().join("base.json")),
        pairs: vec![tmp.path().join("pair.json")],
        out_dir: tmp.path().to_path_buf(),
        ..PrProofOptions::default()
    };
    let orphan_err = format!("{:#}", build_pr_proof(&orphan_base).unwrap_err());
    assert!(
        orphan_err.contains("--baseline-suite requires --suite"),
        "unexpected error for orphan baseline: {orphan_err}"
    );
}

#[test]
fn suite_summary_counts_non_passing_specs_by_cause() {
    use crate::cause::Cause;
    use crate::suite::{SuiteItem, SuiteOutput, SuiteStatus};

    let item = |id: &str, status: SuiteStatus, cause: Option<Cause>| -> SuiteItem {
        serde_json::from_value(json!({
            "id": id, "title": id, "file": format!("{id}.yaml"),
            "status": status, "summary": "", "forged_ip": false,
            "attempts": 1, "duration_ms": 1, "cause": cause,
        }))
        .unwrap()
    };
    let items = vec![
        item("ok", SuiteStatus::Pass, None),
        item("bug", SuiteStatus::Fail, Some(Cause::Product)),
        item(
            "broker",
            SuiteStatus::Inconclusive,
            Some(Cause::Environment),
        ),
        item("late", SuiteStatus::NotRun, Some(Cause::Limit)),
    ];
    let suite: SuiteOutput = serde_json::from_value(json!({
        "dir": "specs", "out_dir": "out", "parallel": 1, "duration_ms": 10,
        "total": 4, "passed": 1, "failed": 1, "flaky": 0, "inconclusive": 1, "not_run": 1,
        "items": items,
    }))
    .unwrap();

    let summary = super::delta::summarize_suite(&suite);
    assert_eq!(
        (
            summary.causes.product,
            summary.causes.environment,
            summary.causes.spec,
            summary.causes.limit
        ),
        (1, 1, 0, 1)
    );
    assert_eq!(
        summary.causes.describe(),
        "1 product, 1 environment, 1 limit"
    );
}
