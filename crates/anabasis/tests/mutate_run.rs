//! Integration tests for `anabasis mutate` runner, scoring, text report, and
//! CLI (`crates/anabasis/src/mutate/{run,report}.rs`, `main.rs`), using
//! hand-built mutants against real corpus twins.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use anabasis::baseline;
use anabasis::check::Checker;
use anabasis::check::report::{Finding, Promise, UserFinding};
use anabasis::ir::Loc;
use anabasis::mutate::{self, Edit, Mutant, Operator, Options, Status};
use common::{BIN, TempDir, case_twin, copy_fixture, copy_project, edit};
use serde_json::Value;

/// Computes 1-based `(line, column)` of byte offset `offset` in `text`.
fn line_col(text: &str, offset: usize) -> (u32, u32) {
    let prefix = &text[..offset];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32 + 1;
    let col = prefix
        .rsplit_once('\n')
        .map_or(prefix, |(_, tail)| tail)
        .chars()
        .count() as u32
        + 1;
    (line, col)
}

/// Builds a mutant that replaces the unique occurrence of `from` in `rel_file`
/// with `to`.
fn replace_mutant(
    project: &Path,
    rel_file: &str,
    operator: Operator,
    what: &str,
    from: &str,
    to: &str,
) -> Mutant {
    let path = project.join(rel_file);
    let source = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert_eq!(
        source.matches(from).count(),
        1,
        "`{from}` once in {}",
        path.display()
    );
    let start = source.find(from).expect("unique occurrence");
    let end = start + from.len();
    let (line, column) = line_col(&source, start);
    Mutant {
        operator,
        at: Loc {
            file: rel_file.into(),
            line,
            column,
        },
        what: what.into(),
        edits: vec![Edit {
            start,
            end,
            text: to.into(),
        }],
    }
}

/// Builds a mutant that blanks `snippet` with spaces (keeping line breaks).
fn blank_mutant(
    project: &Path,
    rel_file: &str,
    operator: Operator,
    what: &str,
    snippet: &str,
) -> Mutant {
    let spaces: String = snippet
        .chars()
        .map(|c| if c == '\n' { '\n' } else { ' ' })
        .collect();
    replace_mutant(project, rel_file, operator, what, snippet, &spaces)
}

#[test]
fn killed_mutant_has_the_buggy_twins_findings() {
    let fixed = case_twin("20-order-cas-webhook", "fixed");
    let buggy = case_twin("20-order-cas-webhook", "buggy");
    let mutant = blank_mutant(
        &fixed,
        "src/orders/orders.service.ts",
        Operator::DropStatusGuard,
        "removes `status: current.status` from the `where` of order.updateMany",
        ", status: current.status",
    );

    let report = mutate::check_mutants(&fixed, &Options::default(), vec![mutant])
        .unwrap_or_else(|e| panic!("{e:?}"));

    assert_eq!(report.mutate, mutate::VERSION);
    assert_eq!(report.checker, "everystate");
    assert_eq!(report.original.findings, 0);
    assert!(report.original.too_large.is_empty());
    assert_eq!(report.mutants.len(), 1);

    let outcome = &report.mutants[0];
    assert_eq!(outcome.status, Status::Killed);
    assert_eq!(outcome.covered_by, vec!["Order"]);
    assert!(outcome.why.is_none());

    let buggy_report = anabasis::check_project(&buggy, Checker::everystate(), None)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let expected: Vec<mutate::Kill> = baseline::entries(&buggy_report, &[])
        .into_iter()
        .map(mutate::Kill::from)
        .collect();
    assert!(!expected.is_empty());
    assert_eq!(outcome.killed_by, expected);

    assert_eq!(report.score.killed, 1);
    assert_eq!(report.score.score, Some(1.0));
    assert_eq!(report.score.covered_score, Some(1.0));
    assert_eq!(report.exit_code(), 0);
}

