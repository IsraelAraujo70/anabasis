//! End-to-end tests for `anabasis mutate`: generated mutants checked against
//! the corpus twins through the public API and the CLI.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::process::Command;

use anabasis::baseline;
use anabasis::check::Checker;
use anabasis::mutate::{self, Kill, Operator, Options, Outcome, Status};
use anabasis_corpus::{Variant, cases_dir, load};
use common::{BIN, TempDir, case_twin, copy_project, normalize_source};
use serde_json::Value;

/// Finding entry without its `opaque` flag, matching how `anabasis mutate`
/// compares findings (`crates/anabasis/src/mutate/run.rs`).
fn finding_name(entry: &Kill) -> Kill {
    Kill {
        opaque: false,
        ..entry.clone()
    }
}

fn entry_set(entries: &[Kill]) -> BTreeSet<Kill> {
    entries.iter().map(finding_name).collect()
}

fn buggy_entries(case: &str) -> Vec<Kill> {
    let buggy = case_twin(case, "buggy");
    let report = anabasis::check_project(&buggy, Checker::everystate(), None)
        .unwrap_or_else(|e| panic!("{case}/buggy check_project: {e:?}"));
    baseline::entries(&report, &[])
        .into_iter()
        .map(Kill::from)
        .collect()
}

/// Maps a finding entry to the slice key that owns it: `Entity` for a built-in
/// promise, `Entity: name` for `promise/name`, `Entity: refinement/name` for
/// `refinement/name`.
fn entry_slice_key(entry: &Kill) -> String {
    if let Some(name) = entry.promise.strip_prefix("promise/") {
        format!("{}: {name}", entry.entity)
    } else if entry.promise.starts_with("refinement/") {
        format!("{}: {}", entry.entity, entry.promise)
    } else {
        entry.entity.clone()
    }
}

/// Runs `mutate_project` on `case/fixed`, finds the unique generated mutant of
/// `operator` whose applied text matches `case/buggy`'s `rel_file` (up to
/// comments and whitespace), and asserts it is killed by the buggy twin's
/// exact findings (compared as sets, ignoring `opaque`).
fn assert_twin_mutant_killed_by_buggy_findings(case: &str, rel_file: &str, operator: Operator) {
    let fixed = case_twin(case, "fixed");
    let buggy = case_twin(case, "buggy");
    let fixed_path = fixed.join(rel_file);
    let buggy_path = buggy.join(rel_file);
    let fixed_src = fs::read_to_string(&fixed_path).expect("read fixed file");
    let buggy_src = fs::read_to_string(&buggy_path).expect("read buggy file");
    let want_text = normalize_source(&buggy_src, &buggy_path);

    let report = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("{case}/fixed mutate_project: {e:?}"));
    let matches: Vec<&Outcome> = report
        .mutants
        .iter()
        .filter(|o| o.mutant.operator == operator && o.mutant.at.file == rel_file)
        .filter(|o| {
            let mutated = o.mutant.apply(&fixed_src);
            normalize_source(&mutated, &fixed_path) == want_text
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "{case}: expected exactly 1 {} mutant matching buggy twin, got {}.\nOutcomes on {rel_file}:\n{:#?}",
        operator.name(),
        matches.len(),
        report
            .mutants
            .iter()
            .filter(|o| o.mutant.at.file == rel_file)
            .collect::<Vec<_>>()
    );

    let outcome = matches[0];
    assert_eq!(
        outcome.status,
        Status::Killed,
        "{case}: expected twin mutant {} to be killed, got {outcome:#?}",
        outcome.id
    );

    let expected = entry_set(&buggy_entries(case));
    assert!(!expected.is_empty(), "{case}/buggy must have findings");
    let got = entry_set(&outcome.killed_by);
    assert_eq!(
        got, expected,
        "{case}: killed_by of {} differed from buggy twin findings",
        outcome.id
    );
}

/// Runs `mutate_project` on `case/fixed` and asserts both `drop-row-lock`
/// mutants are killed, each by a non-empty subset of the buggy twin's findings,
/// and their union equals the buggy twin's findings.
fn assert_two_locks_killed_with_union(case: &str, rel_file: &str) {
    let fixed = case_twin(case, "fixed");
    let report = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("{case}/fixed mutate_project: {e:?}"));

    let locks: Vec<&Outcome> = report
        .mutants
        .iter()
        .filter(|o| o.mutant.operator == Operator::DropRowLock && o.mutant.at.file == rel_file)
        .collect();
    assert_eq!(
        locks.len(),
        2,
        "{case}: expected 2 drop-row-lock mutants in {rel_file}, got {locks:#?}"
    );

    let buggy_set = entry_set(&buggy_entries(case));
    assert!(!buggy_set.is_empty(), "{case}/buggy must have findings");

    let mut union = BTreeSet::new();
    for lock in &locks {
        assert_eq!(
            lock.status,
            Status::Killed,
            "{case}: lock mutant {} must be killed, got {lock:#?}",
            lock.id
        );
        let got = entry_set(&lock.killed_by);
        assert!(
            !got.is_empty(),
            "{case}: lock mutant {} had empty killed_by",
            lock.id
        );
        assert!(
            got.is_subset(&buggy_set),
            "{case}: lock mutant {} killed_by is not a subset of buggy twin findings.\ngot: {got:#?}\nbuggy: {buggy_set:#?}",
            lock.id
        );
        union.extend(got);
    }

    assert_eq!(
        union, buggy_set,
        "{case}: union of the two drop-row-lock mutants' killed_by did not equal buggy twin findings"
    );
}

