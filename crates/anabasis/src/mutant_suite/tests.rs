use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Command;

use crate::config::MutantPolicy;
use crate::exit::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::formal::{FormalDiagnostics, FormalReport, FormalStatus, verdict_effect_for};
use crate::runner::{FORGED_IP_NOTICE, FormalSummary, Outcome, RunResult};
use crate::spec::FormalMode;

use super::*;

fn make_signal(
    overall: Outcome,
    concrete: ChannelStatus,
    formal: ChannelStatus,
) -> SingleRunSignal {
    SingleRunSignal {
        overall,
        concrete,
        formal,
        concrete_reason: (concrete == ChannelStatus::Fail).then(|| "'check': mismatch".to_string()),
        formal_reason: (formal == ChannelStatus::Fail)
            .then(|| "formal invariant: AvailableNeverNegative violated".to_string()),
        formal_status: match formal {
            ChannelStatus::Pass => Some(FormalStatus::Conforms),
            ChannelStatus::Fail => Some(FormalStatus::Invariant),
            ChannelStatus::Inconclusive => Some(FormalStatus::TraceError),
            ChannelStatus::NotApplicable => None,
        },
        formal_invariant: (formal == ChannelStatus::Fail)
            .then(|| "AvailableNeverNegative".to_string()),
    }
}

fn make_run_result(
    outcome: Outcome,
    summary: &str,
    steps_file: PathBuf,
    formal: Option<(FormalStatus, FormalMode)>,
    invariant_name: Option<&str>,
) -> RunResult {
    let formal_summary = formal.map(|(status, mode)| FormalSummary {
        status,
        mode,
        matched: 2,
        observations: 3,
        covered_actions: 2,
        inferred_actions: 0,
        simulated_actions: 0,
        total_actions: 4,
        report_path: PathBuf::from("/nonexistent/formal.json"),
    });
    let formal_report = formal.map(|(status, mode)| FormalReport {
        spec_path: "WalletLedger.tla".into(),
        cfg_path: None,
        mode,
        status,
        verdict_effect: verdict_effect_for(mode, status),
        message: format!("status {status:?}"),
        observations: 3,
        matched: 2,
        candidates: 1,
        declared_actions: vec!["OpenAndDebit".into(), "Approve".into()],
        covered_actions: vec!["OpenAndDebit".into()],
        inferred_actions: Vec::new(),
        simulated_actions: Vec::new(),
        behavior: Vec::new(),
        diagnostics: invariant_name.map(|inv| FormalDiagnostics {
            invariant_name: Some(inv.to_string()),
            ..FormalDiagnostics::default()
        }),
        trace_jsonl: Vec::new(),
    });
    RunResult {
        spec_id: "sample".into(),
        outcome,
        summary: summary.into(),
        evidence_dir: PathBuf::from("/nonexistent"),
        steps_dir: PathBuf::from("/nonexistent"),
        steps_file,
        duration_ms: 10,
        cause: None,
        phases: Default::default(),
        warning: None,
        reused_environment: false,
        proofs: BTreeMap::new(),
        forged_ip: false,
        formal: formal_summary,
        replay: None,
        interleave: None,
        formal_report,
        observations: Vec::new(),
        secrets: Vec::new(),
    }
}

#[test]
fn scores_formula_excludes_inconclusive_and_not_run() {
    use MutantClassification as C;
    let scores = MutantSuiteScores::from_classifications(&[
        C::KilledByBoth,
        C::KilledByFormalOnly,
        C::KilledByConcreteOnly,
        C::Survived,
        C::Inconclusive,
        C::NotRun,
    ]);
    assert_eq!(scores.total_mutants, 6);
    assert_eq!(scores.evaluated_mutants, 4);
    assert_eq!(scores.killed_by_both, 1);
    assert_eq!(scores.killed_by_formal_only, 1);
    assert_eq!(scores.killed_by_concrete_only, 1);
    assert_eq!(scores.survived, 1);
    assert_eq!(scores.flaky, 0);
    assert_eq!(scores.inconclusive, 1);
    assert_eq!(scores.not_run, 1);
    assert_eq!(scores.combined_score_pct, 75.0);
    assert_eq!(scores.concrete_score_pct, 50.0);
    assert_eq!(scores.formal_score_pct, 50.0);

    // Zero evaluated mutants yields 0.0% across all scores without NaN.
    let empty = MutantSuiteScores::from_classifications(&[C::Inconclusive, C::NotRun]);
    assert_eq!(empty.total_mutants, 2);
    assert_eq!(empty.evaluated_mutants, 0);
    assert_eq!(empty.combined_score_pct, 0.0);
    assert_eq!(empty.concrete_score_pct, 0.0);
    assert_eq!(empty.formal_score_pct, 0.0);

    // Flaky is included in evaluated_mutants denominator (not counted as killed).
    let with_flaky = MutantSuiteScores::from_classifications(&[
        C::KilledByBoth,
        C::KilledByFormalOnly,
        C::Flaky,
    ]);
    assert_eq!(with_flaky.evaluated_mutants, 3);
    assert_eq!(with_flaky.combined_score_pct, 66.67);
    assert_eq!(with_flaky.concrete_score_pct, 33.33);
    assert_eq!(with_flaky.formal_score_pct, 66.67);
}

