//! End-to-end integration tests for Slice 13 (`anabasis mutant` with a folder):
//! 1. Real git repo + real loopback HTTP wallet server + `WalletLedger.tla` with
//!    4 real mutant patches in the same `--mutant` directory:
//!    - `01-breaks-http-only.diff` -> `KilledByConcreteOnly`
//!    - `02-breaks-tla-only.diff`  -> `KilledByFormalOnly`
//!    - `03-breaks-both.diff`      -> `KilledByBoth`
//!    - `04-noop-comment.diff`     -> `Survived`
//!
//!    Verifies exact `combined_score_pct` (75.0), `concrete_score_pct` (50.0),
//!    `formal_score_pct` (50.0), `mutant_suite.json`, `mutant_suite.md`,
//!    `--min-formal-score` / `--min-score` gates (exit 0 when met, exit 1 when above),
//!    clean worktree preservation, and zero leftover `.mutant` markers.
//! 2. Pre-validation refusal (exit 3 before touching any slot) when any `.diff`
//!    violates `MutantPolicy` or score thresholds are out of `0.0..=100.0`.
//! 3. Clean baseline failure (`DoesNotPassClean`, exit 1, skips mutants) and
//!    time budget expiry (`--budget-min 0` -> `NotRun`, exit 2).

#[path = "support/cli.rs"]
mod cli;
#[path = "support/ports.rs"]
mod ports;
#[path = "support/wallet_mutant.rs"]
mod wallet_mutant;

use cli::run_cli;
use serde_json::Value;
use wallet_mutant::{PATCH_04_NOOP, setup_wallet_harness};