#[test]
fn survived_against_weak_spec_killed_by_strong_spec() {
    let dir = TempDir::new("mutate-wallet-spec");
    let app = dir.0.join("app");
    copy_project(&case_twin("09-wallet-close-deposit", "fixed"), &app);

    let make_mutant = || {
        blank_mutant(
            &app,
            "src/wallets/wallets.service.ts",
            Operator::RelaxConditionalUpdate,
            "removes `balance: 0` from the `where` of wallet.updateMany",
            ", balance: 0",
        )
    };

    // Strong spec: `closed-wallet-is-empty` catches the bug.
    let strong = mutate::check_mutants(&app, &Options::default(), vec![make_mutant()])
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(strong.mutants[0].status, Status::Killed);
    assert!(
        strong.mutants[0]
            .killed_by
            .iter()
            .any(|e| e.promise == "promise/closed-wallet-is-empty"),
        "{:?}",
        strong.mutants[0].killed_by
    );
    assert_eq!(strong.score.score, Some(1.0));
    assert_eq!(strong.score.covered_score, Some(1.0));
    assert_eq!(strong.exit_code(), 0);

    // Weak spec: delete `closed-wallet-is-empty`, keep `balance-never-negative`.
    let promises_path = app.join("anabasis.promises.ts");
    let text = fs::read_to_string(&promises_path).expect("promises file");
    let kept: String = text
        .lines()
        .filter(|l| !l.contains("closed-wallet-is-empty"))
        .map(|l| format!("{l}\n"))
        .collect();
    assert!(kept.contains("balance-never-negative"), "{kept}");
    fs::write(&promises_path, kept).expect("write weak promises");

    let weak = mutate::check_mutants(&app, &Options::default(), vec![make_mutant()])
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(weak.mutants[0].status, Status::Survived);
    assert!(
        !weak.mutants[0].covered_by.is_empty(),
        "expected covered_by to be non-empty"
    );
    assert!(weak.mutants[0].killed_by.is_empty());
    assert_eq!(weak.score.score, Some(0.0));
    assert_eq!(weak.score.covered_score, Some(0.0));
    assert_eq!(weak.exit_code(), 1);

    // No user promises: `balance` is no longer in any model -> not_covered.
    fs::remove_file(&promises_path).expect("delete promises file");

    let none = mutate::check_mutants(&app, &Options::default(), vec![make_mutant()])
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(none.mutants[0].status, Status::NotCovered);
    assert!(none.mutants[0].covered_by.is_empty());
    assert!(none.mutants[0].killed_by.is_empty());
    assert_eq!(none.score.score, Some(0.0));
    assert_eq!(none.score.covered_score, None);
    assert_eq!(none.exit_code(), 1);
}

#[test]
fn not_covered_when_edit_changes_no_model() {
    let fixed = case_twin("20-order-cas-webhook", "fixed");
    let mutant = replace_mutant(
        &fixed,
        "src/orders/orders.service.ts",
        Operator::RelaxConditionalUpdate,
        "changes exception wording",
        "it cannot become",
        "it must not become",
    );

    let report = mutate::check_mutants(&fixed, &Options::default(), vec![mutant])
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(report.mutants[0].status, Status::NotCovered);
    assert!(report.mutants[0].covered_by.is_empty());
    assert!(report.mutants[0].killed_by.is_empty());
    assert_eq!(report.score.not_covered, 1);
    assert_eq!(report.score.score, Some(0.0));
    assert_eq!(report.score.covered_score, None);
    assert_eq!(report.exit_code(), 1);
}

#[test]
fn invalid_is_never_killed() {
    let fixed = case_twin("20-order-cas-webhook", "fixed");
    // Drops both `{` (syntax error) and `, status: current.status` (which would
    // otherwise be killed).
    let mutant = replace_mutant(
        &fixed,
        "src/orders/orders.service.ts",
        Operator::DropStatusGuard,
        "breaks syntax while dropping status guard",
        "{ id, status: current.status }",
        "  id                         }",
    );

    let report = mutate::check_mutants(&fixed, &Options::default(), vec![mutant])
        .unwrap_or_else(|e| panic!("{e:?}"));
    let o = &report.mutants[0];
    assert_eq!(o.status, Status::Invalid);
    assert!(o.killed_by.is_empty());
    assert!(o.covered_by.is_empty());
    assert!(o.why.as_deref().is_some_and(|w| !w.is_empty()));
    assert_eq!(report.score.invalid, 1);
    assert_eq!(report.score.score, None);
    assert_eq!(report.exit_code(), 3);
}

#[test]
fn not_modeled_is_never_killed() {
    let fixed = case_twin("20-order-cas-webhook", "fixed");
    // Adding a spread after `status` makes the extractor model the write as
    // "any status" (uncovered), which violates `follows-transition-table`.
    let mutant = replace_mutant(
        &fixed,
        "src/orders/orders.service.ts",
        Operator::DropStatusGuard,
        "replaces guarded write with a spread the extractor cannot follow",
        "data: { status: to },",
        "data: { status: to, ...(current as object) },",
    );

    let report = mutate::check_mutants(&fixed, &Options::default(), vec![mutant])
        .unwrap_or_else(|e| panic!("{e:?}"));
    let o = &report.mutants[0];
    assert_eq!(o.status, Status::NotModeled);
    assert!(o.killed_by.is_empty());
    assert!(o.covered_by.is_empty());
    let why = o.why.as_deref().unwrap_or("");
    assert!(
        why.contains("src/orders/orders.service.ts:"),
        "why must name the uncovered entry's location: {why}"
    );
    assert_eq!(report.score.not_modeled, 1);
    assert_eq!(report.score.score, None);
    assert_eq!(report.exit_code(), 3);
}