#[test]
fn classifies_all_five_mutant_categories_and_flaky_inconclusive() {
    use ChannelStatus as Ch;
    use MutantClassification as C;

    // 1. KilledByBoth
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Fail, Ch::Fail, Ch::Fail),
            make_signal(Outcome::Fail, Ch::Fail, Ch::Fail),
        ]),
        C::KilledByBoth
    );

    // 2. KilledByFormalOnly
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Fail, Ch::Pass, Ch::Fail),
            make_signal(Outcome::Fail, Ch::Pass, Ch::Fail),
        ]),
        C::KilledByFormalOnly
    );

    // 3. KilledByConcreteOnly (formal passed or not applicable)
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Fail, Ch::Fail, Ch::Pass),
            make_signal(Outcome::Fail, Ch::Fail, Ch::Pass),
        ]),
        C::KilledByConcreteOnly
    );
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Fail, Ch::Fail, Ch::NotApplicable),
            make_signal(Outcome::Fail, Ch::Fail, Ch::NotApplicable),
        ]),
        C::KilledByConcreteOnly
    );

    // 4. Survived
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Pass, Ch::Pass, Ch::Pass),
            make_signal(Outcome::Pass, Ch::Pass, Ch::Pass),
        ]),
        C::Survived
    );

    // 5. Flaky (overall flips OR channel split flips between runs)
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Fail, Ch::Pass, Ch::Fail),
            make_signal(Outcome::Pass, Ch::Pass, Ch::Pass),
        ]),
        C::Flaky
    );
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Fail, Ch::Fail, Ch::Fail),
            make_signal(Outcome::Fail, Ch::Fail, Ch::Pass),
        ]),
        C::Flaky
    );

    // 6. Inconclusive (missing run, overall inconclusive, or formal trace-error/limit)
    assert_eq!(
        classify_mutant_runs(&[make_signal(Outcome::Fail, Ch::Fail, Ch::Fail)]),
        C::Inconclusive
    );
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Inconclusive, Ch::Pass, Ch::Inconclusive),
            make_signal(Outcome::Inconclusive, Ch::Pass, Ch::Inconclusive),
        ]),
        C::Inconclusive
    );
    assert_eq!(
        classify_mutant_runs(&[
            make_signal(Outcome::Fail, Ch::Fail, Ch::Inconclusive),
            make_signal(Outcome::Fail, Ch::Fail, Ch::Inconclusive),
        ]),
        C::Inconclusive
    );
}