/// Runs `mutate_project` on a buggy twin (which already has findings) and
/// asserts that every killed mutant is killed only by findings absent from the
/// buggy twin itself, and that at least one mutant in a model that already has
/// findings is not killed.
fn assert_existing_findings_kill_nothing(case: &str) {
    let orig_entries = entry_set(&buggy_entries(case));
    assert!(!orig_entries.is_empty(), "{case}/buggy must have findings");
    let finding_slices: BTreeSet<String> = orig_entries.iter().map(entry_slice_key).collect();

    let buggy = case_twin(case, "buggy");
    let report = mutate::mutate_project(&buggy, &Options::default())
        .unwrap_or_else(|e| panic!("{case}/buggy mutate_project: {e:?}"));
    assert!(
        report.original.findings > 0,
        "{case}/buggy: expected report.original.findings > 0"
    );
    assert!(
        !report.mutants.is_empty(),
        "{case}/buggy: expected generated mutants"
    );

    for outcome in &report.mutants {
        if outcome.status == Status::Killed {
            assert!(
                !outcome.killed_by.is_empty(),
                "{case}/buggy: killed mutant {} has empty killed_by",
                outcome.id
            );
            for entry in &outcome.killed_by {
                assert!(
                    !orig_entries.contains(&finding_name(entry)),
                    "{case}/buggy: mutant {} was killed by pre-existing finding {entry:?}",
                    outcome.id
                );
            }
        }
    }

    let not_killed_in_finding_model = report.mutants.iter().any(|o| {
        o.status != Status::Killed && o.covered_by.iter().any(|s| finding_slices.contains(s))
    });
    assert!(
        not_killed_in_finding_model,
        "{case}/buggy: expected at least one non-killed mutant in a model with pre-existing findings ({finding_slices:?}).\nOutcomes:\n{:#?}",
        report.mutants
    );
}

/// Returns the text under the `Survived:` heading up to the next blank line.
fn survived_section(text: &str) -> &str {
    let start = text
        .find("\nSurvived:")
        .unwrap_or_else(|| panic!("missing Survived section in:\n{text}"))
        + 1;
    let rest = &text[start..];
    match rest.find("\n\n") {
        Some(end) => &rest[..end],
        None => rest,
    }
}

// ----- 1. Buggy twin's mutant is generated and killed by buggy findings -----

#[test]
fn twin_20_order_cas_webhook_killed_by_buggy_findings() {
    assert_twin_mutant_killed_by_buggy_findings(
        "20-order-cas-webhook",
        "src/orders/orders.service.ts",
        Operator::DropStatusGuard,
    );
}

#[test]
fn twin_124_payment_logged_cas_killed_by_buggy_findings() {
    assert_twin_mutant_killed_by_buggy_findings(
        "124-payment-logged-cas",
        "src/payments/payments.service.ts",
        Operator::DropStatusGuard,
    );
}

#[test]
fn twin_33_job_queue_paused_killed_by_buggy_findings() {
    assert_twin_mutant_killed_by_buggy_findings(
        "33-job-queue-paused",
        "src/jobs/jobs.service.ts",
        Operator::RelaxConditionalUpdate,
    );
}

#[test]
fn twin_34_job_claim_parent_filter_killed_by_buggy_findings() {
    assert_twin_mutant_killed_by_buggy_findings(
        "34-job-claim-parent-filter",
        "src/jobs/jobs.service.ts",
        Operator::RelaxConditionalUpdate,
    );
}

#[test]
fn twin_31_transfer_lock_parent_killed_by_buggy_findings() {
    assert_twin_mutant_killed_by_buggy_findings(
        "31-transfer-lock-parent",
        "src/transfers/transfers.service.ts",
        Operator::DropRowLock,
    );
}

#[test]
fn twin_38_job_paid_call_widen_status_list_killed_by_buggy_findings() {
    assert_twin_mutant_killed_by_buggy_findings(
        "38-job-paid-call",
        "src/jobs/geocode.processor.ts",
        Operator::WidenStatusList,
    );
}

#[test]
fn twin_98_payment_client_subclass_tx_move_write_after_commit_killed_by_buggy_findings() {
    assert_twin_mutant_killed_by_buggy_findings(
        "98-payment-client-subclass-tx",
        "src/payments/payments.service.ts",
        Operator::MoveWriteAfterCommit,
    );
}

