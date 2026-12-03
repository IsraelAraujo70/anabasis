//! Checks each mutant against the original and gives it a status
//! (`docs/stryker.md`, "Statuses and the score").

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use miette::Report as Error;

use crate::baseline::{self, Entry};
use crate::check::{self, Verdict};
use crate::ir::{Ir, Uncovered};

use super::{Edit, Mutant, Original, Outcome, Report, Status, VERSION, report};

/// What the unmutated original project had, against which every mutant is
/// judged.
struct OriginalState {
    /// How many findings it has of each name ([`finding_name`]): a second
    /// finding with a name it has once is new, as for the baseline.
    findings: BTreeMap<Entry, usize>,
    too_large: BTreeSet<String>,
    uncovered: BTreeMap<(String, String), usize>,
    havoc_calls: usize,
    /// Only the models of some entities are checked (`--entity`).
    scoped: bool,
}

/// What running `check_since_of` on a mutant produced.
struct Checked {
    /// Slices that differ from the original's (`Incremental::changed`).
    changed: Vec<String>,
    /// Slices that went over their budget in the mutant's report.
    too_large: BTreeSet<String>,
    /// Finding names in the mutant's report (`baseline::entries`).
    findings: Vec<Entry>,
}

/// What was observed when preparing, extracting, and checking one mutant.
enum Observed {
    /// Reading, validating edits, parsing, or extracting the mutant failed.
    LoadErr(String),
    /// The mutant extracted; `check` is `None` when the checker was skipped
    /// (already `not_modeled`, or the IR did not change), or the result of
    /// `check_since_of`.
    Extracted {
        uncovered: Vec<Uncovered>,
        havoc_calls: usize,
        /// The mutant's IR is the original's: no model at all can differ.
        same_ir: bool,
        check: Option<Result<Checked, String>>,
    },
}

/// The pure verdict for one mutant.
#[derive(Debug, PartialEq, Eq)]
struct Decision {
    status: Status,
    covered_by: Vec<String>,
    killed_by: Vec<Entry>,
    why: Option<String>,
}

/// The report of `mutants` on the project at `dir`, checking only the
/// models of `entities` (all when empty).
pub(super) fn run(dir: &Path, entities: &[String], mutants: Vec<Mutant>) -> Result<Report, Error> {
    let original = crate::load(dir)?;
    crate::validate_entities(&original.ir, entities)?;
    let opts = crate::options(check::Checker::everystate(), &original.config, None)?;
    let keep = |entity: &str| entities.is_empty() || entities.iter().any(|n| n == entity);

    let mut orig_inc =
        check::check_since_of(&original.ir, &opts, &check::Baseline::default(), &keep)?;
    original.functions.annotate(&mut orig_inc.report);

    let orig_entries = baseline::entries(&orig_inc.report, &[]);
    let orig_too_large = too_large_slices(&orig_inc.report);
    let orig_state = OriginalState {
        findings: counted(orig_entries.iter().map(finding_name)),
        too_large: orig_too_large.iter().cloned().collect(),
        uncovered: uncovered_multiset(&original.ir.uncovered),
        havoc_calls: original.calls.havoc,
        scoped: !entities.is_empty(),
    };

    // Mutants run one after the other: each check already uses the cores.
    let mut outcomes = Vec::with_capacity(mutants.len());
    for mutant in mutants {
        let obs = observe(
            dir,
            &mutant,
            &opts,
            &orig_state,
            &original.ir,
            &orig_inc.baseline,
            &keep,
        );
        let decision = decide(&orig_state, obs);
        outcomes.push(Outcome {
            id: mutant.id(),
            mutant,
            status: decision.status,
            covered_by: decision.covered_by,
            killed_by: decision.killed_by,
            why: decision.why,
        });
    }

    let mut notes = Vec::new();
    if !entities.is_empty() {
        notes.push(format!(
            "only the models of {} were checked (--entity): a mutant that survives here may be noticed by a model left out, one that changes the IR and none of these models has no verdict, and the score is of these models alone",
            entities.join(", ")
        ));
    }
    if !orig_too_large.is_empty() {
        notes.push(format!(
            "on the original project, {} went over budget (`[check.budget]` in anabasis.toml): a mutant that changes one of these models and is not killed elsewhere has no verdict (unknown), and a model that could not even be built within the budget counts as changed by every mutant that changes the IR; raise the budget, or pass `--entity` to leave a model out",
            orig_too_large.join(", ")
        ));
    }
    if outcomes.is_empty() {
        notes.push("no mutant to check: the score says nothing about the promises".into());
    }

    Ok(Report {
        mutate: VERSION,
        checker: opts.checker.name().into(),
        score: report::score(&outcomes),
        original: Original {
            findings: orig_entries.len(),
            too_large: orig_too_large,
        },
        mutants: outcomes,
        notes,
        no_verdict_exit: opts.budget.exit,
    })
}