#[test]
fn unknown_when_original_is_over_budget() {
    let dir = TempDir::new("mutate-budget");
    let app = dir.0.join("app");
    copy_project(&case_twin("20-order-cas-webhook", "fixed"), &app);
    let toml_path = app.join("anabasis.toml");
    let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
    toml.push_str("\n[check.budget]\nstates = 3\nexit = 7\n");
    fs::write(&toml_path, toml).expect("write tight budget");

    let mutant = blank_mutant(
        &app,
        "src/orders/orders.service.ts",
        Operator::DropStatusGuard,
        "removes `status: current.status` from the `where` of order.updateMany",
        ", status: current.status",
    );

    let report = mutate::check_mutants(&app, &Options::default(), vec![mutant])
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(report.original.too_large, vec!["Order"]);
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("Order") && n.contains("--entity")),
        "expected over-budget note naming Order and --entity: {:?}",
        report.notes
    );
    let o = &report.mutants[0];
    assert_eq!(o.status, Status::Unknown);
    assert!(o.killed_by.is_empty());
    assert!(
        o.why.as_deref().is_some_and(|w| w.contains("Order")),
        "{:?}",
        o.why
    );
    assert_eq!(report.no_verdict_exit, 7);
    assert_eq!(report.exit_code(), 7);
}

/// One model of three is over its budget on the original. A mutant that
/// changes another model keeps its verdict: the large model is checked
/// again for every mutant, and that says nothing of what the mutant changed.
#[test]
fn a_model_over_its_budget_does_not_take_the_verdict_of_a_mutant_of_another_model() {
    let dir = TempDir::new("mutate-other-model-over-budget");
    let app = dir.0.join("app");
    copy_project(&case_twin("33-job-queue-paused", "fixed"), &app);
    let toml_path = app.join("anabasis.toml");
    let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
    toml.push_str("\n[check.budget]\nstates = 5\n");
    fs::write(&toml_path, toml).expect("write the budget");

    // The status a job is created with, written out: the IR of `enqueue`
    // changes, what it does does not, and only Job's model reads it.
    let mutant = replace_mutant(
        &app,
        "src/jobs/jobs.service.ts",
        Operator::DropStatusGuard,
        "writes the default status of a new job",
        "data: { queueId, payload }",
        "data: { queueId, payload, status: JobStatus.PENDING }",
    );
    let report = mutate::check_mutants(&app, &Options::default(), vec![mutant])
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(
        report.original.too_large,
        vec!["Queue: paused-queue-runs-nothing"]
    );
    let o = &report.mutants[0];
    assert_eq!(o.covered_by, vec!["Job"], "{o:#?}");
    assert_eq!(o.status, Status::Survived, "{o:#?}");
    assert_eq!(report.score.score, Some(0.0));
    assert_eq!(report.exit_code(), 1);
}

#[test]
fn a_finding_the_original_already_has_kills_nothing() {
    let buggy = case_twin("09-wallet-close-deposit", "buggy");
    let rel = "src/wallets/wallets.service.ts";
    let source = fs::read_to_string(buggy.join(rel)).expect("wallets service");
    // Unwrap `close`'s `$transaction`: changes the model (`Wallet` and
    // `Wallet: closed-wallet-is-empty`), while its findings stay identical to
    // the buggy twin's original findings.
    let prefix = "this.prisma.$transaction";
    let start1 = source.find(prefix).expect("transaction call");
    let end1 = start1 + prefix.len();
    let close_end = source[end1..]
        .find("\n    });")
        .map(|i| end1 + i + "\n    }".len())
        .expect("transaction close");
    let (line, column) = line_col(&source, start1);
    let mutant = Mutant {
        operator: Operator::UnwrapTransaction,
        at: Loc {
            file: rel.into(),
            line,
            column,
        },
        what: "unwraps `this.prisma.$transaction` around `close`".into(),
        edits: vec![
            Edit {
                start: start1,
                end: end1,
                text: " ".repeat(prefix.len()),
            },
            Edit {
                start: close_end,
                end: close_end + 1,
                text: ")(this.prisma)".into(),
            },
        ],
    };

    let report = mutate::check_mutants(&buggy, &Options::default(), vec![mutant])
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(
        report.original.findings > 0,
        "buggy twin must have original findings"
    );
    let o = &report.mutants[0];
    assert_eq!(o.status, Status::Survived);
    assert!(!o.covered_by.is_empty());
    assert!(o.killed_by.is_empty());
    assert_eq!(report.score.killed, 0);
    assert_eq!(report.score.survived, 1);
    assert_eq!(report.exit_code(), 1);
}