#[test]
fn twin_01_payment_late_failure_widen_status_list_killed_by_buggy_findings() {
    let fixed = case_twin("01-payment-late-failure", "fixed");
    let report = mutate::mutate_project(
        &fixed,
        &Options {
            operators: vec![Operator::WidenStatusList],
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    assert_eq!(report.mutants.len(), 1, "{:#?}", report.mutants);
    let outcome = &report.mutants[0];
    assert_eq!(outcome.status, Status::Killed, "{outcome:#?}");
    assert_eq!(
        entry_set(&outcome.killed_by),
        entry_set(&buggy_entries("01-payment-late-failure"))
    );
}

#[test]
fn twin_03_account_lock_keys_change_lock_key_killed_by_buggy_findings() {
    let fixed = case_twin("03-account-lock-keys", "fixed");
    let report = mutate::mutate_project(
        &fixed,
        &Options {
            operators: vec![Operator::ChangeLockKey],
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    let consumer: Vec<&Outcome> = report
        .mutants
        .iter()
        .filter(|o| o.mutant.at.file == "src/risk/risk-decisions.consumer.ts")
        .collect();
    assert_eq!(consumer.len(), 1, "{consumer:#?}");
    assert_eq!(consumer[0].status, Status::Killed, "{consumer:#?}");
    assert_eq!(
        entry_set(&consumer[0].killed_by),
        entry_set(&buggy_entries("03-account-lock-keys"))
    );
}

#[test]
fn twin_37_order_outbox_ship_drop_idempotency_marker_and_count_check_killed() {
    let fixed = case_twin("37-order-outbox-ship", "fixed");
    let expected = entry_set(&buggy_entries("37-order-outbox-ship"));
    let report = mutate::mutate_project(
        &fixed,
        &Options {
            operators: vec![Operator::DropIdempotencyMarker, Operator::DropCountCheck],
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));

    let marker: Vec<&Outcome> = report
        .mutants
        .iter()
        .filter(|o| o.mutant.operator == Operator::DropIdempotencyMarker)
        .collect();
    assert_eq!(marker.len(), 1, "{marker:#?}");
    assert_eq!(marker[0].status, Status::Killed, "{marker:#?}");
    assert_eq!(entry_set(&marker[0].killed_by), expected);

    let consumer_count: Vec<&Outcome> = report
        .mutants
        .iter()
        .filter(|o| {
            o.mutant.operator == Operator::DropCountCheck
                && o.mutant.at.file == "src/shipping/order-paid.consumer.ts"
        })
        .collect();
    assert_eq!(consumer_count.len(), 1, "{consumer_count:#?}");
    assert_eq!(
        consumer_count[0].status,
        Status::Killed,
        "{consumer_count:#?}"
    );
    assert_eq!(entry_set(&consumer_count[0].killed_by), expected);
}

#[test]
fn drop_status_check_killed_on_02_and_23() {
    for case in ["02-order-ship-cancel", "23-order-mapper"] {
        let fixed = case_twin(case, "fixed");
        let report = mutate::mutate_project(
            &fixed,
            &Options {
                operators: vec![Operator::DropStatusCheck],
                ..Options::default()
            },
        )
        .unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert_eq!(
            report.mutants.len(),
            2,
            "{case}: expected 2 drop-status-check mutants (ship and cancel): {:#?}",
            report.mutants
        );
        for o in &report.mutants {
            assert_eq!(o.status, Status::Killed, "{case} {o:#?}");
        }
    }
}

#[test]
fn drop_count_check_killed_on_38_and_29() {
    for (case, promise) in [
        ("38-job-paid-call", "promise/one-paid-call-per-attempt"),
        ("29-ledger-double-post", "promise/at-most-one-reversal"),
    ] {
        let fixed = case_twin(case, "fixed");
        let report = mutate::mutate_project(
            &fixed,
            &Options {
                operators: vec![Operator::DropCountCheck],
                ..Options::default()
            },
        )
        .unwrap_or_else(|e| panic!("{case}: {e:?}"));
        assert_eq!(report.mutants.len(), 1, "{case}: {:#?}", report.mutants);
        assert_eq!(
            report.mutants[0].status,
            Status::Killed,
            "{case}: {:#?}",
            report.mutants[0]
        );
        assert!(
            report.mutants[0]
                .killed_by
                .iter()
                .any(|e| e.promise == promise),
            "{case}: expected {promise} in {:#?}",
            report.mutants[0].killed_by
        );
    }
}

// ----- 2. Two locks, two mutants --------------------------------------------

#[test]
fn two_locks_02_order_ship_cancel_each_killed_and_union_matches_buggy() {
    assert_two_locks_killed_with_union("02-order-ship-cancel", "src/orders/orders.service.ts");
}

#[test]
fn two_locks_22_order_uuidv7_each_killed_and_union_matches_buggy() {
    assert_two_locks_killed_with_union("22-order-uuidv7", "src/orders/orders.service.ts");
}

// ----- 3. Same race, other text ---------------------------------------------

#[test]
fn same_race_41_payment_failed_refunded_unwrap_transaction_killed() {
    let fixed = case_twin("41-payment-failed-refunded", "fixed");
    let report = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));

    let unwraps: Vec<&Outcome> = report
        .mutants
        .iter()
        .filter(|o| {
            o.mutant.operator == Operator::UnwrapTransaction
                && o.mutant.at.file == "src/payments/payments.service.ts"
        })
        .collect();
    assert_eq!(
        unwraps.len(),
        1,
        "expected 1 unwrap-transaction: {unwraps:#?}"
    );
    let outcome = unwraps[0];
    assert_eq!(outcome.status, Status::Killed, "{outcome:#?}");

    let got: BTreeSet<(String, String)> = outcome
        .killed_by
        .iter()
        .map(|e| (e.promise.clone(), e.entity.clone()))
        .collect();
    let expected: BTreeSet<(String, String)> = buggy_entries("41-payment-failed-refunded")
        .into_iter()
        .map(|e| (e.promise, e.entity))
        .collect();
    assert!(!expected.is_empty());
    assert_eq!(got, expected);
}

/// A model over its budget on the original takes the verdict of the mutants
/// that change it, and of no other: the rest keep their status, so the score
/// does not rise because a model is large.
#[test]
fn a_model_over_its_budget_leaves_only_its_own_mutants_without_a_verdict() {
    let dir = TempDir::new("mutate-one-model-over-budget");
    let app = dir.0.join("app");
    copy_project(&case_twin("33-job-queue-paused", "fixed"), &app);
    let toml_path = app.join("anabasis.toml");
    let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
    toml.push_str("\n[check.budget]\nstates = 5\n");
    fs::write(&toml_path, toml).expect("write the budget");

    let report = mutate::mutate_project(&app, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    let over = "Queue: paused-queue-runs-nothing";
    assert_eq!(
        report.original.too_large,
        vec![over],
        "{:#?}",
        report.original
    );

    // Changes no model at all: not covered, as under the default budget.
    let untouched = report
        .mutants
        .iter()
        .find(|o| o.id == "relax-conditional-update@src/jobs/jobs.service.ts:60:29")
        .expect("the queueId of finish is a mutant");
    assert_eq!(untouched.status, Status::NotCovered, "{untouched:#?}");

    let mut without_verdict = 0;
    for o in &report.mutants {
        if o.status == Status::Unknown {
            without_verdict += 1;
            assert!(
                !o.covered_by.is_empty(),
                "a mutant is unknown only for a model it changed: {o:#?}"
            );
        }
        if o.status != Status::Killed && o.covered_by.iter().any(|k| k == over) {
            assert_eq!(
                o.status,
                Status::Unknown,
                "a mutant that changes the model with no verdict and is not killed elsewhere has none: {o:#?}"
            );
        }
    }
    assert!(without_verdict > 0, "{:#?}", report.mutants);
}

/// A model that cannot even be built within the budget counts as changed by
/// every mutant that changes the IR, since nothing says what it would keep;
/// a mutant that leaves the IR as it was is still not covered.
#[test]
fn a_model_that_cannot_be_built_leaves_a_mutant_with_the_same_ir_not_covered() {
    let dir = TempDir::new("mutate-model-not-built");
    let app = dir.0.join("app");
    copy_project(&case_twin("33-job-queue-paused", "fixed"), &app);
    let toml_path = app.join("anabasis.toml");
    let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
    toml.push_str("\n[check.budget]\nstates = 1\n");
    fs::write(&toml_path, toml).expect("write the budget");

    let report = mutate::mutate_project(&app, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    assert!(
        !report.original.too_large.is_empty(),
        "{:#?}",
        report.original
    );
    for o in &report.mutants {
        if o.id == "relax-conditional-update@src/jobs/jobs.service.ts:60:29" {
            assert_eq!(o.status, Status::NotCovered, "{o:#?}");
        } else {
            assert_eq!(o.status, Status::Unknown, "{o:#?}");
            assert!(!o.covered_by.is_empty(), "{o:#?}");
        }
    }
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("could not even be built")),
        "{:?}",
        report.notes
    );
}

/// With `--entity`, a mutant whose code is in a model left out is not said
/// to be covered by nothing: it has no verdict, and the report says what
/// the score is of.
#[test]
fn entity_selection_gives_no_verdict_to_mutants_of_the_models_left_out() {
    let fixed = case_twin("33-job-queue-paused", "fixed");
    let full = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    let only_job = mutate::mutate_project(
        &fixed,
        &Options {
            entities: vec!["Job".into()],
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("mutate_project --entity Job: {e:?}"));
    let status_in = |report: &mutate::Report, id: &str| {
        report
            .mutants
            .iter()
            .find(|o| o.id == id)
            .unwrap_or_else(|| panic!("{id} is a mutant"))
            .clone()
    };

    // The status guard of `pause` is a write of Queue: killed by Queue's
    // promises, which `--entity Job` leaves out.
    let pause = "drop-status-guard@src/jobs/jobs.service.ts:21:29";
    assert_eq!(status_in(&full, pause).status, Status::Killed);
    let left_out = status_in(&only_job, pause);
    assert_eq!(left_out.status, Status::Unknown, "{left_out:#?}");
    assert!(
        left_out
            .why
            .as_deref()
            .is_some_and(|w| w.contains("--entity")),
        "{left_out:#?}"
    );

    // What no model reads at all is still not covered: the IR did not change.
    let queue_id = "relax-conditional-update@src/jobs/jobs.service.ts:60:29";
    assert_eq!(status_in(&full, queue_id).status, Status::NotCovered);
    assert_eq!(status_in(&only_job, queue_id).status, Status::NotCovered);

    // A kill with fewer models is a kill with all of them.
    for o in only_job
        .mutants
        .iter()
        .filter(|o| o.status == Status::Killed)
    {
        assert_eq!(status_in(&full, &o.id).status, Status::Killed, "{o:#?}");
    }
    assert!(
        only_job
            .notes
            .iter()
            .any(|n| n.contains("only the models of Job were checked")),
        "{:?}",
        only_job.notes
    );
    let text = mutate::render(&only_job);
    let note = text
        .find("note: only the models of Job")
        .expect("the note is in the text");
    let first_section = text.find("\n\n").expect("a section follows the score");
    assert!(
        note < first_section,
        "the note comes with the score:\n{text}"
    );
}

/// The first run on the corpus had this mutant as a survivor, and it was a
/// real bug nothing noticed: without its transaction the claim's stamp of
/// the queue holds nothing, and `check` still passed (#162). With that
/// false pass fixed, the promise notices.
#[test]
fn unwrapped_claim_of_34_is_killed_since_a_lock_outside_a_transaction_holds_nothing() {
    let fixed = case_twin("34-job-claim-parent-filter", "fixed");
    let report = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    let outcome = report
        .mutants
        .iter()
        .find(|o| o.id == "unwrap-transaction@src/jobs/jobs.service.ts:52:12")
        .unwrap_or_else(|| panic!("the unwrap of `claim` is a mutant: {:#?}", report.mutants));
    assert_eq!(outcome.status, Status::Killed, "{outcome:#?}");
    assert!(
        outcome
            .killed_by
            .iter()
            .any(|e| e.promise == "promise/no-job-runs-in-a-paused-queue"),
        "{outcome:#?}"
    );
}

#[test]
fn same_race_09_wallet_close_deposit_relax_balance_zero_killed() {
    let fixed = case_twin("09-wallet-close-deposit", "fixed");
    let report = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));

    let matches: Vec<&Outcome> = report
        .mutants
        .iter()
        .filter(|o| {
            o.mutant.operator == Operator::RelaxConditionalUpdate
                && o.mutant.what.contains("`balance: 0`")
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected 1 mutant removing `balance: 0`, got {matches:#?}"
    );
    let outcome = matches[0];
    assert_eq!(outcome.status, Status::Killed, "{outcome:#?}");
    assert!(
        outcome
            .killed_by
            .iter()
            .any(|e| e.promise == "promise/closed-wallet-is-empty"),
        "expected promise/closed-wallet-is-empty in {:?}",
        outcome.killed_by
    );
}

#[test]
fn same_race_08_stock_oversell_relax_stock_guard_killed() {
    let fixed = case_twin("08-stock-oversell", "fixed");
    let report = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));

    let matches: Vec<&Outcome> = report
        .mutants
        .iter()
        .filter(|o| {
            o.mutant.operator == Operator::RelaxConditionalUpdate
                && o.mutant.at.file == "src/products/products.service.ts"
                && o.mutant.what.contains("`stock:")
        })
        .collect();
    assert_eq!(
        matches.len(),
        1,
        "expected 1 mutant removing stock condition in reserve, got {matches:#?}"
    );
    let outcome = matches[0];
    assert_eq!(outcome.status, Status::Killed, "{outcome:#?}");
    assert!(
        outcome
            .killed_by
            .iter()
            .any(|e| e.promise == "promise/stock-never-negative"),
        "expected promise/stock-never-negative in {:?}",
        outcome.killed_by
    );
}

// ----- 4. Score tells a strong spec from a weak one -------------------------

#[test]
fn score_distinguishes_strong_spec_from_weak_and_missing_spec() {
    let dir = TempDir::new("mutate-e2e-wallet-spec");
    let app = dir.0.join("app");
    copy_project(&case_twin("09-wallet-close-deposit", "fixed"), &app);

    let strong = mutate::mutate_project(&app, &Options::default())
        .unwrap_or_else(|e| panic!("strong mutate_project: {e:?}"));
    let strong_target = strong
        .mutants
        .iter()
        .find(|o| {
            o.mutant.operator == Operator::RelaxConditionalUpdate
                && o.mutant.what.contains("`balance: 0`")
        })
        .expect("mutant removing `balance: 0`");
    let target_id = strong_target.id.clone();
    assert_eq!(strong_target.status, Status::Killed, "{strong_target:#?}");

    // Weak spec: drop `closed-wallet-is-empty`, keep `balance-never-negative`.
    let promises_path = app.join("anabasis.promises.ts");
    let text = fs::read_to_string(&promises_path).expect("read promises file");
    let kept: String = text
        .lines()
        .filter(|l| !l.contains("closed-wallet-is-empty"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(kept.contains("balance-never-negative"), "{kept}");
    fs::write(&promises_path, kept).expect("write weak promises");

    let weak = mutate::mutate_project(&app, &Options::default())
        .unwrap_or_else(|e| panic!("weak mutate_project: {e:?}"));
    let weak_target = weak
        .mutants
        .iter()
        .find(|o| o.id == target_id)
        .unwrap_or_else(|| panic!("same mutant id {target_id} missing in weak run"));
    assert_eq!(weak_target.status, Status::Survived, "{weak_target:#?}");
    assert!(
        !weak_target.covered_by.is_empty(),
        "survived mutant must have non-empty covered_by"
    );
    assert!(weak_target.killed_by.is_empty());

    let strong_score = strong.score.score.expect("strong score");
    let weak_score = weak.score.score.expect("weak score");
    assert!(
        weak_score < strong_score,
        "expected weak score ({weak_score}) < strong score ({strong_score})"
    );

    let rendered = mutate::render(&weak);
    let survived = survived_section(&rendered);
    assert!(
        survived.contains(&weak_target.mutant.at.to_string())
            && survived.contains(&weak_target.mutant.what),
        "expected survivor {} under Survived in:\n{rendered}",
        weak_target.id
    );

    // No promises file: `balance` is no longer in any model -> not_covered.
    fs::remove_file(&promises_path).expect("delete promises file");

    let none = mutate::mutate_project(&app, &Options::default())
        .unwrap_or_else(|e| panic!("no-promises mutate_project: {e:?}"));
    let none_target = none
        .mutants
        .iter()
        .find(|o| o.id == target_id)
        .unwrap_or_else(|| panic!("same mutant id {target_id} missing in no-promises run"));
    assert_eq!(none_target.status, Status::NotCovered, "{none_target:#?}");
    assert!(none_target.covered_by.is_empty());
    assert!(none_target.killed_by.is_empty());
}

// ----- 5. A project that already has findings -------------------------------

#[test]
fn existing_findings_kill_nothing_on_22_order_uuidv7_buggy() {
    assert_existing_findings_kill_nothing("22-order-uuidv7");
}

#[test]
fn existing_findings_kill_nothing_on_09_wallet_close_deposit_buggy() {
    assert_existing_findings_kill_nothing("09-wallet-close-deposit");
}

// ----- 6. No verdict is never a kill or a survivor, across the corpus -------

#[test]
fn every_corpus_fixed_twin_report_satisfies_invariants() {
    let projects = load(&cases_dir()).unwrap_or_else(|e| panic!("{e}"));
    let mut fixed_count = 0usize;
    let mut failures = Vec::new();

    for project in projects {
        if project.variant != Variant::Fixed {
            continue;
        }
        fixed_count += 1;
        let id = project.id();
        let report = match mutate::mutate_project(&project.dir, &Options::default()) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("{id}: mutate_project failed: {e:?}"));
                continue;
            }
        };

        let mut killed = 0usize;
        let mut survived = 0usize;
        let mut not_covered = 0usize;
        let mut not_modeled = 0usize;
        let mut invalid = 0usize;
        let mut unknown = 0usize;
        let mut seen_ids = BTreeSet::new();

        for o in &report.mutants {
            if !seen_ids.insert(o.id.clone()) {
                failures.push(format!("{id}: duplicate mutant id {}", o.id));
            }
            match o.status {
                Status::Killed => {
                    killed += 1;
                    if o.killed_by.is_empty() {
                        failures.push(format!("{id} {}: killed with empty killed_by", o.id));
                    }
                    if o.why.is_some() {
                        failures.push(format!("{id} {}: killed has why {:?}", o.id, o.why));
                    }
                }
                Status::Survived => {
                    survived += 1;
                    if o.covered_by.is_empty() {
                        failures.push(format!("{id} {}: survived with empty covered_by", o.id));
                    }
                    if !o.killed_by.is_empty() {
                        failures.push(format!("{id} {}: survived has killed_by", o.id));
                    }
                    if o.why.is_some() {
                        failures.push(format!("{id} {}: survived has why {:?}", o.id, o.why));
                    }
                }
                Status::NotCovered => {
                    not_covered += 1;
                    if !o.covered_by.is_empty() {
                        failures.push(format!("{id} {}: not_covered has covered_by", o.id));
                    }
                    if !o.killed_by.is_empty() {
                        failures.push(format!("{id} {}: not_covered has killed_by", o.id));
                    }
                    if o.why.is_some() {
                        failures.push(format!("{id} {}: not_covered has why {:?}", o.id, o.why));
                    }
                }
                Status::NotModeled => {
                    not_modeled += 1;
                    if o.why.as_deref().is_none_or(str::is_empty) {
                        failures.push(format!("{id} {}: not_modeled missing why", o.id));
                    }
                    if !o.killed_by.is_empty() {
                        failures.push(format!("{id} {}: not_modeled has killed_by", o.id));
                    }
                }
                Status::Invalid => {
                    invalid += 1;
                    failures.push(format!(
                        "{id} {}: fixed twin produced invalid mutant ({:?})",
                        o.id, o.why
                    ));
                    if o.why.as_deref().is_none_or(str::is_empty) {
                        failures.push(format!("{id} {}: invalid missing why", o.id));
                    }
                    if !o.killed_by.is_empty() {
                        failures.push(format!("{id} {}: invalid has killed_by", o.id));
                    }
                }
                Status::Unknown => {
                    unknown += 1;
                    if o.why.as_deref().is_none_or(str::is_empty) {
                        failures.push(format!("{id} {}: unknown missing why", o.id));
                    }
                    if !o.killed_by.is_empty() {
                        failures.push(format!("{id} {}: unknown has killed_by", o.id));
                    }
                }
            }
        }

        let s = &report.score;
        let total = killed + survived + not_covered + not_modeled + invalid + unknown;
        if s.mutants != report.mutants.len() || total != report.mutants.len() {
            failures.push(format!(
                "{id}: score.mutants={} total={total} len={}",
                s.mutants,
                report.mutants.len()
            ));
        }
        if (
            s.killed,
            s.survived,
            s.not_covered,
            s.not_modeled,
            s.invalid,
            s.unknown,
        ) != (killed, survived, not_covered, not_modeled, invalid, unknown)
        {
            failures.push(format!(
                "{id}: score counts {s:?} != counted ({killed}, {survived}, {not_covered}, {not_modeled}, {invalid}, {unknown})"
            ));
        }
        if s.invalid != 0 {
            failures.push(format!("{id}: score.invalid = {}", s.invalid));
        }
    }

    assert!(fixed_count > 0, "corpus has fixed twins");
    assert!(
        failures.is_empty(),
        "corpus invariant failures across {fixed_count} fixed twins:\n{}",
        failures.join("\n")
    );
}