/// Applies `mutant` in memory, extracts, and (unless already `not_modeled`)
/// checks the slices that changed against `orig_baseline`.
fn observe(
    dir: &Path,
    mutant: &Mutant,
    opts: &check::Options,
    orig: &OriginalState,
    orig_ir: &Ir,
    orig_baseline: &check::Baseline,
    keep: &dyn Fn(&str) -> bool,
) -> Observed {
    let path = dir.join(&mutant.at.file);
    let source = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => return Observed::LoadErr(format!("cannot read {}: {e}", path.display())),
    };
    if let Err(why) = validate_edits(&source, &mutant.edits) {
        return Observed::LoadErr(why);
    }
    let mutated = mutant.apply(&source);
    let loaded = match crate::load_with(dir, Some((&mutant.at.file, &mutated))) {
        Ok(loaded) => loaded,
        Err(e) => return Observed::LoadErr(e.to_string()),
    };
    // Code the extractor does not follow becomes "anything may happen" and
    // breaks promises by itself, so stop before running the checker.
    if not_modeled_why(orig, &loaded.ir.uncovered, loaded.calls.havoc).is_some() {
        return Observed::Extracted {
            uncovered: loaded.ir.uncovered,
            havoc_calls: loaded.calls.havoc,
            same_ir: false,
            check: None,
        };
    }
    // The models are built from the IR alone: with the original's IR no
    // model can differ, whatever could or could not be built or checked.
    if loaded.ir == *orig_ir {
        return Observed::Extracted {
            uncovered: loaded.ir.uncovered,
            havoc_calls: loaded.calls.havoc,
            same_ir: true,
            check: None,
        };
    }
    let check = match check::check_since_of(&loaded.ir, opts, orig_baseline, keep) {
        Ok(mut inc) => {
            loaded.functions.annotate(&mut inc.report);
            let too_large = too_large_slices(&inc.report).into_iter().collect();
            let findings = baseline::entries(&inc.report, &[]);
            Ok(Checked {
                changed: inc.changed,
                too_large,
                findings,
            })
        }
        Err(e) => Err(e.to_string()),
    };
    Observed::Extracted {
        same_ir: false,
        uncovered: loaded.ir.uncovered,
        havoc_calls: loaded.calls.havoc,
        check: Some(check),
    }
}

