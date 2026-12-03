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

/// Cached slice state for models that already went over budget on the
/// original project, so mutants never re-run the checker on them.
struct OverBudget {
    /// Slices in `orig.too_large` whose model could not even be built on the
    /// original (`runs == 0`): they count as changed by every mutant that
    /// changes the IR, without rebuilding them.
    unbuilt: BTreeSet<String>,
    /// Whether any built-in entity slice is in `unbuilt`: if so, calling
    /// `slices_budgeted` would re-attempt building that entity (since
    /// `slices_budgeted` always walks every entity with `status.is_some()`),
    /// so we avoid calling `slices_budgeted` on mutants altogether.
    has_unbuilt_entity: bool,
    /// Original slices built with `over: None` and stamped with `opts.budget`,
    /// keyed by `Slice::key`. Empty when `has_unbuilt_entity` is true.
    orig_slices: BTreeMap<String, check::Slice>,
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
    let (report, _) = run_recording_checked(dir, entities, mutants)?;
    Ok(report)
}

/// [`run`], also returning the slice keys the checker actually ran on each
/// mutant (for tests proving over-budget original slices are skipped).
fn run_recording_checked(
    dir: &Path,
    entities: &[String],
    mutants: Vec<Mutant>,
) -> Result<(Report, Vec<Vec<String>>), Error> {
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
    let over_budget = (!orig_state.too_large.is_empty()).then(|| {
        build_over_budget_cache(
            &original.ir,
            &opts,
            &orig_inc.report,
            &orig_state.too_large,
            &keep,
        )
    });

    // Mutants run one after the other: each check already uses the cores.
    let mut outcomes = Vec::with_capacity(mutants.len());
    let mut checked_per_mutant = Vec::with_capacity(mutants.len());
    for mutant in mutants {
        let (obs, checked_keys) = observe(
            dir,
            &mutant,
            &opts,
            &orig_state,
            &original.ir,
            &orig_inc.baseline,
            over_budget.as_ref(),
            &keep,
        );
        checked_per_mutant.push(checked_keys);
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

    let report = Report {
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
    };
    Ok((report, checked_per_mutant))
}

/// Applies `mutant` in memory, extracts, and (unless already `not_modeled`)
/// checks the slices that changed against `orig_baseline`, skipping any slice
/// that already went over budget on the original project.
#[allow(clippy::too_many_arguments)]
fn observe(
    dir: &Path,
    mutant: &Mutant,
    opts: &check::Options,
    orig: &OriginalState,
    orig_ir: &Ir,
    orig_baseline: &check::Baseline,
    over_budget: Option<&OverBudget>,
    keep: &dyn Fn(&str) -> bool,
) -> (Observed, Vec<String>) {
    let path = dir.join(&mutant.at.file);
    let source = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            return (
                Observed::LoadErr(format!("cannot read {}: {e}", path.display())),
                Vec::new(),
            );
        }
    };
    if let Err(why) = validate_edits(&source, &mutant.edits) {
        return (Observed::LoadErr(why), Vec::new());
    }
    let mutated = mutant.apply(&source);
    let loaded = match crate::load_with(dir, Some((&mutant.at.file, &mutated))) {
        Ok(loaded) => loaded,
        Err(e) => return (Observed::LoadErr(e.to_string()), Vec::new()),
    };
    // Code the extractor does not follow becomes "anything may happen" and
    // breaks promises by itself, so stop before running the checker.
    if not_modeled_why(orig, &loaded.ir.uncovered, loaded.calls.havoc).is_some() {
        return (
            Observed::Extracted {
                uncovered: loaded.ir.uncovered,
                havoc_calls: loaded.calls.havoc,
                same_ir: false,
                check: None,
            },
            Vec::new(),
        );
    }
    // The models are built from the IR alone: with the original's IR no
    // model can differ, whatever could or could not be built or checked.
    if loaded.ir == *orig_ir {
        return (
            Observed::Extracted {
                uncovered: loaded.ir.uncovered,
                havoc_calls: loaded.calls.havoc,
                same_ir: true,
                check: None,
            },
            Vec::new(),
        );
    }
    match check_mutant(&loaded, opts, orig, orig_baseline, over_budget, keep) {
        Ok((checked, checked_keys)) => (
            Observed::Extracted {
                same_ir: false,
                uncovered: loaded.ir.uncovered,
                havoc_calls: loaded.calls.havoc,
                check: Some(Ok(checked)),
            },
            checked_keys,
        ),
        Err(e) => (
            Observed::Extracted {
                same_ir: false,
                uncovered: loaded.ir.uncovered,
                havoc_calls: loaded.calls.havoc,
                check: Some(Err(e)),
            },
            Vec::new(),
        ),
    }
}