#[test]
fn bad_edits_are_invalid_without_panicking() {
    let fixed = case_twin("20-order-cas-webhook", "fixed");
    let rel = "src/orders/orders.service.ts";
    let make = |what: &str, edits: Vec<Edit>| Mutant {
        operator: Operator::DropStatusGuard,
        at: Loc {
            file: rel.into(),
            line: 1,
            column: 1,
        },
        what: what.into(),
        edits,
    };

    let mutants = vec![
        make(
            "out of range",
            vec![Edit {
                start: 0,
                end: 999_999,
                text: String::new(),
            }],
        ),
        make(
            "overlapping",
            vec![
                Edit {
                    start: 0,
                    end: 10,
                    text: String::new(),
                },
                Edit {
                    start: 5,
                    end: 15,
                    text: String::new(),
                },
            ],
        ),
        make(
            "out of order",
            vec![
                Edit {
                    start: 20,
                    end: 25,
                    text: String::new(),
                },
                Edit {
                    start: 5,
                    end: 10,
                    text: String::new(),
                },
            ],
        ),
    ];

    let report = mutate::check_mutants(&fixed, &Options::default(), mutants)
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(report.mutants.len(), 3);
    for o in &report.mutants {
        assert_eq!(o.status, Status::Invalid, "{o:?}");
        assert!(o.why.is_some());
    }
    assert_eq!(report.score.invalid, 3);
    assert_eq!(report.score.score, None);
    assert_eq!(report.exit_code(), 3);
}

#[test]
fn cli_mutate_formats_and_validates_flags() {
    let fixed = case_twin("20-order-cas-webhook", "fixed");

    // JSON format: parses cleanly, has `"mutate": 2`, says there is no
    // mutant and that other operators were left out, and exits 0: this twin
    // takes no lock.
    let out = Command::new(BIN)
        .args(["mutate", "--format", "json", "--operator", "drop-row-lock"])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(json["mutate"], mutate::VERSION);
    assert_eq!(json["checker"], "everystate");
    assert!(json["score"]["score"].is_null());
    assert!(json["score"]["covered_score"].is_null());
    let notes = json["notes"].as_array().expect("notes array");
    for part in ["no mutant to check", "only the selected operators ran"] {
        assert!(
            notes
                .iter()
                .any(|n| n.as_str().is_some_and(|s| s.contains(part))),
            "expected a note with {part:?}: {json}"
        );
    }

    // Default text format.
    let out = Command::new(BIN)
        .args(["mutate", "--operator", "drop-row-lock"])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(0));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("Mutants: 0"), "{text}");
    assert!(
        text.contains("Score: n/a; of the covered ones n/a"),
        "{text}"
    );
    assert!(text.contains("note: no mutant to check"), "{text}");
    assert!(
        text.contains("note: only the selected operators ran (--operator): 2 mutant(s)"),
        "{text}"
    );

    // Unknown --operator exits 2 and names every valid operator.
    let out = Command::new(BIN)
        .args(["mutate", "--operator", "not-an-operator"])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    for op in Operator::ALL {
        assert!(
            err.contains(op.name()),
            "expected valid operator `{}` in stderr: {err}",
            op.name()
        );
    }

    // Unknown --entity exits 2 and names the project's entities.
    let out = Command::new(BIN)
        .args(["mutate", "--entity", "Refund"])
        .arg(&fixed)
        .output()
        .expect("binary runs");
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("Order"), "expected Order in stderr: {err}");
}