/// Pure status decision for one mutant from what was observed
/// (`docs/stryker.md`, "Statuses and the score").
///
/// The order keeps a wrong `killed` out:
/// 1. load, edit or extraction error -> `invalid`
/// 2. a new not-covered entry or more calls not followed -> `not_modeled`
/// 3. the IR is the original's -> `not_covered`: no model can differ
/// 4. checker error -> `unknown`
/// 5. a new finding, in a model that finished on the original, at code the
///    extractor follows -> `killed`; new findings only at code it does not
///    follow -> `not_modeled`
/// 6. a changed model over its budget, on the mutant or on the original ->
///    `unknown` (a model that could not be built counts as changed)
/// 7. no model changed -> `not_covered`; with `--entity`, `unknown`: a
///    model left out may read the code
/// 8. otherwise -> `survived`
fn decide(orig: &OriginalState, obs: Observed) -> Decision {
    let no_verdict = |status, why: String| Decision {
        status,
        covered_by: Vec::new(),
        killed_by: Vec::new(),
        why: Some(why),
    };
    let (uncovered, havoc_calls, same_ir, check) = match obs {
        Observed::LoadErr(err) => return no_verdict(Status::Invalid, first_line(&err)),
        Observed::Extracted {
            uncovered,
            havoc_calls,
            same_ir,
            check,
        } => (uncovered, havoc_calls, same_ir, check),
    };
    if let Some(why) = not_modeled_why(orig, &uncovered, havoc_calls) {
        return no_verdict(Status::NotModeled, why);
    }
    if same_ir {
        return Decision {
            status: Status::NotCovered,
            covered_by: Vec::new(),
            killed_by: Vec::new(),
            why: None,
        };
    }
    let checked = match check {
        Some(Ok(checked)) => checked,
        Some(Err(err)) => return no_verdict(Status::Unknown, first_line(&err)),
        None => return no_verdict(Status::Unknown, "checker did not run".into()),
    };
    let covered_by = checked.changed;

    // A finding is new when the original has fewer of its name. One in a
    // model the original could not finish is not known to be new.
    let mut left = orig.findings.clone();
    let mut new = Vec::new();
    for entry in checked.findings {
        match left.get_mut(&finding_name(&entry)) {
            Some(n) if *n > 0 => *n -= 1,
            _ if orig.too_large.contains(&entry_slice_key(&entry)) => {}
            _ => new.push(entry),
        }
    }
    // A finding at code the extractor does not follow is the model's
    // "anything may happen" there, not a promise noticing the mutation.
    let (opaque, killed_by): (Vec<Entry>, Vec<Entry>) = new.into_iter().partition(|e| e.opaque);
    if !killed_by.is_empty() {
        return Decision {
            status: Status::Killed,
            covered_by,
            killed_by,
            why: None,
        };
    }
    if !opaque.is_empty() {
        let at: BTreeSet<String> = opaque
            .iter()
            .map(|e| {
                format!(
                    "{} in {}",
                    e.promise,
                    e.function.as_deref().unwrap_or(&e.entity)
                )
            })
            .collect();
        return Decision {
            status: Status::NotModeled,
            covered_by,
            killed_by: Vec::new(),
            why: Some(format!(
                "its only new findings are at code the extractor does not follow: {}",
                at.into_iter().collect::<Vec<_>>().join(", ")
            )),
        };
    }

    let over: Vec<&str> = covered_by
        .iter()
        .filter(|k| checked.too_large.contains(*k) || orig.too_large.contains(*k))
        .map(String::as_str)
        .collect();
    if !over.is_empty() {
        let why = format!("over budget: {}", over.join(", "));
        return Decision {
            status: Status::Unknown,
            covered_by,
            killed_by: Vec::new(),
            why: Some(why),
        };
    }

    if covered_by.is_empty() {
        // The IR changed. With `--entity` the models left out were never
        // built, so nothing says that none of them reads the code.
        if orig.scoped {
            return no_verdict(
                Status::Unknown,
                "it changes no model of the selected entities: a model `--entity` left out may read this code".into(),
            );
        }
        return Decision {
            status: Status::NotCovered,
            covered_by,
            killed_by: Vec::new(),
            why: None,
        };
    }

    Decision {
        status: Status::Survived,
        covered_by,
        killed_by: Vec::new(),
        why: None,
    }
}

/// How many times each item occurs.
fn counted<T: Ord>(items: impl Iterator<Item = T>) -> BTreeMap<T, usize> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(item).or_insert(0) += 1;
    }
    counts
}

