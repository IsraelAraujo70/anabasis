//! The score of a run and its text report (`docs/stryker.md`, "The
//! report").

use std::fmt::Write as _;

use super::{Outcome, Report, Score, Status};

/// Counts the statuses of `outcomes` and computes the overall and covered
/// mutation scores. A score is `None` when its denominator is zero.
pub(super) fn score(outcomes: &[Outcome]) -> Score {
    let mut killed = 0;
    let mut survived = 0;
    let mut not_covered = 0;
    let mut not_modeled = 0;
    let mut invalid = 0;
    let mut unknown = 0;
    for outcome in outcomes {
        match outcome.status {
            Status::Killed => killed += 1,
            Status::Survived => survived += 1,
            Status::NotCovered => not_covered += 1,
            Status::NotModeled => not_modeled += 1,
            Status::Invalid => invalid += 1,
            Status::Unknown => unknown += 1,
        }
    }
    let scored = killed + survived + not_covered;
    let covered = killed + survived;
    Score {
        mutants: outcomes.len(),
        killed,
        survived,
        not_covered,
        not_modeled,
        invalid,
        unknown,
        score: (scored > 0).then(|| killed as f64 / scored as f64),
        covered_score: (covered > 0).then(|| killed as f64 / covered as f64),
    }
}

/// The report for people: the counts, the score, the notes that say what
/// the score is of, then every mutant under its status, the undetected ones
/// first.
pub fn render(report: &Report) -> String {
    let mut out = String::new();
    let s = &report.score;
    let scored = s.killed + s.survived + s.not_covered;
    let covered = s.killed + s.survived;
    let _ = writeln!(
        out,
        "Mutants: {} ({} killed, {} survived, {} not covered; no verdict: {} not modeled, {} invalid, {} unknown)",
        s.mutants, s.killed, s.survived, s.not_covered, s.not_modeled, s.invalid, s.unknown
    );
    let _ = writeln!(
        out,
        "Score: {}; of the covered ones {}",
        format_ratio(s.score, s.killed, scored),
        format_ratio(s.covered_score, s.killed, covered)
    );
    if let Some(t) = &report.threshold {
        let verdict = match t.met {
            Some(true) => "met",
            Some(false) => "not met",
            None => "n/a (no scored mutants)",
        };
        let _ = writeln!(out, "Threshold: {:.1}% ({verdict})", t.min_score * 100.0);
    }

    // What the score is of comes with it, not after the list of mutants.
    for note in &report.notes {
        let _ = writeln!(out, "note: {note}");
    }

    let sections = [
        (
            Status::Survived,
            "Survived: every promise checked still holds with the mutation in place",
        ),
        (
            Status::NotCovered,
            "Not covered: no model changed (no promise reads this code)",
        ),
        (
            Status::NotModeled,
            "Not modeled: no verdict (code the extractor does not follow)",
        ),
        (
            Status::Invalid,
            "Invalid: no verdict (does not parse, extract, or typecheck)",
        ),
        (
            Status::Unknown,
            "Unknown: no verdict (over budget, a checker error, or a model left out)",
        ),
        (Status::Killed, "Killed"),
    ];

    for (status, heading) in sections {
        let items: Vec<&Outcome> = report
            .mutants
            .iter()
            .filter(|o| o.status == status)
            .collect();
        if items.is_empty() {
            continue;
        }
        out.push('\n');
        let _ = writeln!(out, "{heading}");
        for o in items {
            let _ = writeln!(out, "  {}  {}", o.mutant.at, o.mutant.operator.name());
            if !o.mutant.what.is_empty() {
                let _ = writeln!(out, "    {}", o.mutant.what);
            }
            match o.status {
                Status::Survived => {
                    let _ = writeln!(out, "    checked on: {}", o.covered_by.join(", "));
                }
                Status::Killed => {
                    let noticed = noticed_by(o);
                    let _ = writeln!(out, "    noticed by: {}", noticed.join(", "));
                }
                Status::NotModeled | Status::Invalid | Status::Unknown => {
                    if let Some(why) = &o.why {
                        let _ = writeln!(out, "    why: {why}");
                    }
                }
                Status::NotCovered => {}
            }
        }
    }

    out
}