#[test]
fn every_corpus_buggy_twin_has_zero_preexisting_false_kills_and_no_invalid_or_unknown() {
    let projects = load(&cases_dir()).unwrap_or_else(|e| panic!("{e}"));
    let mut buggy_count = 0usize;
    let mut failures = Vec::new();

    for project in projects {
        if project.variant != Variant::Buggy {
            continue;
        }
        buggy_count += 1;
        let id = project.id();
        let orig_report = match anabasis::check_project(&project.dir, Checker::everystate(), None) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("{id}: check_project failed: {e:?}"));
                continue;
            }
        };
        let orig_counts = {
            let mut m = std::collections::BTreeMap::<Kill, usize>::new();
            for e in baseline::entries(&orig_report, &[]) {
                *m.entry(finding_name(&Kill::from(e))).or_insert(0) += 1;
            }
            m
        };
        let report = match mutate::mutate_project(&project.dir, &Options::default()) {
            Ok(r) => r,
            Err(e) => {
                failures.push(format!("{id}: mutate_project failed: {e:?}"));
                continue;
            }
        };
        for o in &report.mutants {
            if matches!(o.status, Status::Invalid | Status::Unknown) {
                failures.push(format!("{id} {}: {:?} ({:?})", o.id, o.status, o.why));
            }
            if o.status == Status::Killed {
                if o.killed_by.is_empty() {
                    failures.push(format!("{id} {}: killed with empty killed_by", o.id));
                }
                let mut killed_counts = std::collections::BTreeMap::<Kill, usize>::new();
                for entry in &o.killed_by {
                    *killed_counts.entry(finding_name(entry)).or_insert(0) += 1;
                }
                let overlaps = killed_counts
                    .keys()
                    .any(|name| orig_counts.contains_key(name));
                if overlaps {
                    // When a mutant adds a second finding with the same baseline
                    // name as a pre-existing finding (e.g. a second unguarded
                    // write in the same function), verify the mutated project
                    // genuinely has `orig + killed` findings of that name.
                    let tmp = TempDir::new("mutate-buggy-overlap");
                    let app = tmp.0.join("app");
                    copy_project(&project.dir, &app);
                    let path = app.join(&o.mutant.at.file);
                    let src = fs::read_to_string(&path).expect("read buggy source");
                    fs::write(&path, o.mutant.apply(&src)).expect("write mutated source");
                    let m_report = anabasis::check_project(&app, Checker::everystate(), None)
                        .unwrap_or_else(|e| panic!("{id} {}: check_project failed: {e:?}", o.id));
                    let mut m_counts = std::collections::BTreeMap::<Kill, usize>::new();
                    for e in baseline::entries(&m_report, &[]) {
                        *m_counts.entry(finding_name(&Kill::from(e))).or_insert(0) += 1;
                    }
                    for (name, killed_n) in &killed_counts {
                        let orig_n = orig_counts.get(name).copied().unwrap_or(0);
                        let mut_n = m_counts.get(name).copied().unwrap_or(0);
                        if mut_n < orig_n + killed_n {
                            failures.push(format!(
                                "{id} {}: pre-existing false kill on {name:?} (orig={orig_n}, mutant={mut_n}, killed_by={killed_n})",
                                o.id
                            ));
                        }
                    }
                }
            }
        }
    }

    assert!(buggy_count > 0, "corpus has buggy twins");
    assert!(
        failures.is_empty(),
        "corpus buggy twin failures across {buggy_count} twins:\n{}",
        failures.join("\n")
    );
}