#[test]
fn e2e_mutant_suite_classifies_four_mutants_and_enforces_formal_score_gates() {
    let h = setup_wallet_harness();
    let out_pass = h.root.join("out-pass");

    // 1. Run with thresholds that match exact scores (formal 50%, combined 75%) -> exit 0!
    let (code, _, json_out, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--sha",
            &h.sha,
            "--out",
            out_pass.to_str().unwrap(),
            "--min-formal-score",
            "50",
            "--min-score",
            "75",
        ],
    );
    assert_eq!(code, 0, "stderr: {stderr}\nout: {json_out}");
    assert_eq!(json_out["verdict"], "Pass");
    assert_eq!(json_out["clean_status"], "Pass");
    assert_eq!(json_out["has_formal"], true);
    assert_eq!(json_out["total_mutants"], 4);
    assert_eq!(json_out["evaluated_mutants"], 4);
    assert_eq!(json_out["killed_by_both"], 1);
    assert_eq!(json_out["killed_by_formal_only"], 1);
    assert_eq!(json_out["killed_by_concrete_only"], 1);
    assert_eq!(json_out["survived"], 1);
    assert_eq!(json_out["flaky"], 0);
    assert_eq!(json_out["inconclusive"], 0);
    assert_eq!(json_out["not_run"], 0);
    assert_eq!(json_out["combined_score_pct"], 75.0);
    assert_eq!(json_out["concrete_score_pct"], 50.0);
    assert_eq!(json_out["formal_score_pct"], 50.0);

    let mutants = json_out["mutants"].as_array().unwrap();
    assert_eq!(mutants.len(), 4);

    // 01: KilledByConcreteOnly
    assert_eq!(mutants[0]["name"], "01-breaks-http-only.diff");
    assert_eq!(mutants[0]["classification"], "KilledByConcreteOnly");
    assert_eq!(mutants[0]["concrete_killed"], true);
    assert_eq!(mutants[0]["formal_killed"], false);
    assert_eq!(mutants[0]["formal_status"], "conforms");
    assert!(
        mutants[0]["concrete_reason"]
            .as_str()
            .is_some_and(|r| r.contains("approve t1")),
        "expected concrete_reason for 01: {}",
        mutants[0]
    );

    // 02: KilledByFormalOnly
    assert_eq!(mutants[1]["name"], "02-breaks-tla-only.diff");
    assert_eq!(mutants[1]["classification"], "KilledByFormalOnly");
    assert_eq!(mutants[1]["concrete_killed"], false);
    assert_eq!(mutants[1]["formal_killed"], true);
    assert!(
        matches!(
            mutants[1]["formal_status"].as_str(),
            Some("mismatch" | "invariant")
        ),
        "unexpected formal_status for 02: {}",
        mutants[1]
    );
    assert!(
        mutants[1]["formal_reason"].as_str().is_some(),
        "expected formal_reason for 02: {}",
        mutants[1]
    );

    // 03: KilledByBoth
    assert_eq!(mutants[2]["name"], "03-breaks-both.diff");
    assert_eq!(mutants[2]["classification"], "KilledByBoth");
    assert_eq!(mutants[2]["concrete_killed"], true);
    assert_eq!(mutants[2]["formal_killed"], true);
    assert!(
        matches!(
            mutants[2]["formal_status"].as_str(),
            Some("mismatch" | "invariant")
        ),
        "unexpected formal_status for 03: {}",
        mutants[2]
    );
    assert!(
        mutants[2]["concrete_reason"]
            .as_str()
            .is_some_and(|r| r.contains("approve t1")),
        "expected concrete_reason for 03: {}",
        mutants[2]
    );
    assert!(
        mutants[2]["formal_reason"].as_str().is_some(),
        "expected formal_reason for 03: {}",
        mutants[2]
    );

    // 04: Survived
    assert_eq!(mutants[3]["name"], "04-noop-comment.diff");
    assert_eq!(mutants[3]["classification"], "Survived");
    assert_eq!(mutants[3]["concrete_killed"], false);
    assert_eq!(mutants[3]["formal_killed"], false);
    assert_eq!(mutants[3]["formal_status"], "conforms");

    // Verify mutant_suite.json and mutant_suite.md files written on disk.
    let json_path = out_pass.join("mutant_suite.json");
    let md_path = out_pass.join("mutant_suite.md");
    assert!(json_path.is_file());
    assert!(md_path.is_file());

    let disk_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&json_path).unwrap()).unwrap();
    assert_eq!(disk_json["combined_score_pct"], 75.0);
    assert_eq!(disk_json["concrete_score_pct"], 50.0);
    assert_eq!(disk_json["formal_score_pct"], 50.0);

    let md = std::fs::read_to_string(&md_path).unwrap();
    for needle in [
        "75.00%",
        "50.00%",
        "01-breaks-http-only.diff",
        "KilledByConcreteOnly",
        "02-breaks-tla-only.diff",
        "KilledByFormalOnly",
        "03-breaks-both.diff",
        "KilledByBoth",
        "04-noop-comment.diff",
        "Survived",
    ] {
        assert!(
            md.contains(needle),
            "mutant_suite.md missing '{needle}':\n{md}"
        );
    }
    assert!(stderr.contains("KilledByFormalOnly"), "{stderr}");

    // Ensure no leftover `.mutant` slot marker remains after completion.
    let slots_dir = h.root.join(".anabasis").join("slots");
    for entry in std::fs::read_dir(&slots_dir).unwrap() {
        let p = entry.unwrap().path();
        assert!(
            p.extension().and_then(|e| e.to_str()) != Some("mutant"),
            "leftover mutant marker found: {}",
            p.display()
        );
    }

    // 2. Run with --min-formal-score above 50% -> exit 1!
    let out_fail = h.root.join("out-fail-gate");
    let (code, _, json_fail, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--sha",
            &h.sha,
            "--out",
            out_fail.to_str().unwrap(),
            "--min-formal-score",
            "60",
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}\nout: {json_fail}");
    assert_eq!(json_fail["verdict"], "Fail");
    assert_eq!(json_fail["formal_score_pct"], 50.0);
    assert_eq!(json_fail["combined_score_pct"], 75.0);
    let gate_failures = json_fail["gate_failures"].as_array().unwrap();
    assert_eq!(gate_failures.len(), 1);
    assert!(
        gate_failures[0]
            .as_str()
            .unwrap()
            .contains("--min-formal-score"),
        "{gate_failures:?}"
    );
}