/// Compact havoc-step findings (`Finding::Havoc`, `UserFinding::Havoc` in check
/// report v10, #143) are compared per place in `mutate`, just like ordinary
/// findings: pre-existing havoc places neither kill a mutant nor leak into
/// `killed_by`, and a place that moves from `Finding::Havoc` on the original
/// to `Finding::Write` on the mutant matches its original per-place entries.
#[test]
fn havoc_findings_compare_per_place_and_across_havoc_write_boundary() {
    let dir = TempDir::new("mutate-havoc-places");
    let app = dir.0.join("app");
    copy_fixture("havoc-places", &app);

    let orig_report = anabasis::check_project(&app, Checker::everystate(), None)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let has_builtin_havoc = orig_report.entities.iter().any(|e| {
        e.promises.iter().any(|p| {
            p.findings
                .iter()
                .any(|f| matches!(f, Finding::Havoc { places, .. } if places.len() >= 2))
        })
    });
    assert!(
        has_builtin_havoc,
        "fixture must emit a multi-place Finding::Havoc"
    );
    let has_user_havoc = orig_report.promises.iter().any(|p| {
        p.findings
            .iter()
            .any(|f| matches!(f, UserFinding::Havoc { places, .. } if places.len() >= 2))
    });
    assert!(
        has_user_havoc,
        "fixture must emit a multi-place UserFinding::Havoc"
    );
    let orig_entries = baseline::entries(&orig_report, &[]);

    let rel = "src/bookings.controller.ts";
    // Changes Booking's model without adding any violation: every pre-existing
    // Finding::Havoc and UserFinding::Havoc place must cancel out -> Survived.
    let harmless = replace_mutant(
        &app,
        rel,
        Operator::DropStatusGuard,
        "writes the default status on create",
        "data: { amount: 0 }",
        "data: { amount: 0, status: 'DRAFT' }",
    );
    // Drops the status guard on `confirm`: killed only by BookingsController.confirm,
    // with zero pre-existing havoc places leaking into killed_by.
    let confirm_drop = replace_mutant(
        &app,
        rel,
        Operator::DropStatusGuard,
        "removes `status: 'DRAFT'` from confirm",
        "where: { id, status: 'DRAFT' },\n      data: { status: 'DONE' },",
        "where: { id                  },\n      data: { status: 'DONE' },",
    );

    let report = mutate::check_mutants(&app, &Options::default(), vec![harmless, confirm_drop])
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert_eq!(
        report.original.findings,
        orig_entries.len(),
        "original.findings must count every expanded per-place havoc finding"
    );

    let o_harmless = &report.mutants[0];
    assert_eq!(o_harmless.status, Status::Survived, "{o_harmless:#?}");
    assert!(
        o_harmless.covered_by.iter().any(|s| s == "Booking"),
        "{o_harmless:#?}"
    );
    assert!(o_harmless.killed_by.is_empty(), "{o_harmless:#?}");

    let o_confirm = &report.mutants[1];
    assert_eq!(o_confirm.status, Status::Killed, "{o_confirm:#?}");
    assert!(!o_confirm.killed_by.is_empty(), "{o_confirm:#?}");
    assert!(
        o_confirm
            .killed_by
            .iter()
            .all(|e| !e.opaque && e.function.as_deref() == Some("BookingsController.confirm")),
        "pre-existing havoc places must not leak into killed_by: {:#?}",
        o_confirm.killed_by
    );

    // Part 2: `closeWithParent` starts guarded (`where: { id, status: 'DRAFT' }`),
    // so on `terminal-is-final` it sits inside `Finding::Havoc.places`.
    // Dropping that guard moves `closeWithParent` out of `Finding::Havoc` into
    // `Finding::Write` on `terminal-is-final` (with the same 4 transitions).
    // Per-place comparison must cancel all 4 transitions across that boundary,
    // yielding `Survived` (no spurious new or opaque findings).
    let close_is_write_on_unguarded = orig_report.entities.iter().any(|e| {
        e.promises
            .iter()
            .filter(|p| p.promise == Promise::TerminalIsFinal)
            .any(|p| {
                p.findings.iter().any(|f| {
                    matches!(
                        f,
                        Finding::Write { function, .. }
                            if function.as_deref() == Some("BookingsController.closeWithParent")
                    )
                })
            })
    });
    assert!(
        close_is_write_on_unguarded,
        "unguarded closeWithParent must be a Finding::Write on terminal-is-final"
    );

    let dir2 = TempDir::new("mutate-havoc-boundary");
    let app2 = dir2.0.join("app");
    copy_fixture("havoc-places", &app2);
    edit(
        &app2.join(rel),
        "closeWithParent(@Param('id') id: string) {\n    return this.prisma.booking.update({\n      where: { id },",
        "closeWithParent(@Param('id') id: string) {\n    return this.prisma.booking.update({\n      where: { id, status: 'DRAFT' },",
    );

    let guarded_report = anabasis::check_project(&app2, Checker::everystate(), None)
        .unwrap_or_else(|e| panic!("{e:?}"));
    let close_in_havoc = guarded_report.entities.iter().any(|e| {
        e.promises
            .iter()
            .filter(|p| p.promise == Promise::TerminalIsFinal)
            .any(|p| {
                p.findings.iter().any(|f| {
                    matches!(
                        f,
                        Finding::Havoc { places, .. }
                            if places.iter().any(|pl| pl.function.as_deref() == Some("BookingsController.closeWithParent"))
                    )
                })
            })
    });
    assert!(
        close_in_havoc,
        "guarded closeWithParent must sit inside Finding::Havoc on terminal-is-final"
    );

    let drop_close_guard = replace_mutant(
        &app2,
        rel,
        Operator::DropStatusGuard,
        "removes `status: 'DRAFT'` from closeWithParent",
        "closeWithParent(@Param('id') id: string) {\n    return this.prisma.booking.update({\n      where: { id, status: 'DRAFT' },",
        "closeWithParent(@Param('id') id: string) {\n    return this.prisma.booking.update({\n      where: { id                  },",
    );
    let boundary = mutate::check_mutants(&app2, &Options::default(), vec![drop_close_guard])
        .unwrap_or_else(|e| panic!("{e:?}"));
    let o_boundary = &boundary.mutants[0];
    assert_eq!(o_boundary.status, Status::Survived, "{o_boundary:#?}");
    assert!(
        o_boundary.covered_by.iter().any(|s| s == "Booking"),
        "{o_boundary:#?}"
    );
    assert!(o_boundary.killed_by.is_empty(), "{o_boundary:#?}");
    assert!(o_boundary.why.is_none(), "{o_boundary:#?}");
}