#[test]
fn inspect_run_signal_distinguishes_concrete_vs_formal_with_and_without_steps_jsonl() {
    let dir = tempfile::tempdir().unwrap();

    // Case A: steps.jsonl all match + strict formal invariant -> concrete Pass, formal Fail.
    let steps_formal_only = dir.path().join("formal-only.jsonl");
    std::fs::write(
            &steps_formal_only,
            "{\"step\":1,\"type\":\"http\",\"name\":\"open\",\"role\":\"proof\",\"verdict\":\"match\",\"detail\":\"status 200\"}\n\
             {\"step\":2,\"type\":\"http\",\"name\":\"approve\",\"role\":\"proof\",\"verdict\":\"match\",\"detail\":\"status 200\"}\n",
        )
        .unwrap();
    let r_formal = make_run_result(
        Outcome::Fail,
        "formal invariant: AvailableNeverNegative violated",
        steps_formal_only,
        Some((FormalStatus::Invariant, FormalMode::Strict)),
        Some("AvailableNeverNegative"),
    );
    let sig_formal = inspect_run_signal(&r_formal);
    assert_eq!(sig_formal.concrete, ChannelStatus::Pass);
    assert_eq!(sig_formal.formal, ChannelStatus::Fail);
    assert_eq!(
        sig_formal.formal_invariant.as_deref(),
        Some("AvailableNeverNegative")
    );

    // Case B: steps.jsonl proof mismatch + strict formal mismatch -> both Fail!
    let steps_both = dir.path().join("both.jsonl");
    std::fs::write(
            &steps_both,
            "{\"step\":1,\"type\":\"http\",\"name\":\"open\",\"role\":\"proof\",\"verdict\":\"match\",\"detail\":\"status 200\"}\n\
             {\"step\":2,\"type\":\"http\",\"name\":\"approve\",\"role\":\"proof\",\"verdict\":\"mismatch\",\"detail\":\"expected approved\"}\n",
        )
        .unwrap();
    let r_both = make_run_result(
        Outcome::Fail,
        "'approve': expected approved",
        steps_both,
        Some((FormalStatus::Mismatch, FormalMode::Strict)),
        None,
    );
    let sig_both = inspect_run_signal(&r_both);
    assert_eq!(sig_both.concrete, ChannelStatus::Fail);
    assert_eq!(sig_both.formal, ChannelStatus::Fail);
    assert!(
        sig_both
            .concrete_reason
            .as_deref()
            .unwrap()
            .contains("expected approved")
    );

    // Case C: advisory formal mismatch NEVER counts as formal Fail.
    let r_advisory = make_run_result(
        Outcome::Pass,
        "'approve': status 200",
        PathBuf::from("/nonexistent/steps.jsonl"),
        Some((FormalStatus::Mismatch, FormalMode::Advisory)),
        None,
    );
    let sig_adv = inspect_run_signal(&r_advisory);
    assert_eq!(sig_adv.concrete, ChannelStatus::Pass);
    assert_eq!(sig_adv.formal, ChannelStatus::NotApplicable);

    // Case D: fallback without steps.jsonl recognizes formal-only failure with forged IP notice.
    let r_forged = make_run_result(
        Outcome::Fail,
        &format!("formal mismatch: bad transition\n{FORGED_IP_NOTICE}"),
        PathBuf::from("/nonexistent/steps.jsonl"),
        Some((FormalStatus::Mismatch, FormalMode::Strict)),
        None,
    );
    let sig_forged = inspect_run_signal(&r_forged);
    assert_eq!(sig_forged.concrete, ChannelStatus::Pass);
    assert_eq!(sig_forged.formal, ChannelStatus::Fail);

    // Case E: setup step mismatch in steps.jsonl is concrete Inconclusive, never Fail.
    let steps_setup = dir.path().join("setup.jsonl");
    std::fs::write(
            &steps_setup,
            "{\"step\":1,\"type\":\"http\",\"name\":\"login\",\"role\":\"setup\",\"verdict\":\"mismatch\",\"detail\":\"status 500\"}\n",
        )
        .unwrap();
    let r_setup = make_run_result(
        Outcome::Inconclusive,
        "setup 'login': status 500",
        steps_setup,
        None,
        None,
    );
    let sig_setup = inspect_run_signal(&r_setup);
    assert_eq!(sig_setup.concrete, ChannelStatus::Inconclusive);
    assert_eq!(sig_setup.formal, ChannelStatus::NotApplicable);
}