// ----- 7. The CLI command, with real mutants --------------------------------

#[test]
fn cli_mutate_on_20_order_cas_webhook_text_json_exit_and_filters() {
    let fixed = case_twin("20-order-cas-webhook", "fixed");
    let api = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    let expected_exit = Some(i32::from(api.exit_code()));

    // Default text output.
    let out = Command::new(BIN)
        .args(["mutate"])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(
        out.status.code(),
        expected_exit,
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.lines().any(|l| l.starts_with("Mutants: ")),
        "missing Mutants: line:\n{text}"
    );
    assert!(
        text.lines().any(|l| l.starts_with("Score: ")),
        "missing Score: line:\n{text}"
    );
    let killed_pos = text
        .find("\nKilled\n")
        .unwrap_or_else(|| panic!("missing Killed section:\n{text}"));
    let killed_section = &text[killed_pos..];
    assert!(
        killed_section.contains("src/orders/orders.service.ts:24:20  drop-status-guard"),
        "expected mutant under Killed:\n{killed_section}"
    );
    assert!(
        killed_section.contains("noticed by:"),
        "expected `noticed by:` under Killed:\n{killed_section}"
    );

    // JSON output: parses, `"mutate": 2`, same counts and exit status.
    let out = Command::new(BIN)
        .args(["mutate", "--format", "json"])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), expected_exit);
    let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(json["mutate"], mutate::VERSION);
    assert_eq!(json["score"]["mutants"], api.score.mutants);
    assert_eq!(json["score"]["killed"], api.score.killed);
    assert_eq!(json["score"]["survived"], api.score.survived);
    assert_eq!(json["score"]["not_covered"], api.score.not_covered);
    assert_eq!(json["score"]["not_modeled"], api.score.not_modeled);
    assert_eq!(json["score"]["invalid"], api.score.invalid);
    assert_eq!(json["score"]["unknown"], api.score.unknown);

    // `--operator drop-status-guard` runs only that operator (verified both on
    // 20-order-cas-webhook and on 09-wallet-close-deposit, which also has other
    // operators).
    let out = Command::new(BIN)
        .args([
            "mutate",
            "--format",
            "json",
            "--operator",
            "drop-status-guard",
        ])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), expected_exit);
    let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let mutants = json["mutants"].as_array().expect("mutants array");
    assert_eq!(mutants.len(), 1);
    assert!(
        mutants.iter().all(|m| m["operator"] == "drop-status-guard"),
        "{json}"
    );

    let wallet_fixed = case_twin("09-wallet-close-deposit", "fixed");
    let out = Command::new(BIN)
        .args([
            "mutate",
            "--format",
            "json",
            "--operator",
            "drop-status-guard",
        ])
        .arg(&wallet_fixed)
        .output()
        .expect("binary runs");
    assert!(
        matches!(out.status.code(), Some(0 | 1)),
        "unexpected exit {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let mutants = json["mutants"].as_array().expect("mutants array");
    assert!(!mutants.is_empty());
    assert!(
        mutants.iter().all(|m| m["operator"] == "drop-status-guard"),
        "expected only drop-status-guard mutants:\n{json}"
    );

    // `--entity Order` works and matches the API run.
    let out = Command::new(BIN)
        .args(["mutate", "--format", "json", "--entity", "Order"])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), expected_exit);
    let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(json["score"]["killed"], api.score.killed);

    // Unknown `--entity` exits 2.
    let out = Command::new(BIN)
        .args(["mutate", "--entity", "UnknownEntity"])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Order"), "expected Order in stderr: {err}");
}