#[test]
fn configured_wrapper_unwrapped_is_killed() {
    let dir = TempDir::new("mutate-configured-wrapper");
    let app = dir.0.join("app");
    copy_project(&case_twin("41-payment-failed-refunded", "fixed"), &app);

    let toml_path = app.join("anabasis.toml");
    let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
    toml.push_str("\n[transactions]\nwrappers = [\"runTransaction\"]\n");
    fs::write(&toml_path, toml).expect("write wrappers config");

    let tx_helper = app.join("src/payments/tx.ts");
    fs::write(
        &tx_helper,
        "import type { Prisma } from '../generated/prisma/client.js';\n\
         import type { PrismaService } from '../prisma/prisma.service.js';\n\
         export function runTransaction<T>(prisma: PrismaService, work: (tx: Prisma.TransactionClient) => Promise<T>): Promise<T> {\n\
           return prisma.$transaction(work);\n\
         }\n",
    )
    .expect("write tx helper");

    let svc = app.join("src/payments/payments.service.ts");
    edit(
        &svc,
        "import { PrismaService } from '../prisma/prisma.service.js';",
        "import { PrismaService } from '../prisma/prisma.service.js';\nimport { runTransaction } from './tx.js';",
    );
    edit(
        &svc,
        "return this.prisma.$transaction(async (tx) => {",
        "return runTransaction(this.prisma, async (tx) => {",
    );

    let report = mutate::mutate_project(
        &app,
        &Options {
            operators: vec![Operator::UnwrapTransaction],
            ..Options::default()
        },
    )
    .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));

    let unwraps: Vec<&mutate::Outcome> = report
        .mutants
        .iter()
        .filter(|o| o.mutant.at.file == "src/payments/payments.service.ts")
        .collect();
    assert_eq!(unwraps.len(), 1, "{unwraps:#?}");
    assert_eq!(unwraps[0].status, Status::Killed, "{unwraps:#?}");
    assert!(
        unwraps[0]
            .killed_by
            .iter()
            .any(|e| e.promise == "promise/failed-payment-is-refunded"),
        "{:#?}",
        unwraps[0].killed_by
    );
}