fn format_ratio(ratio: Option<f64>, killed: usize, total: usize) -> String {
    match ratio {
        Some(v) => format!("{:.1}% ({killed} of {total})", v * 100.0),
        None => "n/a".into(),
    }
}

/// Unique `promise (Entity)` labels for a killed mutant, without the
/// `promise/` prefix on user promises (keeping `refinement/` on hand-written
/// refinement specs), in finding order.
fn noticed_by(outcome: &Outcome) -> Vec<String> {
    let mut labels = Vec::new();
    for entry in &outcome.killed_by {
        let name = entry
            .promise
            .strip_prefix("promise/")
            .unwrap_or(&entry.promise);
        let label = format!("{name} ({})", entry.entity);
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::check::RefinementViolationKind;
    use crate::ir::Loc;
    use crate::mutate::{Kill, Mutant, Operator, Original, VERSION};

    fn outcome(status: Status, line: u32, what: &str) -> Outcome {
        let mutant = Mutant {
            operator: Operator::RelaxConditionalUpdate,
            at: Loc {
                file: "src/wallets/wallets.service.ts".into(),
                line,
                column: 10,
            },
            what: what.into(),
            edits: Vec::new(),
        };
        Outcome {
            id: mutant.id(),
            mutant,
            status,
            covered_by: match status {
                Status::Survived => vec!["Wallet".into(), "Wallet: balance-never-negative".into()],
                Status::Killed => vec!["Wallet".into(), "Wallet: closed-wallet-is-empty".into()],
                _ => Vec::new(),
            },
            killed_by: match status {
                Status::Killed => vec![Kill {
                    promise: "promise/closed-wallet-is-empty".into(),
                    entity: "Wallet".into(),
                    file: Some("src/wallets/wallets.service.ts".into()),
                    function: Some("WalletsService.close".into()),
                    transition: None,
                    state: None,
                    dead: None,
                    kind: None,
                    property: None,
                    opaque: false,
                }],
                _ => Vec::new(),
            },
            why: match status {
                Status::NotModeled => {
                    Some("not covered by the extractor: src/a.ts:5:1: raw SQL".into())
                }
                Status::Invalid => Some("unexpected token".into()),
                Status::Unknown => Some("over budget: Wallet".into()),
                _ => None,
            },
        }
    }

    fn report_of(mutants: Vec<Outcome>, notes: Vec<String>) -> Report {
        Report {
            mutate: VERSION,
            checker: "everystate".into(),
            score: score(&mutants),
            threshold: None,
            original: Original {
                findings: 0,
                too_large: Vec::new(),
            },
            mutants,
            notes,
            no_verdict_exit: 3,
        }
    }

    #[test]
    fn zero_denominators_give_none_and_na() {
        let empty = report_of(Vec::new(), vec!["no mutant to check".into()]);
        assert_eq!(empty.score.score, None);
        assert_eq!(empty.score.covered_score, None);
        let text = render(&empty);
        assert!(
            text.contains("Score: n/a; of the covered ones n/a"),
            "{text}"
        );
        assert!(text.contains("note: no mutant to check"), "{text}");

        // Only no-verdict mutants: both denominators are still 0.
        let no_verdict = report_of(
            vec![
                outcome(Status::Invalid, 1, "bad"),
                outcome(Status::Unknown, 2, "over"),
            ],
            Vec::new(),
        );
        assert_eq!(no_verdict.score.score, None);
        assert_eq!(no_verdict.score.covered_score, None);
        assert!(render(&no_verdict).contains("Score: n/a; of the covered ones n/a"));

        // Only not_covered: overall score is 0.0%, covered_score is n/a.
        let only_uncovered =
            report_of(vec![outcome(Status::NotCovered, 3, "no model")], Vec::new());
        assert_eq!(only_uncovered.score.score, Some(0.0));
        assert_eq!(only_uncovered.score.covered_score, None);
        let text = render(&only_uncovered);
        assert!(
            text.contains("Score: 0.0% (0 of 1); of the covered ones n/a"),
            "{text}"
        );
    }

    #[test]
    fn render_orders_sections_and_lists_every_mutant_once() {
        // Put statuses in reverse order to prove render sorts by section order.
        let report = report_of(
            vec![
                outcome(Status::Killed, 60, "m-killed"),
                outcome(Status::Unknown, 50, "m-unknown"),
                outcome(Status::Invalid, 40, "m-invalid"),
                outcome(Status::NotModeled, 30, "m-not-modeled"),
                outcome(Status::NotCovered, 20, "m-not-covered"),
                outcome(Status::Survived, 10, "m-survived"),
            ],
            vec!["a final note".into()],
        );
        assert_eq!(report.score.mutants, 6);
        assert_eq!(report.score.score, Some(1.0 / 3.0));
        assert_eq!(report.score.covered_score, Some(0.5));

        let text = render(&report);
        assert!(
            text.starts_with(
                "Mutants: 6 (1 killed, 1 survived, 1 not covered; no verdict: 1 not modeled, 1 invalid, 1 unknown)\n\
                 Score: 33.3% (1 of 3); of the covered ones 50.0% (1 of 2)\n"
            ),
            "{text}"
        );

        // The note comes with the score, before any mutant.
        let headings = [
            "\nnote: a final note\n",
            "\nSurvived:",
            "\nNot covered:",
            "\nNot modeled:",
            "\nInvalid:",
            "\nUnknown:",
            "\nKilled\n",
        ];
        let mut prev = 0;
        for h in headings {
            let pos = text
                .find(h)
                .unwrap_or_else(|| panic!("missing {h:?} in:\n{text}"));
            assert!(
                pos >= prev,
                "heading {h:?} at {pos} came before previous {prev} in:\n{text}"
            );
            prev = pos;
        }

        for tag in [
            "m-survived",
            "m-not-covered",
            "m-not-modeled",
            "m-invalid",
            "m-unknown",
            "m-killed",
        ] {
            assert_eq!(text.matches(tag).count(), 1, "{tag} once in:\n{text}");
        }
        assert!(
            text.contains("    checked on: Wallet, Wallet: balance-never-negative\n"),
            "{text}"
        );
        assert!(
            text.contains("    noticed by: closed-wallet-is-empty (Wallet)\n"),
            "{text}"
        );
        assert!(
            !text.contains("promise/closed-wallet-is-empty"),
            "promise/ prefix must be stripped:\n{text}"
        );
        assert!(text.contains("    why: unexpected token\n"), "{text}");
        assert!(text.contains("    why: over budget: Wallet\n"), "{text}");
    }

    #[test]
    fn render_shows_threshold_line_when_configured() {
        let mut r = report_of(
            vec![
                outcome(Status::Killed, 10, "k"),
                outcome(Status::Survived, 20, "s"),
            ],
            Vec::new(),
        );
        r.threshold = Some(crate::mutate::Threshold::evaluate(50.0, &r.score));
        let text = render(&r);
        assert!(text.contains("Threshold: 50.0% (met)\n"), "{text}");

        r.threshold = Some(crate::mutate::Threshold::evaluate(80.0, &r.score));
        let text = render(&r);
        assert!(text.contains("Threshold: 80.0% (not met)\n"), "{text}");

        let mut empty = report_of(Vec::new(), Vec::new());
        empty.threshold = Some(crate::mutate::Threshold::evaluate(80.0, &empty.score));
        let text = render(&empty);
        assert!(
            text.contains("Threshold: 80.0% (n/a (no scored mutants))\n"),
            "{text}"
        );
    }

    #[test]
    fn render_keeps_refinement_prefix_in_noticed_by() {
        let mut o = outcome(Status::Killed, 42, "drops balance guard");
        o.covered_by = vec![
            "LedgerAccount".into(),
            "LedgerAccount: refinement/ledger-balance".into(),
        ];
        o.killed_by = vec![Kill {
            promise: "refinement/ledger-balance".into(),
            entity: "LedgerAccount".into(),
            file: Some("src/ledger.ts".into()),
            function: Some("closeAccount".into()),
            transition: None,
            state: None,
            dead: None,
            kind: Some(RefinementViolationKind::Invariant),
            property: Some("LedgerStrong!ClosedIsEmpty".into()),
            opaque: false,
        }];
        let text = render(&report_of(vec![o], Vec::new()));
        assert!(
            text.contains("    noticed by: refinement/ledger-balance (LedgerAccount)\n"),
            "{text}"
        );
    }
}