/// Rejects edits that would make `Mutant::apply` panic: out of range,
/// reversed, not on character boundaries, out of order, or overlapping.
fn validate_edits(source: &str, edits: &[Edit]) -> Result<(), String> {
    let mut prev_end = 0;
    for edit in edits {
        if edit.start > edit.end || edit.end > source.len() {
            return Err(format!(
                "edit {}..{} is out of range for a file of {} bytes",
                edit.start,
                edit.end,
                source.len()
            ));
        }
        if !source.is_char_boundary(edit.start) || !source.is_char_boundary(edit.end) {
            return Err(format!(
                "edit {}..{} does not lie on character boundaries",
                edit.start, edit.end
            ));
        }
        if edit.start < prev_end {
            return Err(format!(
                "edit {}..{} overlaps or precedes the previous edit ending at {prev_end}",
                edit.start, edit.end
            ));
        }
        prev_end = edit.end;
    }
    Ok(())
}

/// Multiset of `(file, why)` for not-covered entries, ignoring line and column
/// because a mutation may shift columns.
fn uncovered_multiset(uncovered: &[Uncovered]) -> BTreeMap<(String, String), usize> {
    counted(uncovered.iter().map(|u| (u.at.file.clone(), u.why.clone())))
}

/// Why the mutant is `not_modeled`, if it introduced a not-covered entry or
/// more calls not followed than the original.
fn not_modeled_why(
    orig: &OriginalState,
    uncovered: &[Uncovered],
    havoc_calls: usize,
) -> Option<String> {
    let mut remaining = orig.uncovered.clone();
    let mut extra = Vec::new();
    for u in uncovered {
        let key = (u.at.file.clone(), u.why.clone());
        if let Some(count) = remaining.get_mut(&key)
            && *count > 0
        {
            *count -= 1;
        } else {
            extra.push(format!("{}: {}", u.at, u.why));
        }
    }
    if !extra.is_empty() {
        Some(format!(
            "not covered by the extractor: {}",
            extra.join("; ")
        ))
    } else if havoc_calls > orig.havoc_calls {
        let added = havoc_calls - orig.havoc_calls;
        Some(format!(
            "{added} more call(s) not followed (havoc) than the original"
        ))
    } else {
        None
    }
}

/// The `Slice::key` of every slice that went over its budget in `report`.
fn too_large_slices(report: &check::Report) -> Vec<String> {
    let entities = report
        .entities
        .iter()
        .filter(|e| e.promises.iter().any(|p| p.verdict == Verdict::TooLarge))
        .map(|e| e.entity.clone());
    let promises = report
        .promises
        .iter()
        .filter(|p| p.verdict == Verdict::TooLarge)
        .map(|p| format!("{}: {}", p.entity, p.promise));
    entities.chain(promises).collect()
}

/// What a finding is compared by: its baseline name without `opaque`, which
/// says whether a not-covered entry sits at the finding's line and column,
/// not what the finding is. A mutant that moves either would otherwise turn
/// a finding the original has into a new one.
fn finding_name(entry: &Entry) -> Entry {
    Entry {
        opaque: false,
        ..entry.clone()
    }
}

/// Maps a baseline finding entry to the `Slice::key` that owns it: `Entity`
/// for a built-in promise, `Entity: name` for `promise/name`.
fn entry_slice_key(entry: &Entry) -> String {
    match entry.promise.strip_prefix("promise/") {
        Some(name) => format!("{}: {name}", entry.entity),
        None => entry.entity.clone(),
    }
}

fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or("").trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::Loc;

    fn loc(file: &str, line: u32, column: u32) -> Loc {
        Loc {
            file: file.into(),
            line,
            column,
        }
    }

    fn entry(promise: &str, entity: &str, func: &str) -> Entry {
        Entry {
            promise: promise.into(),
            entity: entity.into(),
            file: Some("src/a.ts".into()),
            function: Some(func.into()),
            transition: None,
            state: None,
            dead: None,
            opaque: false,
            reason: None,
        }
    }

    fn orig_empty() -> OriginalState {
        OriginalState {
            findings: BTreeMap::new(),
            too_large: BTreeSet::new(),
            uncovered: BTreeMap::new(),
            havoc_calls: 0,
            scoped: false,
        }
    }

    fn uncovered(file: &str, line: u32, column: u32, why: &str) -> Uncovered {
        Uncovered {
            at: loc(file, line, column),
            why: why.into(),
        }
    }

    #[test]
    fn decide_table_covers_every_rule_and_ordering() {
        let f_order = entry("transition-is-guarded", "Order", "OrdersService.advance");
        let f_wallet = entry(
            "promise/closed-wallet-is-empty",
            "Wallet",
            "WalletsService.close",
        );
        let u_orig = uncovered("src/a.ts", 10, 5, "raw SQL");
        let u_shifted = uncovered("src/a.ts", 10, 12, "raw SQL");
        let u_new = uncovered("src/a.ts", 20, 3, "dynamic call");

        struct Case {
            name: &'static str,
            orig: OriginalState,
            obs: Observed,
            status: Status,
            covered_by: Vec<&'static str>,
            killed_by: Vec<Entry>,
            why_contains: Option<&'static str>,
        }

        let cases = vec![
            Case {
                name: "load error -> invalid with first line",
                orig: orig_empty(),
                obs: Observed::LoadErr("unexpected token\n  at line 3".into()),
                status: Status::Invalid,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("unexpected token"),
            },
            Case {
                name: "new uncovered entry -> not_modeled naming entry and location",
                orig: OriginalState {
                    uncovered: uncovered_multiset(std::slice::from_ref(&u_orig)),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![u_shifted.clone(), u_new.clone()],
                    havoc_calls: 0,
                    same_ir: false,
                    check: None,
                },
                status: Status::NotModeled,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("src/a.ts:20:3: dynamic call"),
            },
            Case {
                name: "new uncovered entry with new findings -> not_modeled before killed",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![u_new.clone()],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_order.clone()],
                    })),
                },
                status: Status::NotModeled,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("src/a.ts:20:3: dynamic call"),
            },
            Case {
                name: "more havoc calls than original -> not_modeled",
                orig: OriginalState {
                    havoc_calls: 1,
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 2,
                    same_ir: false,
                    check: None,
                },
                status: Status::NotModeled,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("havoc"),
            },
            Case {
                name: "shifted existing uncovered entry does not trigger not_modeled",
                orig: OriginalState {
                    uncovered: uncovered_multiset(std::slice::from_ref(&u_orig)),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![u_shifted.clone()],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![],
                    })),
                },
                status: Status::Survived,
                covered_by: vec!["Order"],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "duplicate of existing uncovered entry (multiset count up) -> not_modeled",
                orig: OriginalState {
                    uncovered: uncovered_multiset(std::slice::from_ref(&u_orig)),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![u_orig.clone(), u_shifted.clone()],
                    havoc_calls: 0,
                    same_ir: false,
                    check: None,
                },
                status: Status::NotModeled,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("src/a.ts:10:12: raw SQL"),
            },
            Case {
                name: "checker error -> unknown with first line",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Err("checker failed\ndetail line".into())),
                },
                status: Status::Unknown,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("checker failed"),
            },
            Case {
                name: "new finding -> killed with covered_by",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_order.clone()],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["Order"],
                killed_by: vec![f_order.clone()],
                why_contains: None,
            },
            Case {
                name: "new finding with another slice too large -> killed before unknown",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into(), "Wallet: closed-wallet-is-empty".into()],
                        too_large: BTreeSet::from(["Wallet: closed-wallet-is-empty".into()]),
                        findings: vec![f_order.clone()],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["Order", "Wallet: closed-wallet-is-empty"],
                killed_by: vec![f_order.clone()],
                why_contains: None,
            },
            Case {
                name: "finding already in original does not kill",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_order.clone(), 1)]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_order.clone()],
                    })),
                },
                status: Status::Survived,
                covered_by: vec!["Order"],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "a finding that differs only by `opaque` is the original's",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_order.clone(), 1)]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![Entry {
                            opaque: true,
                            ..f_order.clone()
                        }],
                    })),
                },
                status: Status::Survived,
                covered_by: vec!["Order"],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "finding on a slice too large on original does not kill -> unknown",
                orig: OriginalState {
                    too_large: BTreeSet::from(["Wallet: closed-wallet-is-empty".into()]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Wallet".into(), "Wallet: closed-wallet-is-empty".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_wallet.clone()],
                    })),
                },
                status: Status::Unknown,
                covered_by: vec!["Wallet", "Wallet: closed-wallet-is-empty"],
                killed_by: vec![],
                why_contains: Some("Wallet: closed-wallet-is-empty"),
            },
            Case {
                name: "checked slice too large on mutant -> unknown naming slice",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::from(["Order".into()]),
                        findings: vec![],
                    })),
                },
                status: Status::Unknown,
                covered_by: vec!["Order"],
                killed_by: vec![],
                why_contains: Some("Order"),
            },
            Case {
                name: "no slice changed -> not_covered",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec![],
                        too_large: BTreeSet::new(),
                        findings: vec![],
                    })),
                },
                status: Status::NotCovered,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "slice changed, no new finding, within budget -> survived",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Wallet".into(), "Wallet: balance-never-negative".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![],
                    })),
                },
                status: Status::Survived,
                covered_by: vec!["Wallet", "Wallet: balance-never-negative"],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "a model too large on the original that the mutant did not change says nothing: survived",
                orig: OriginalState {
                    too_large: BTreeSet::from(["Queue: paused-queue-runs-nothing".into()]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Job".into()],
                        too_large: BTreeSet::from(["Queue: paused-queue-runs-nothing".into()]),
                        findings: vec![],
                    })),
                },
                status: Status::Survived,
                covered_by: vec!["Job"],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "a model too large on the original, no model changed -> not_covered",
                orig: OriginalState {
                    too_large: BTreeSet::from(["Queue: paused-queue-runs-nothing".into()]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec![],
                        too_large: BTreeSet::from(["Queue: paused-queue-runs-nothing".into()]),
                        findings: vec![],
                    })),
                },
                status: Status::NotCovered,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "a changed model that was too large on the original -> unknown",
                orig: OriginalState {
                    too_large: BTreeSet::from(["Queue: paused-queue-runs-nothing".into()]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Job".into(), "Queue: paused-queue-runs-nothing".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![],
                    })),
                },
                status: Status::Unknown,
                covered_by: vec!["Job", "Queue: paused-queue-runs-nothing"],
                killed_by: vec![],
                why_contains: Some("Queue: paused-queue-runs-nothing"),
            },
            Case {
                name: "a second finding of a name the original has once is new",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_order.clone(), 1)]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_order.clone(), f_order.clone()],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["Order"],
                killed_by: vec![f_order.clone()],
                why_contains: None,
            },
            Case {
                name: "new findings only at code the extractor does not follow -> not_modeled",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![Entry {
                            opaque: true,
                            ..f_order.clone()
                        }],
                    })),
                },
                status: Status::NotModeled,
                covered_by: vec!["Order"],
                killed_by: vec![],
                why_contains: Some("does not follow"),
            },
            Case {
                name: "a new finding at followed code kills, the opaque one beside it does not count",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into(), "Wallet: closed-wallet-is-empty".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![
                            Entry {
                                opaque: true,
                                ..f_order.clone()
                            },
                            f_wallet.clone(),
                        ],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["Order", "Wallet: closed-wallet-is-empty"],
                killed_by: vec![f_wallet.clone()],
                why_contains: None,
            },
            Case {
                name: "--entity: the IR changed and no selected model did -> unknown",
                orig: OriginalState {
                    scoped: true,
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: Some(Ok(Checked {
                        changed: vec![],
                        too_large: BTreeSet::new(),
                        findings: vec![],
                    })),
                },
                status: Status::Unknown,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("--entity"),
            },
            Case {
                name: "--entity: the IR did not change -> not_covered",
                orig: OriginalState {
                    scoped: true,
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: true,
                    check: None,
                },
                status: Status::NotCovered,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "the IR did not change -> not_covered, whatever could not be built or checked",
                orig: OriginalState {
                    too_large: BTreeSet::from(["Queue".into(), "Job".into()]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: true,
                    check: Some(Ok(Checked {
                        changed: vec!["Queue".into(), "Job".into()],
                        too_large: BTreeSet::from(["Queue".into(), "Job".into()]),
                        findings: vec![],
                    })),
                },
                status: Status::NotCovered,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "the IR changed and the checker did not run -> unknown",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    check: None,
                },
                status: Status::Unknown,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("checker did not run"),
            },
        ];

        let mut failures = Vec::new();
        for c in cases {
            let d = decide(&c.orig, c.obs);
            if d.status != c.status {
                failures.push(format!(
                    "{}: status {:?} != expected {:?}",
                    c.name, d.status, c.status
                ));
            }
            if d.covered_by != c.covered_by {
                failures.push(format!(
                    "{}: covered_by {:?} != expected {:?}",
                    c.name, d.covered_by, c.covered_by
                ));
            }
            if d.killed_by != c.killed_by {
                failures.push(format!(
                    "{}: killed_by {:?} != expected {:?}",
                    c.name, d.killed_by, c.killed_by
                ));
            }
            match c.why_contains {
                None if d.why.is_some() => {
                    failures.push(format!("{}: unexpected why {:?}", c.name, d.why));
                }
                None => {}
                Some(sub) => {
                    let why = d.why.as_deref().unwrap_or("");
                    if !why.contains(sub) {
                        failures.push(format!("{}: expected {sub:?} in why {why:?}", c.name));
                    }
                    if why.contains('\n') {
                        failures.push(format!("{}: multiline why {why:?}", c.name));
                    }
                }
            }
        }
        assert!(failures.is_empty(), "\n{}", failures.join("\n"));
    }

    #[test]
    fn validate_edits_rejects_bad_ranges_order_overlap_and_utf8_boundaries() {
        let src = "aébc"; // 'a' (0..1), 'é' (1..3), 'b' (3..4), 'c' (4..5)
        assert!(validate_edits(src, &[]).is_ok());
        assert!(
            validate_edits(
                src,
                &[
                    Edit {
                        start: 0,
                        end: 1,
                        text: "x".into(),
                    },
                    Edit {
                        start: 3,
                        end: 5,
                        text: "y".into(),
                    },
                ]
            )
            .is_ok()
        );
        // Out of range
        assert!(
            validate_edits(
                src,
                &[Edit {
                    start: 0,
                    end: 6,
                    text: String::new(),
                }]
            )
            .is_err()
        );
        // Reversed
        assert!(
            validate_edits(
                src,
                &[Edit {
                    start: 4,
                    end: 3,
                    text: String::new(),
                }]
            )
            .is_err()
        );
        // Non-char boundary inside 'é'
        assert!(
            validate_edits(
                src,
                &[Edit {
                    start: 1,
                    end: 2,
                    text: String::new(),
                }]
            )
            .is_err()
        );
        // Overlapping
        assert!(
            validate_edits(
                src,
                &[
                    Edit {
                        start: 0,
                        end: 4,
                        text: String::new(),
                    },
                    Edit {
                        start: 3,
                        end: 5,
                        text: String::new(),
                    },
                ]
            )
            .is_err()
        );
        // Out of order
        assert!(
            validate_edits(
                src,
                &[
                    Edit {
                        start: 3,
                        end: 4,
                        text: String::new(),
                    },
                    Edit {
                        start: 0,
                        end: 1,
                        text: String::new(),
                    },
                ]
            )
            .is_err()
        );
    }
}
