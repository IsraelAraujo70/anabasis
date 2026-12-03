//! Integration tests for `anabasis mutate` runner, scoring, text report, and
//! CLI (`crates/anabasis/src/mutate/{run,report}.rs`, `main.rs`), using
//! hand-built mutants against real corpus twins.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use anabasis::baseline;
use anabasis::check::Checker;
use anabasis::ir::Loc;
use anabasis::mutate::{self, Edit, Mutant, Operator, Options, Status};
use common::{BIN, TempDir, case_twin, copy_project};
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
    let expected = baseline::entries(&buggy_report, &[]);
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

    // JSON format: parses cleanly, has `"mutate": 0`, says there is no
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
    assert_eq!(json["mutate"], 0);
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
        text.contains("note: only the selected operators ran (--operator): 1 mutant(s)"),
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