#[test]
fn mixed_over_budget_entity_skips_over_budget_slice_and_still_kills_via_under_budget_promise() {
    let dir = TempDir::new("mutate-mixed-over-budget");
    let app = dir.0.join("app");
    fs::create_dir_all(app.join("prisma")).expect("prisma dir");
    fs::create_dir_all(app.join("src/orders")).expect("src dir");
    fs::write(
        app.join("prisma/schema.prisma"),
        "datasource db {\n\
           provider = \"postgresql\"\n\
         }\n\
         enum OrderStatus {\n\
           PENDING\n\
           PAID\n\
           SHIPPED\n\
           CANCELLED\n\
         }\n\
         model Order {\n\
           id     String      @id\n\
           status OrderStatus @default(PENDING)\n\
           amount Int         @default(0)\n\
         }\n",
    )
    .expect("schema");
    fs::write(
        app.join("anabasis.toml"),
        "[entities.Order]\nterminal = [\"SHIPPED\", \"CANCELLED\"]\n\n\
         [check.budget]\nstates = 8\n",
    )
    .expect("toml");
    fs::write(
        app.join("anabasis.promises.ts"),
        "import type { Order } from '@prisma/client';\n\
         import { promise } from './anabasis.js';\n\
         promise<Order>('amount-non-negative', (o) => o.amount >= 0);\n",
    )
    .expect("promises");
    fs::write(
        app.join("src/orders/orders.controller.ts"),
        "import { Controller, Post, Param } from '@nestjs/common';\n\
         import { PrismaClient } from '@prisma/client';\n\
         @Controller('orders')\n\
         export class OrdersController {\n\
           constructor(private readonly prisma: PrismaClient) {}\n\
           @Post(':id/pay')\n\
           async pay(@Param('id') id: string) {\n\
             const o = await this.prisma.order.findUnique({ where: { id } });\n\
             if (!o || o.status !== 'PENDING') return;\n\
             await this.prisma.order.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'PAID' } });\n\
           }\n\
           @Post(':id/ship')\n\
           async ship(@Param('id') id: string) {\n\
             const o = await this.prisma.order.findUnique({ where: { id } });\n\
             if (!o || o.status !== 'PAID') return;\n\
             await this.prisma.order.updateMany({ where: { id, status: 'PAID' }, data: { status: 'SHIPPED' } });\n\
           }\n\
           @Post(':id/cancel')\n\
           async cancel(@Param('id') id: string) {\n\
             const o = await this.prisma.order.findUnique({ where: { id } });\n\
             if (!o || o.status !== 'PENDING') return;\n\
             await this.prisma.order.updateMany({ where: { id, status: 'PENDING' }, data: { status: 'CANCELLED' } });\n\
           }\n\
           @Post(':id/debit')\n\
           async debit(@Param('id') id: string) {\n\
             await this.prisma.order.updateMany({ where: { id, amount: { gte: 1 } }, data: { amount: { decrement: 1 } } });\n\
           }\n\
         }\n",
    )
    .expect("controller");

    let report = mutate::mutate_project(&app, &Options::default())
        .unwrap_or_else(|e| panic!("mutate_project: {e:?}"));
    // Built-in `Order` is over budget while user promise `Order: amount-non-negative` fits.
    assert_eq!(report.original.too_large, vec!["Order"]);

    let mut saw_killed = false;
    let mut saw_unknown = false;
    for o in &report.mutants {
        assert_ne!(o.status, Status::Invalid, "{o:#?}");
        for entry in &o.killed_by {
            assert!(
                entry.promise.starts_with("promise/"),
                "mutant {} must not be killed by over-budget built-in slice: {entry:#?}",
                o.id
            );
        }
        match o.status {
            Status::Killed => {
                saw_killed = true;
                assert!(
                    o.killed_by
                        .iter()
                        .any(|e| e.promise == "promise/amount-non-negative"),
                    "{o:#?}"
                );
            }
            Status::Unknown => {
                saw_unknown = true;
                assert!(
                    o.why
                        .as_deref()
                        .is_some_and(|w| w.contains("over budget: Order")),
                    "{o:#?}"
                );
            }
            other => panic!("unexpected status {other:?} on {o:#?}"),
        }
    }
    assert!(saw_killed, "expected at least one Killed mutant");
    assert!(saw_unknown, "expected at least one Unknown mutant");
}