// ----- 8. Pinned reports for two fixed twins --------------------------------

#[test]
fn pinned_report_09_wallet_close_deposit_fixed() {
    let fixed = case_twin("09-wallet-close-deposit", "fixed");
    let report = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    let got: Vec<(String, Status)> = report
        .mutants
        .into_iter()
        .map(|o| (o.id, o.status))
        .collect();
    assert_eq!(
        got,
        vec![
            (
                "drop-status-guard@src/wallets/wallets.service.ts:18:20".into(),
                Status::Killed
            ),
            (
                "drop-status-guard@src/wallets/wallets.service.ts:32:20".into(),
                Status::Survived
            ),
            (
                "relax-conditional-update@src/wallets/wallets.service.ts:32:49".into(),
                Status::Killed
            ),
            (
                "unwrap-transaction@src/wallets/wallets.service.ts:43:12".into(),
                Status::Survived
            ),
            (
                "drop-status-check@src/wallets/wallets.service.ts:45:7".into(),
                Status::Survived
            ),
            (
                "drop-status-guard@src/wallets/wallets.service.ts:54:22".into(),
                Status::Killed
            ),
            (
                "relax-conditional-update@src/wallets/wallets.service.ts:54:51".into(),
                Status::Killed
            ),
        ]
    );
}