/// Checks `loaded` against `orig_baseline`, never re-running the model checker
/// on slices that already went over budget on the original project.
fn check_mutant(
    loaded: &crate::Loaded,
    opts: &check::Options,
    orig: &OriginalState,
    orig_baseline: &check::Baseline,
    over_budget: Option<&OverBudget>,
    keep: &dyn Fn(&str) -> bool,
) -> Result<(Checked, Vec<String>), String> {
    let Some(ob) = over_budget else {
        let mut inc = check::check_since_of(&loaded.ir, opts, orig_baseline, keep)
            .map_err(|e| e.to_string())?;
        loaded.functions.annotate(&mut inc.report);
        let too_large = too_large_slices(&inc.report).into_iter().collect();
        let findings = baseline::entries(&inc.report, &[]);
        return Ok((
            Checked {
                changed: inc.changed,
                too_large,
                findings,
            },
            inc.checked,
        ));
    };

    // 1. Determine which original over-budget slices this mutant changed,
    //    without running model-checker exploration on any of them.
    let mut changed_over: BTreeSet<String> = ob.unbuilt.iter().cloned().collect();
    let built_over: BTreeSet<String> = orig.too_large.difference(&ob.unbuilt).cloned().collect();
    let mutant_over: BTreeMap<String, check::Slice> = if built_over.is_empty() {
        BTreeMap::new()
    } else if ob.has_unbuilt_entity {
        // An unbuilt entity is already in `changed_over` for every mutant that
        // changes the IR, so skip calling `slices_budgeted` (which would try to
        // re-compile the unbuilt entity) and conservatively include `built_over`.
        changed_over.extend(built_over.iter().cloned());
        BTreeMap::new()
    } else {
        // Keep every entity's `status` intact so `summaries::resolve` produces
        // identical slices to `check_since_of`; filter only promises.
        let over_ir = prune_promises(&loaded.ir, &built_over);
        let slices: BTreeMap<String, check::Slice> = check::slices_budgeted(
            &over_ir,
            opts.instances,
            opts.values,
            opts.rows,
            opts.symmetry,
            &opts.scope,
            &opts.budget,
        )
        .into_iter()
        .map(|s| (s.key(), s))
        .collect();
        for key in &built_over {
            // `ob.orig_slices[key]` was built with `over: None` on the
            // original, so a mutant slice that hits `Over::Time` (`over: Some`)
            // also compares unequal and is conservatively marked changed.
            if slices.get(key) != ob.orig_slices.get(key) {
                changed_over.insert(key.clone());
            }
        }
        slices
    };

    // 2. Check only the slices that finished within budget on the original.
    let mut check_ir = loaded.ir.clone();
    check_ir.promises.retain(|p| {
        keep(&p.entity)
            && !orig
                .too_large
                .contains(&format!("{}: {}", p.entity, p.name))
    });
    let mut fully_over_entities = BTreeSet::new();
    let mut mixed_over_entities = BTreeSet::new();
    for entity in &check_ir.entities {
        if orig.too_large.contains(&entity.name) {
            let has_kept_promise = check_ir.promises.iter().any(|p| p.entity == entity.name);
            if has_kept_promise {
                mixed_over_entities.insert(entity.name.clone());
            } else {
                fully_over_entities.insert(entity.name.clone());
            }
        }
    }
    let keep_check = |entity: &str| keep(entity) && !fully_over_entities.contains(entity);

    let mut inc = if mixed_over_entities.is_empty() || ob.has_unbuilt_entity {
        // When `has_unbuilt_entity` is true, `ob.orig_slices` and `mutant_over`
        // are empty (to avoid recompiling the unbuilt entity inside
        // `slices_budgeted`); reuse `orig_baseline` so under-budget slices
        // still keep incremental reuse and accurate `covered_by`.
        check::check_since_of(&check_ir, opts, orig_baseline, &keep_check)
            .map_err(|e| e.to_string())?
    } else {
        // Rare case: an entity's built-in slice was over budget while one of
        // its user promises stayed within budget. Reuse `mutant_over`'s
        // built-in slices (already compiled with intact `ir.entities`) and
        // `ob.orig_slices` for unchanged under-budget slices in
        // `Baseline::unchecked`, avoiding a second `slices_budgeted` call.
        // Note: if the mixed built-in slice itself timed out during compilation
        // (`unbuilt`), `check_since_of` still builds it once without exploring.
        let mut skip: Vec<check::Slice> = ob
            .orig_slices
            .iter()
            .filter(|(k, _)| !orig.too_large.contains(*k))
            .map(|(_, s)| s.clone())
            .collect();
        for entity in &mixed_over_entities {
            if let Some(slice) = mutant_over.get(entity) {
                skip.push(slice.clone());
            }
        }
        let baseline = check::Baseline::unchecked(skip);
        check::check_since_of(&check_ir, opts, &baseline, &keep_check).map_err(|e| e.to_string())?
    };

    loaded.functions.annotate(&mut inc.report);
    let mut too_large: BTreeSet<String> = too_large_slices(&inc.report).into_iter().collect();
    for entity in &mixed_over_entities {
        too_large.remove(entity);
    }
    let findings: Vec<Entry> = baseline::entries(&inc.report, &[])
        .into_iter()
        .filter(|e| !orig.too_large.contains(&entry_slice_key(e)))
        .collect();

    // 3. Reconstruct `changed` in canonical slice order.
    let mut changed_set: BTreeSet<String> = inc
        .changed
        .into_iter()
        .filter(|k| !mixed_over_entities.contains(k))
        .collect();
    changed_set.extend(changed_over);
    let mut changed = Vec::with_capacity(changed_set.len());
    for (entity, key) in check::slice_keys(&loaded.ir) {
        if keep(entity) && changed_set.remove(&key) {
            changed.push(key);
        }
    }
    changed.extend(changed_set);

    Ok((
        Checked {
            changed,
            too_large,
            findings,
        },
        inc.checked,
    ))
}