#[test]
fn verdict_and_exit_code_gates() {
    use MutantClassification as C;
    use MutantSuiteVerdict as V;

    let mixed = MutantSuiteScores::from_classifications(&[
        C::KilledByBoth,
        C::KilledByFormalOnly,
        C::KilledByConcreteOnly,
        C::Survived,
    ]);
    assert_eq!(mixed.combined_score_pct, 75.0);
    assert_eq!(mixed.formal_score_pct, 50.0);

    // Omitted thresholds: any Survived fails (exit 1).
    let (v, fails) = evaluate_verdict(CleanStatus::Pass, &mixed, None, None);
    assert_eq!(v, V::Fail);
    assert_eq!(v.exit_code(), EXIT_FAIL);
    assert!(fails.is_empty());

    // Explicit thresholds satisfied -> Pass (exit 0) even with 1 Survived.
    let (v, fails) = evaluate_verdict(CleanStatus::Pass, &mixed, Some(75.0), Some(50.0));
    assert_eq!(v, V::Pass);
    assert_eq!(v.exit_code(), EXIT_OK);
    assert!(fails.is_empty());

    // --min-formal-score above 50.0 -> Fail (exit 1).
    let (v, fails) = evaluate_verdict(CleanStatus::Pass, &mixed, None, Some(50.1));
    assert_eq!(v, V::Fail);
    assert_eq!(v.exit_code(), EXIT_FAIL);
    assert_eq!(fails.len(), 1);
    assert!(fails[0].contains("--min-formal-score"));

    // --min-score above 75.0 -> Fail (exit 1).
    let (v, fails) = evaluate_verdict(CleanStatus::Pass, &mixed, Some(80.0), Some(50.0));
    assert_eq!(v, V::Fail);
    assert_eq!(v.exit_code(), EXIT_FAIL);
    assert_eq!(fails.len(), 1);
    assert!(fails[0].contains("--min-score"));

    // Exact rational precision: 2/3 (66.666...%) must NOT pass --min-score 66.67.
    let two_thirds = MutantSuiteScores::from_classifications(&[
        C::KilledByBoth,
        C::KilledByFormalOnly,
        C::Survived,
    ]);
    assert_eq!(two_thirds.combined_score_pct, 66.67);
    let (v, _) = evaluate_verdict(CleanStatus::Pass, &two_thirds, Some(66.67), None);
    assert_eq!(v, V::Fail);
    let (v, _) = evaluate_verdict(CleanStatus::Pass, &two_thirds, Some(66.66), None);
    assert_eq!(v, V::Pass);

    // All killed, no thresholds -> Pass (exit 0).
    let all_killed = MutantSuiteScores::from_classifications(&[
        C::KilledByBoth,
        C::KilledByFormalOnly,
        C::KilledByConcreteOnly,
    ]);
    let (v, _) = evaluate_verdict(CleanStatus::Pass, &all_killed, None, None);
    assert_eq!(v, V::Pass);
    assert_eq!(v.exit_code(), EXIT_OK);

    // Inconclusive / NotRun only (no failed gate or survived) -> exit 2.
    let with_not_run = MutantSuiteScores::from_classifications(&[C::KilledByBoth, C::NotRun]);
    let (v, _) = evaluate_verdict(CleanStatus::Pass, &with_not_run, None, None);
    assert_eq!(v, V::Inconclusive);
    assert_eq!(v.exit_code(), EXIT_INCONCLUSIVE);

    // Clean baseline failures short-circuit cleanly.
    let (v, _) = evaluate_verdict(CleanStatus::DoesNotPassClean, &all_killed, None, None);
    assert_eq!(v, V::DoesNotPassClean);
    assert_eq!(v.exit_code(), EXIT_FAIL);
    let (v, _) = evaluate_verdict(CleanStatus::Inconclusive, &all_killed, None, None);
    assert_eq!(v, V::Inconclusive);
    assert_eq!(v.exit_code(), EXIT_INCONCLUSIVE);

    // Multi-spec aggregation combines concrete + formal kills cleanly.
    assert_eq!(
        aggregate_mutant_classifications(&[C::KilledByConcreteOnly, C::KilledByFormalOnly]),
        C::KilledByBoth
    );
    assert_eq!(
        aggregate_mutant_classifications(&[C::Survived, C::KilledByFormalOnly]),
        C::KilledByFormalOnly
    );
    assert_eq!(
        aggregate_mutant_classifications(&[C::Survived, C::Survived]),
        C::Survived
    );
    assert_eq!(
        aggregate_mutant_classifications(&[C::KilledByFormalOnly, C::Inconclusive]),
        C::Inconclusive
    );
}

#[test]
fn threshold_validation_rejects_out_of_range_and_non_finite() {
    assert_eq!(validate_score_threshold("--min-score", None).unwrap(), None);
    assert_eq!(
        validate_score_threshold("--min-score", Some(0.0)).unwrap(),
        Some(0.0)
    );
    assert_eq!(
        validate_score_threshold("--min-score", Some(100.0)).unwrap(),
        Some(100.0)
    );
    assert!(validate_score_threshold("--min-score", Some(-0.1)).is_err());
    assert!(validate_score_threshold("--min-score", Some(100.1)).is_err());
    assert!(validate_score_threshold("--min-formal-score", Some(f64::NAN)).is_err());
    assert!(validate_score_threshold("--min-formal-score", Some(f64::INFINITY)).is_err());
}