#[test]
fn entity_scoped_unread_ir_change_is_not_covered_while_excluded_entity_stays_unknown() {
    let dir = TempDir::new("mutate-entity-unread-ir");
    let app = dir.0.join("app");
    copy_fixture("two-entities", &app);

    // Add a third model `Stock` with NO status enum and a user promise on
    // `units`, plus a controller method that only writes an untracked field
    // (`label`) on `Stock` after reading `Stock`: mutating that method changes
    // the IR (`loaded.ir != orig_ir`), changes NO slice of `Stock` (since
    // `Stock: stock-non-negative` only tracks `units`), and cannot affect
    // unselected `Invoice` or `Order`.
    let schema = app.join("prisma/schema.prisma");
    let mut s = fs::read_to_string(&schema).expect("schema");
    s.push_str(
        "\nmodel Stock {\n  id String @id\n  units Int @default(0)\n  label String @default(\"\")\n}\n",
    );
    fs::write(&schema, s).expect("write schema");
    fs::write(
        app.join("anabasis.promises.ts"),
        "import type { Stock } from '@prisma/client';\n\
         import { promise } from './anabasis.js';\n\
         promise<Stock>('stock-non-negative', (s) => s.units >= 0);\n",
    )
    .expect("write promises");
    fs::write(
        app.join("src/stock.controller.ts"),
        "import { Controller, Param, Post } from '@nestjs/common';\n\
         import { PrismaService } from './prisma.service.js';\n\
         @Controller('stock')\n\
         export class StockController {\n\
           constructor(private readonly prisma: PrismaService) {}\n\
           @Post(':id/take')\n\
           take(@Param('id') id: string) {\n\
             return this.prisma.stock.updateMany({\n\
               where: { id, units: { gte: 1 } },\n\
               data: { units: { decrement: 1 } },\n\
             });\n\
           }\n\
           @Post(':id/inspect')\n\
           async inspect(@Param('id') id: string) {\n\
             const row = await this.prisma.stock.findUnique({ where: { id } });\n\
             if (!row) return;\n\
             return this.prisma.stock.updateMany({\n\
               where: { id, units: { gte: 1 } },\n\
               data: { label: 'seen' },\n\
             });\n\
           }\n\
         }\n",
    )
    .expect("write stock controller");

    // 1. Mutating `units: { gte: 1 }` in `inspect` (which only writes `label`,
    //    not `units`) changes the IR (`StockController.inspect`'s `Write.matches`
    //    differs!), changes NO slice of `Stock`, and cannot affect unselected
    //    `Order` or `Invoice` -> MUST be `NotCovered`, not `Unknown`!
    let orig_ir = anabasis::extract(&app).expect("orig ir");
    let unread_ir_mutant = replace_mutant(
        &app,
        "src/stock.controller.ts",
        Operator::RelaxConditionalUpdate,
        "removes `units: { gte: 1 }` from label-only updateMany",
        "where: { id, units: { gte: 1 } },\ndata: { label: 'seen' },",
        "where: { id                    },\ndata: { label: 'seen' },",
    );
    // Sanity check: confirm this mutant genuinely changes the IR!
    let stock_src = fs::read_to_string(app.join("src/stock.controller.ts")).expect("src");
    let mutated_dir = TempDir::new("mutate-entity-unread-ir-check");
    copy_project(&app, &mutated_dir.0);
    fs::write(
        mutated_dir.0.join("src/stock.controller.ts"),
        unread_ir_mutant.apply(&stock_src),
    )
    .expect("write mutated");
    let mut_ir = anabasis::extract(&mutated_dir.0).expect("mut ir");
    assert_ne!(
        orig_ir, mut_ir,
        "test premise: mutant must change the IR so same_ir does not short-circuit"
    );

    // 2. Mutating unselected `Invoice` CAN be read by `Invoice` -> `Unknown`.
    let invoice_mutant = blank_mutant(
        &app,
        "src/invoices.controller.ts",
        Operator::DropStatusGuard,
        "removes `status: 'DRAFT'` from invoice.updateMany",
        ", status: 'DRAFT'",
    );
    // 3. Mutating selected `Stock`'s `take` guard -> `Killed`.
    let stock_mutant = replace_mutant(
        &app,
        "src/stock.controller.ts",
        Operator::RelaxConditionalUpdate,
        "removes `units: { gte: 1 }` from take",
        "where: { id, units: { gte: 1 } },\ndata: { units: { decrement: 1 } },",
        "where: { id                    },\ndata: { units: { decrement: 1 } },",
    );

    let opts = Options {
        entities: vec!["Stock".into()],
        ..Options::default()
    };
    let report = mutate::check_mutants(
        &app,
        &opts,
        vec![unread_ir_mutant, invoice_mutant, stock_mutant],
    )
    .unwrap_or_else(|e| panic!("check_mutants: {e:?}"));

    assert_eq!(
        report.mutants[0].status,
        Status::NotCovered,
        "{:#?}",
        report.mutants[0]
    );
    assert_eq!(
        report.mutants[1].status,
        Status::Unknown,
        "{:#?}",
        report.mutants[1]
    );
    assert!(
        report.mutants[1]
            .why
            .as_deref()
            .is_some_and(|w| w.contains("--entity")),
        "{:#?}",
        report.mutants[1]
    );
    assert_eq!(
        report.mutants[2].status,
        Status::Killed,
        "{:#?}",
        report.mutants[2]
    );
}