#[test]
fn e2e_mutant_suite_prevalidation_refusal_clean_failure_and_budget_expiry() {
    let h = setup_wallet_harness();

    // 1. Out-of-range --min-formal-score -> exit 3 BEFORE creating slots/workdir.
    let (code, _, _, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--min-formal-score",
            "105",
        ],
    );
    assert_eq!(code, 3, "expected exit 3, stderr: {stderr}");
    assert!(!h.root.join(".anabasis").exists());

    // 2. Any single policy-violating patch refuses the whole suite with exit 3 before touching slots!
    let bad_dir = h.root.join("bad-mutants");
    std::fs::create_dir_all(&bad_dir).unwrap();
    std::fs::write(bad_dir.join("01-ok.diff"), PATCH_04_NOOP).unwrap();
    std::fs::write(
        bad_dir.join("02-forbidden.diff"),
        "\
diff --git a/package.json b/package.json
--- a/package.json
+++ b/package.json
@@ -1 +1 @@
-{}
+{\"bad\": true}
",
    )
    .unwrap();
    let (code, _, _, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            bad_dir.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 3, "expected exit 3, stderr: {stderr}");
    assert!(stderr.contains("02-forbidden.diff"), "{stderr}");
    assert!(
        !h.root.join(".anabasis").exists(),
        "workdir must not be touched on exit 3 pre-validation refusal"
    );

    // 3. Clean baseline failure -> DoesNotPassClean (exit 1), mutants skipped as NotRun.
    let failing_clean_spec = h.root.join("failing-clean.yaml");
    std::fs::write(
        &failing_clean_spec,
        r#"id: fails-clean
title: Fails on clean baseline
source: test
steps:
  - type: http
    name: expect impossible status
    role: proof
    service: wallet
    method: GET
    path: /health
    expect:
      status: 418
"#,
    )
    .unwrap();
    let out_clean_fail = h.root.join("out-clean-fail");
    let (code, _, json_clean, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            failing_clean_spec.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--sha",
            &h.sha,
            "--out",
            out_clean_fail.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 1, "stderr: {stderr}\nout: {json_clean}");
    assert_eq!(json_clean["clean_status"], "DoesNotPassClean");
    assert_eq!(json_clean["verdict"], "DoesNotPassClean");
    assert_eq!(json_clean["evaluated_mutants"], 0);
    assert_eq!(json_clean["not_run"], 4);

    // 4. Budget expiry (`--budget-min 0`) -> clean passes, all mutants marked NotRun -> exit 2.
    let out_budget = h.root.join("out-budget");
    let (code, _, json_budget, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            h.spec_path.to_str().unwrap(),
            "--mutant",
            h.mutants_dir.to_str().unwrap(),
            "--sha",
            &h.sha,
            "--out",
            out_budget.to_str().unwrap(),
            "--budget-min",
            "0",
        ],
    );
    assert_eq!(code, 2, "stderr: {stderr}\nout: {json_budget}");
    assert_eq!(json_budget["clean_status"], "Pass");
    assert_eq!(json_budget["verdict"], "Inconclusive");
    assert_eq!(json_budget["evaluated_mutants"], 0);
    assert_eq!(json_budget["not_run"], 4);
}

/// One spec and one patch give the verdict; a folder on either side gives the scores.
#[test]
fn e2e_mutant_takes_a_file_or_a_folder_on_either_side() {
    let h = setup_wallet_harness();
    let patch = h.mutants_dir.join("03-breaks-both.diff");
    let (spec, patch) = (h.spec_path.to_str().unwrap(), patch.to_str().unwrap());

    // One and one, with `--out`: verdict, card and replay in that folder.
    let out = h.root.join("out-one");
    let (code, _, json, stderr) = run_cli(
        &h.cfg_path,
        &[
            "mutant",
            spec,
            "--mutant",
            patch,
            "--out",
            out.to_str().unwrap(),
        ],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(json["verdict"], "Kills");
    for file in ["mutant.json", "card.md", "replay.html"] {
        assert!(out.join(file).is_file(), "{file}");
    }

    // A score needs a folder.
    let (code, _, _, stderr) = run_cli(
        &h.cfg_path,
        &["mutant", spec, "--mutant", patch, "--min-score", "50"],
    );
    assert_eq!(code, 3, "{stderr}");
    assert!(stderr.contains("need a folder"), "{stderr}");

    // A folder of specs and one patch.
    let specs = h.root.join("only-spec");
    std::fs::create_dir(&specs).unwrap();
    std::fs::copy(&h.spec_path, specs.join("spec.yaml")).unwrap();
    let (code, _, json, stderr) = run_cli(
        &h.cfg_path,
        &["mutant", specs.to_str().unwrap(), "--mutant", patch],
    );
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(json["total_mutants"], 1);
    assert_eq!(json["combined_score_pct"], 100.0);
    assert_eq!(json["mutants"][0]["name"], "03-breaks-both.diff");
}