fn build_over_budget_cache(
    orig_ir: &Ir,
    opts: &check::Options,
    orig_report: &check::Report,
    orig_too_large: &BTreeSet<String>,
    keep: &dyn Fn(&str) -> bool,
) -> OverBudget {
    let mut unbuilt = BTreeSet::new();
    for e in &orig_report.entities {
        if orig_too_large.contains(&e.entity) && e.runs == 0 {
            unbuilt.insert(e.entity.clone());
        }
    }
    for p in &orig_report.promises {
        let key = format!("{}: {}", p.entity, p.promise);
        if orig_too_large.contains(&key) && p.runs == 0 {
            unbuilt.insert(key);
        }
    }

    let has_unbuilt_entity = orig_ir
        .entities
        .iter()
        .any(|e| e.status.is_some() && unbuilt.contains(&e.name));
    let wanted: BTreeSet<String> = check::slice_keys(orig_ir)
        .into_iter()
        .filter(|(e, k)| keep(e) && !unbuilt.contains(k))
        .map(|(_, k)| k)
        .collect();
    let orig_slices = if wanted.is_empty() || has_unbuilt_entity {
        BTreeMap::new()
    } else {
        // Every slice in `wanted` already built within budget on the original
        // (`runs > 0`). Build with a generous compilation deadline and re-stamp
        // `opts.budget` so `orig_slices[k]` is guaranteed to have `over: None`
        // (ensuring any mutant slice that hits `Over::Time` compares unequal),
        // while keeping `ir.entities` untouched for exact `Slice` equality.
        let pruned = prune_promises(orig_ir, &wanted);
        let slice_count = pruned
            .entities
            .iter()
            .filter(|e| e.status.is_some())
            .count()
            + pruned.promises.len();
        let build_seconds = opts.budget.seconds.saturating_mul(4).max(30);
        let build_budget = check::Budget {
            seconds: build_seconds,
            total: build_seconds.saturating_mul((slice_count as u64).max(1)),
            states: opts.budget.states,
            exit: opts.budget.exit,
        };
        check::slices_budgeted(
            &pruned,
            opts.instances,
            opts.values,
            opts.rows,
            opts.symmetry,
            &opts.scope,
            &build_budget,
        )
        .into_iter()
        .filter(|s| wanted.contains(&s.key()))
        .map(|s| (s.key(), s.budgeted(&opts.budget)))
        .collect()
    };

    OverBudget {
        unbuilt,
        has_unbuilt_entity,
        orig_slices,
    }
}