#[test]
fn prevalidation_refuses_entire_dir_if_empty_or_any_patch_violates_policy() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("src/app.js"), "export const x = 1;\n").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "user.email=t@example.test",
        "-c",
        "user.name=t",
        "commit",
        "-q",
        "-m",
        "init",
    ]);

    let policy = MutantPolicy {
        allow_paths: vec!["src/".to_string()],
        ..MutantPolicy::default()
    };

    // Missing directory -> error.
    assert!(discover_and_validate_mutants(&dir.path().join("missing"), &repo, &policy).is_err());

    // Empty directory -> error.
    let mutants_dir = dir.path().join("mutants");
    std::fs::create_dir_all(&mutants_dir).unwrap();
    std::fs::write(mutants_dir.join("README.md"), "not a diff").unwrap();
    let err = discover_and_validate_mutants(&mutants_dir, &repo, &policy).unwrap_err();
    assert!(err.to_string().contains("no mutant patches"), "{err:#}");

    // Valid patch + one policy-violating patch (touches package.json) -> whole dir refused!
    std::fs::write(
        mutants_dir.join("01-valid.diff"),
        "\
diff --git a/src/app.js b/src/app.js
--- a/src/app.js
+++ b/src/app.js
@@ -1 +1 @@
-export const x = 1;
+export const x = 2;
",
    )
    .unwrap();
    std::fs::write(
        mutants_dir.join("02-forbidden.diff"),
        "\
diff --git a/package.json b/package.json
--- a/package.json
+++ b/package.json
@@ -1 +1 @@
-{}
+{\"pwn\": true}
",
    )
    .unwrap();

    let err = discover_and_validate_mutants(&mutants_dir, &repo, &policy).unwrap_err();
    assert!(err.to_string().contains("02-forbidden.diff"), "{err:#}");

    // Remove forbidden patch and add forbidden pattern (`process.env`) -> still refused!
    std::fs::remove_file(mutants_dir.join("02-forbidden.diff")).unwrap();
    std::fs::write(
        mutants_dir.join("03-env.diff"),
        "\
diff --git a/src/app.js b/src/app.js
--- a/src/app.js
+++ b/src/app.js
@@ -1 +1 @@
-export const x = 1;
+export const x = process.env.SECRET;
",
    )
    .unwrap();
    let err = discover_and_validate_mutants(&mutants_dir, &repo, &policy).unwrap_err();
    assert!(err.to_string().contains("03-env.diff"), "{err:#}");

    // Remove offending patch -> remaining valid patch accepted!
    std::fs::remove_file(mutants_dir.join("03-env.diff")).unwrap();
    let ok = discover_and_validate_mutants(&mutants_dir, &repo, &policy).unwrap();
    assert_eq!(ok.len(), 1);
    assert_eq!(ok[0].0, "01-valid.diff");
}

#[test]
fn json_and_markdown_redact_jwts_and_format_table() {
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signature123";
    let scores = MutantSuiteScores::from_classifications(&[
        MutantClassification::KilledByFormalOnly,
        MutantClassification::Survived,
    ]);
    let output = MutantSuiteOutput {
        spec_id: "wallet-spec".into(),
        spec_ids: vec!["wallet-spec".into()],
        out_of: None,
        title: "Wallet".into(),
        spec_path: PathBuf::from("wallet.yaml"),
        mutants_dir: PathBuf::from("mutants"),
        out_dir: PathBuf::from("out"),
        sha: "abcdef1234567890".into(),
        has_formal: true,
        clean_status: CleanStatus::Pass,
        clean_reason: None,
        verdict: MutantSuiteVerdict::Pass,
        gate_failures: Vec::new(),
        min_score: Some(50.0),
        min_formal_score: Some(50.0),
        budget_min: None,
        scores,
        duration_ms: 1234,
        clean_runs: Vec::new(),
        mutants: vec![MutantSuiteItem {
            name: "01-formal.diff".into(),
            file: PathBuf::from("mutants/01-formal.diff"),
            hash: "112233445566".into(),
            files: vec!["apps/wallet/server.mjs".into()],
            classification: MutantClassification::KilledByFormalOnly,
            concrete_killed: false,
            formal_killed: true,
            concrete_reason: None,
            formal_status: Some(FormalStatus::Invariant),
            formal_invariant: Some("AvailableNeverNegative".into()),
            formal_reason: Some(format!("invariant violated with {jwt}")),
            reason: None,
            duration_ms: 500,
            evidence_dir: None,
            runs: Vec::new(),
        }],
        json_path: PathBuf::from("out/mutant_suite.json"),
        markdown_path: PathBuf::from("out/mutant_suite.md"),
    };

    let json_str = serialize_redacted_json(&output).unwrap();
    assert!(!json_str.contains(jwt), "{json_str}");
    assert!(json_str.contains("<redacted-jwt>"), "{json_str}");

    let md = output.redacted().render_markdown();
    assert!(!md.contains(jwt), "{md}");
    assert!(md.contains("<redacted-jwt>"), "{md}");
    assert!(md.contains("KilledByFormalOnly"), "{md}");
    assert!(md.contains("AvailableNeverNegative"), "{md}");
    assert!(md.contains("50.00%"), "{md}");
}