#[test]
fn pinned_report_22_order_uuidv7_fixed() {
    let fixed = case_twin("22-order-uuidv7", "fixed");
    let report = mutate::mutate_project(&fixed, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    let got: Vec<(String, Status)> = report
        .mutants
        .into_iter()
        .map(|o| (o.id, o.status))
        .collect();
    // Unwrapping `$transaction` around `FOR UPDATE` leaves the lock outside any
    // transaction; the extractor marks that omission `exact: true` because
    // Postgres releases the lock when the statement ends, so `mutate` gives
    // those two mutants real verdicts (`Killed`, #164).
    assert_eq!(
        got,
        vec![
            (
                "unwrap-transaction@src/orders/orders.service.ts:16:12".into(),
                Status::Killed
            ),
            (
                "drop-row-lock@src/orders/orders.service.ts:17:7".into(),
                Status::Killed
            ),
            (
                "drop-status-check@src/orders/orders.service.ts:19:7".into(),
                Status::Killed
            ),
            (
                "unwrap-transaction@src/orders/orders.service.ts:28:12".into(),
                Status::Killed
            ),
            (
                "drop-row-lock@src/orders/orders.service.ts:29:7".into(),
                Status::Killed
            ),
            (
                "drop-status-check@src/orders/orders.service.ts:31:7".into(),
                Status::Killed
            ),
            (
                "drop-status-guard@src/webhooks/webhooks.controller.ts:25:37".into(),
                Status::Killed
            ),
            (
                "drop-status-guard@src/webhooks/webhooks.controller.ts:37:37".into(),
                Status::Killed
            ),
        ]
    );
}