/// Drops promises whose slice key is not in `wanted`, leaving all `ir.entities`
/// untouched so `summaries::resolve` matches `check_since_of` identically.
fn prune_promises(ir: &Ir, wanted: &BTreeSet<String>) -> Ir {
    let mut pruned = ir.clone();
    pruned
        .promises
        .retain(|p| wanted.contains(&format!("{}: {}", p.entity, p.name)));
    pruned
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

    fn copy_dir_recursive(from: &Path, to: &Path) {
        fs::create_dir_all(to).expect("create dir");
        for entry in fs::read_dir(from).expect("read dir") {
            let entry = entry.expect("entry");
            let dst = to.join(entry.file_name());
            if entry.file_type().expect("type").is_dir() {
                copy_dir_recursive(&entry.path(), &dst);
            } else {
                fs::copy(entry.path(), dst).expect("copy file");
            }
        }
    }

    #[test]
    fn over_budget_original_slices_are_not_rechecked_on_mutants() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../corpus/cases/33-job-queue-paused/fixed");
        let tmp =
            std::env::temp_dir().join(format!("anabasis-over-budget-skip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        copy_dir_recursive(&root, &tmp);

        let toml_path = tmp.join("anabasis.toml");
        let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
        toml.push_str("\n[check.budget]\nstates = 5\n");
        fs::write(&toml_path, toml).expect("write budget");

        let mutants = crate::mutate::generate(&tmp).expect("generate mutants");
        assert!(!mutants.is_empty());
        let (report, checked_per_mutant) =
            run_recording_checked(&tmp, &[], mutants).expect("run_recording_checked");
        let _ = fs::remove_dir_all(&tmp);

        let over = "Queue: paused-queue-runs-nothing";
        assert_eq!(report.original.too_large, vec![over]);
        assert_eq!(report.mutants.len(), checked_per_mutant.len());

        let mut saw_unknown = false;
        for (outcome, checked) in report.mutants.iter().zip(checked_per_mutant.iter()) {
            assert!(
                !checked.iter().any(|k| k == over),
                "over-budget original slice `{over}` was re-checked on {}: {checked:?}",
                outcome.id
            );
            if outcome.status == Status::Unknown {
                saw_unknown = true;
                assert!(
                    outcome.why.as_deref().is_some_and(|w| w.contains(over)),
                    "unknown outcome must name `{over}`: {outcome:#?}"
                );
            }
        }
        assert!(
            saw_unknown,
            "expected at least one Unknown mutant touching `{over}`"
        );
    }

    #[test]
    fn over_budget_builtin_entity_slice_is_not_rechecked_on_mutants() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../corpus/cases/20-order-cas-webhook/fixed");
        let tmp = std::env::temp_dir().join(format!(
            "anabasis-over-budget-builtin-skip-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        copy_dir_recursive(&root, &tmp);

        let toml_path = tmp.join("anabasis.toml");
        let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
        toml.push_str("\n[check.budget]\nstates = 3\n");
        fs::write(&toml_path, toml).expect("write budget");

        let mutants = crate::mutate::generate(&tmp).expect("generate mutants");
        assert!(!mutants.is_empty());
        let (report, checked_per_mutant) =
            run_recording_checked(&tmp, &[], mutants).expect("run_recording_checked");
        let _ = fs::remove_dir_all(&tmp);

        assert_eq!(report.original.too_large, vec!["Order"]);
        for (outcome, checked) in report.mutants.iter().zip(checked_per_mutant.iter()) {
            assert!(
                checked.is_empty(),
                "over-budget built-in slice `Order` was re-checked on {}: {checked:?}",
                outcome.id
            );
            if outcome.status != Status::NotCovered {
                assert_eq!(outcome.status, Status::Unknown, "{outcome:#?}");
                assert!(
                    outcome.why.as_deref().is_some_and(|w| w.contains("Order")),
                    "{outcome:#?}"
                );
            }
        }
    }

    #[test]
    fn over_budget_mixed_entity_skips_builtin_and_kills_via_under_budget_promise() {
        let tmp = std::env::temp_dir().join(format!(
            "anabasis-over-budget-mixed-skip-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("prisma")).expect("prisma dir");
        fs::create_dir_all(tmp.join("src/orders")).expect("src dir");
        fs::write(
            tmp.join("prisma/schema.prisma"),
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
            tmp.join("anabasis.toml"),
            "[entities.Order]\nterminal = [\"SHIPPED\", \"CANCELLED\"]\n\n\
             [check.budget]\nstates = 8\n",
        )
        .expect("toml");
        fs::write(
            tmp.join("anabasis.promises.ts"),
            "import type { Order } from '@prisma/client';\n\
             import { promise } from './anabasis.js';\n\
             promise<Order>('amount-non-negative', (o) => o.amount >= 0);\n",
        )
        .expect("promises");
        fs::write(
            tmp.join("src/orders/orders.controller.ts"),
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

        let mutants = crate::mutate::generate(&tmp).expect("generate mutants");
        assert!(!mutants.is_empty());
        let (report, checked_per_mutant) =
            run_recording_checked(&tmp, &[], mutants).expect("run_recording_checked");
        let _ = fs::remove_dir_all(&tmp);

        // Built-in `Order` is over budget while user promise `Order: amount-non-negative` fits.
        assert_eq!(report.original.too_large, vec!["Order"]);
        assert_eq!(report.mutants.len(), checked_per_mutant.len());

        let mut saw_killed = false;
        let mut saw_unknown = false;
        for (outcome, checked) in report.mutants.iter().zip(checked_per_mutant.iter()) {
            assert!(
                !checked.iter().any(|k| k == "Order"),
                "over-budget built-in slice `Order` was re-checked on {}: {checked:?}",
                outcome.id
            );
            for entry in &outcome.killed_by {
                assert_ne!(
                    entry_slice_key(entry),
                    "Order",
                    "mutant {} must not be killed by over-budget built-in slice: {entry:#?}",
                    outcome.id
                );
            }
            match outcome.status {
                Status::Killed => {
                    saw_killed = true;
                    assert!(
                        outcome
                            .killed_by
                            .iter()
                            .any(|e| e.promise == "promise/amount-non-negative"),
                        "{outcome:#?}"
                    );
                }
                Status::Unknown => {
                    saw_unknown = true;
                    assert!(
                        outcome.why.as_deref().is_some_and(|w| w.contains("Order")),
                        "{outcome:#?}"
                    );
                }
                other => panic!("unexpected status {other:?} on {outcome:#?}"),
            }
        }
        assert!(
            saw_killed,
            "expected debit mutant to be killed by under-budget user promise"
        );
        assert!(
            saw_unknown,
            "expected status-guard mutants to be Unknown on over-budget `Order`"
        );
    }
}
