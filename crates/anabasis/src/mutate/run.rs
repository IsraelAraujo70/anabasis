//! Checks each mutant against the original and gives it a status
//! (`docs/stryker.md`, "Statuses and the score").

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use miette::{Report as Error, miette};
use oxc_allocator::Allocator;

use crate::adapter::table::TableAccess;
use crate::baseline;
use crate::check::{self, Verdict};
use crate::config::{RefinementConfig, TypecheckMode};
use crate::ir::{
    Cond, Entity, Ir, Key, KeyPart, Lock, NumField, Op, Process, Provider, Rule, Term,
    TransitionTable, Uncovered, UserPromise,
};

use super::typecheck::{self, CheckResult, Setup, Typechecker};
use super::{
    Edit, Kill, Mutant, Options, Original, Outcome, Report, Status, Threshold, VERSION, report,
};

/// What slices were compiled (`built`) and model-checked (`checked`) for one
/// mutant (recorded for unit tests proving unselected / over-budget slices are
/// skipped).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct MutantWork {
    built: Vec<String>,
    checked: Vec<String>,
}

/// Fingerprint of one selected slice, matching [`check::Slice`] equality while
/// compiling only the slices in `wanted` (never compiling unselected entities
/// or `unbuilt` slices).
#[derive(Debug, PartialEq)]
struct SelectedSlice {
    ir_version: u32,
    entities: Vec<Entity>,
    processes: Vec<Process>,
    transition_tables: Vec<TransitionTable>,
    promises: Vec<UserPromise>,
    providers: Vec<Provider>,
    instances: u32,
    values: Option<(i64, i64)>,
    rows: u32,
    symmetry: bool,
    budget: (u64, u64, u64),
    excluded: Option<Vec<check::report::Excluded>>,
    over: Option<check::run::Over>,
}

/// What the unmutated original project had, against which every mutant is
/// judged.
struct OriginalState {
    /// How many findings it has of each name ([`finding_name`]): a second
    /// finding with a name it has once is new, as for the baseline.
    findings: BTreeMap<Kill, usize>,
    too_large: BTreeSet<String>,
    /// Selected refinements that were already `Verdict::Violated` on the
    /// original project (`"<Entity>: refinement/<name>"`). Because refinement
    /// checking stops at the first counterexample, an already-violated
    /// refinement can neither soundly kill nor declare a mutant `survived`
    /// (mutants changing it without another kill become `unknown`).
    violated_refinements: BTreeSet<String>,
    uncovered: BTreeMap<(String, String), usize>,
    havoc_calls: usize,
    /// Only the models of some entities are checked (`--entity`).
    scoped: bool,
}

/// Cached slice state for built-in and user-promise models that already went
/// over budget on the original project, so mutants never re-run the checker on
/// them.
struct OverBudget {
    /// Built-in and user-promise slices in `orig.too_large`.
    too_large: BTreeSet<String>,
    /// Slices in `too_large` whose model could not even be built on the
    /// original (`runs == 0`): they count as changed by every mutant that
    /// changes the IR, without rebuilding them.
    unbuilt: BTreeSet<String>,
    /// Selected original slices built with `over: None` and stamped with
    /// `opts.budget`, keyed by slice key. Built via [`slices_budgeted_of`] so
    /// unselected entities and `unbuilt` slices are never compiled.
    orig_slices: BTreeMap<String, SelectedSlice>,
    /// Keys built while constructing this cache (for tests proving unselected
    /// entities are skipped).
    cache_built: Vec<String>,
}

/// Cached slice state for selected `[[refinements]]` entries on the original
/// project, used to diff refinement slices and skip over-budget refinements
/// without re-running the checker.
struct OriginalRefinements {
    /// Selected refinement configs in `anabasis.toml` order.
    selected: Vec<RefinementConfig>,
    /// Keys of selected refinements whose concrete model could not be built on
    /// the original (`slice.is_over()` or `report.runs == 0`): treated as
    /// changed by every IR-changing mutant without rebuilding or re-checking.
    unbuilt: BTreeSet<String>,
    /// Built original refinement slices (`!slice.is_over()`, stamped with
    /// `opts.budget`), keyed by `RefinementSlice::key()`.
    slices: BTreeMap<String, check::refine::RefinementSlice>,
}

/// What running `check_since_of` (and refinement checks) on a mutant produced.
struct Checked {
    /// Slices that differ from the original's (`Incremental::changed` plus
    /// changed refinement slices).
    changed: Vec<String>,
    /// Slices that went over their budget in the mutant's report.
    too_large: BTreeSet<String>,
    /// Finding names in the mutant's report (built-in, user promises, and
    /// refinements).
    findings: Vec<Kill>,
}

/// What was observed when preparing, extracting, and checking one mutant.
enum Observed {
    /// Reading, validating edits, parsing, extracting, or `tsc` typechecking
    /// failed -> `Invalid`.
    LoadErr(String),
    /// An external tool (`tsc`) failed to execute -> `Unknown`.
    ToolErr(String),
    /// The mutant extracted; `check` is `None` when the checker was skipped
    /// (already `not_modeled`, or the IR did not change), or the result of
    /// checking selected slices.
    Extracted {
        uncovered: Vec<Uncovered>,
        havoc_calls: usize,
        /// The mutant's IR is the original's: no model at all can differ.
        same_ir: bool,
        /// Under `--entity`, whether an unselected entity's model may read the
        /// mutated IR (when `false` and `covered_by` is empty, no model in the
        /// project changed -> `NotCovered`).
        unselected_may_read: bool,
        check: Option<Result<Checked, String>>,
    },
}

/// The pure verdict for one mutant.
#[derive(Debug, PartialEq, Eq)]
struct Decision {
    status: Status,
    covered_by: Vec<String>,
    killed_by: Vec<Kill>,
    why: Option<String>,
}

/// The report of `mutants` on the project at `dir`, honoring `options` and
/// interpreting data-access calls through `data`.
pub(super) fn run(
    dir: &Path,
    options: &Options,
    mutants: Vec<Mutant>,
    data: &'static TableAccess,
) -> Result<Report, Error> {
    let (report, _, _) = run_recording_work_with_data(dir, options, mutants, data)?;
    Ok(report)
}

/// [`run`] on the default Prisma table, also returning the slice keys compiled
/// for the over-budget cache and the `(built, checked)` slice keys per mutant
/// (for unit tests).
#[cfg(test)]
fn run_recording_work(
    dir: &Path,
    options: &Options,
    mutants: Vec<Mutant>,
) -> Result<(Report, Vec<String>, Vec<MutantWork>), Error> {
    run_recording_work_with_data(dir, options, mutants, &crate::adapter::prisma::PRISMA)
}

/// [`run`], also returning the slice keys compiled for the over-budget cache
/// and the `(built, checked)` slice keys per mutant (for unit tests).
fn run_recording_work_with_data(
    dir: &Path,
    options: &Options,
    mutants: Vec<Mutant>,
    data: &'static TableAccess,
) -> Result<(Report, Vec<String>, Vec<MutantWork>), Error> {
    let original = load_with_data(dir, None, data)?;
    let project_root = dir
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
    crate::validate_entities_with_refinements(
        &original.ir,
        &original.config.refinements,
        &options.entities,
    )?;
    let opts = crate::options(check::Checker::everystate(), &original.config, None)?;
    let entities = &options.entities;
    let keep = |entity: &str| entities.is_empty() || entities.iter().any(|n| n == entity);
    let selected_refinements: Vec<RefinementConfig> = original
        .config
        .refinements
        .iter()
        .filter(|r| r.target_entity().is_ok_and(keep))
        .cloned()
        .collect();

    let min_score_pct = match options.min_score.or(original.config.mutate.min_score) {
        Some(v) => Some(super::validate_min_score(v, "min_score")?),
        None => None,
    };
    let typecheck_mode = options
        .typecheck
        .or(original.config.mutate.typecheck)
        .unwrap_or(TypecheckMode::Off);
    let (typechecker, typecheck_note) = match typecheck::setup(dir, typecheck_mode)? {
        Setup::Enabled(tc) => (Some(tc), None),
        Setup::Disabled { note } => (None, note),
    };

    let orig_started = Instant::now();
    let mut orig_inc =
        check::check_since_of(&original.ir, &opts, &check::Baseline::default(), &keep)?;

    let mut orig_ref_slices_map = BTreeMap::new();
    let mut orig_ref_unbuilt = BTreeSet::new();
    if !selected_refinements.is_empty() {
        let ref_end = orig_started + Duration::from_secs(opts.budget.total);
        let orig_ref_slices = check::refine::slices_of(
            &original.ir,
            &project_root,
            &selected_refinements,
            &opts,
            &|_| true,
            Some((&opts.budget, ref_end)),
        )?;
        let slice_refs: Vec<&check::refine::RefinementSlice> = orig_ref_slices.iter().collect();
        let ref_reports = check::refine::check_slices_isolated(
            &slice_refs,
            &opts.checker,
            &opts.budget,
            ref_end,
        )?;
        for (slice, rep) in orig_ref_slices.into_iter().zip(&ref_reports) {
            let key = slice.key();
            if slice.is_over() || (rep.verdict == Verdict::TooLarge && rep.runs == 0) {
                orig_ref_unbuilt.insert(key);
            } else {
                orig_ref_slices_map.insert(key, slice);
            }
        }
        orig_inc.report.refinements = ref_reports;
    }
    original.functions.annotate(&mut orig_inc.report);

    let mut orig_kills: Vec<Kill> = baseline::entries(&orig_inc.report, &[])
        .into_iter()
        .map(Kill::from)
        .collect();
    let orig_opaque = uncovered_positions(&original.ir.uncovered);
    for r in &orig_inc.report.refinements {
        orig_kills.extend(refinement_kills(r, &orig_opaque));
    }

    let orig_too_large = too_large_slices(&orig_inc.report);
    let orig_violated_refinements: Vec<String> = orig_inc
        .report
        .refinements
        .iter()
        .filter(|r| r.verdict == Verdict::Violated)
        .map(|r| format!("{}: refinement/{}", r.entity, r.name))
        .collect();
    let builtin_too_large: BTreeSet<String> = builtin_too_large_slices(&orig_inc.report);
    let orig_state = OriginalState {
        findings: counted(orig_kills.iter().map(finding_name)),
        too_large: orig_too_large.iter().cloned().collect(),
        violated_refinements: orig_violated_refinements.iter().cloned().collect(),
        uncovered: uncovered_multiset(&original.ir.uncovered),
        havoc_calls: original.calls.havoc,
        scoped: !entities.is_empty(),
    };
    let over_budget = (!builtin_too_large.is_empty()).then(|| {
        build_over_budget_cache(
            &original.ir,
            &opts,
            &orig_inc.report,
            &builtin_too_large,
            &keep,
        )
    });
    let orig_refs = OriginalRefinements {
        selected: selected_refinements,
        unbuilt: orig_ref_unbuilt,
        slices: orig_ref_slices_map,
    };
    let cache_built = over_budget
        .as_ref()
        .map(|ob| ob.cache_built.clone())
        .unwrap_or_default();

    // Mutants run one after the other: each check already uses the cores.
    let mut outcomes = Vec::with_capacity(mutants.len());
    let mut work_per_mutant = Vec::with_capacity(mutants.len());
    for mutant in mutants {
        let (obs, work) = observe(
            dir,
            &project_root,
            &mutant,
            &opts,
            &orig_state,
            &original.ir,
            &orig_inc.baseline,
            over_budget.as_ref(),
            &original.config.refinements,
            &orig_refs,
            typechecker.as_ref(),
            data,
            &keep,
        );
        work_per_mutant.push(work);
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
    if let Some(note) = typecheck_note {
        notes.push(note);
    }
    if !entities.is_empty() {
        notes.push(format!(
            "only the models of {} were checked (--entity): a mutant that survives here may be noticed by a model left out, one that changes the IR and none of these models has no verdict when a model left out may read it, and the score is of these models alone",
            entities.join(", ")
        ));
    }
    if !orig_too_large.is_empty() {
        notes.push(format!(
            "on the original project, {} went over budget (`[check.budget]` in anabasis.toml): a mutant that changes one of these models and is not killed elsewhere has no verdict (unknown), and a model that could not even be built within the budget counts as changed by every mutant that changes the IR; raise the budget, or pass `--entity` to leave a model out",
            orig_too_large.join(", ")
        ));
    }
    if !orig_violated_refinements.is_empty() {
        notes.push(format!(
            "on the original project, {} already failed refinement: because refinement checking stops at the first counterexample, a mutant that changes one of these refinements and is not killed elsewhere has no verdict (unknown); fix the pre-existing refinement violation first, or pass `--entity` to leave it out",
            orig_violated_refinements.join(", ")
        ));
    }
    if outcomes.is_empty() {
        notes.push("no mutant to check: the score says nothing about the promises".into());
    }

    let score = report::score(&outcomes);
    let threshold = min_score_pct.map(|pct| Threshold::evaluate(pct, &score));
    let report = Report {
        mutate: VERSION,
        checker: opts.checker.name().into(),
        score,
        threshold,
        original: Original {
            findings: orig_kills.len(),
            too_large: orig_too_large,
        },
        mutants: outcomes,
        notes,
        no_verdict_exit: opts.budget.exit,
    };
    Ok((report, cache_built, work_per_mutant))
}

/// Loads and extracts the project at `dir` (with one optional in-memory file
/// replacement) using `data` as its data-access table.
fn load_with_data(
    dir: &Path,
    replaced: Option<(&str, &str)>,
    data: &'static TableAccess,
) -> Result<crate::Loaded, Error> {
    let allocator = Allocator::default();
    let mut project = crate::project::Project::load_with(&allocator, dir, replaced)?;
    project.data = data;
    // Mutants only replace a TypeScript source file in memory, never
    // `anabasis.toml`, `prisma/schema.prisma`, or `.tla` specs, so validating
    // config and `.tla` specs once on the original load suffices and avoids
    // re-parsing unselected `.tla` files per mutant.
    if replaced.is_none() {
        crate::check_config(&project)?;
    }
    let mut promises = crate::promises::read(&project)?;
    let real_promises = promises.promises.len();
    crate::add_refinement_field_hints(&project, &mut promises)?;
    let (mut ir, calls) = crate::extract::extract(&project, &promises)?;
    ir.promises.truncate(real_promises);
    let functions = baseline::Functions::of(&project);
    Ok(crate::Loaded {
        ir,
        calls,
        functions,
        database: project.database,
        config: project.config,
    })
}

/// Applies `mutant` in memory, parses/extracts, optionally typechecks with
/// `tsc`, and (unless already `invalid`, `not_modeled`, `same_ir`, or proven
/// unable to affect any selected entity under `--entity`) checks the selected
/// slices that changed against `orig_baseline` and `orig_refs`, skipping any
/// slice that already went over budget on the original project.
#[allow(clippy::too_many_arguments)]
fn observe(
    dir: &Path,
    project_root: &Path,
    mutant: &Mutant,
    opts: &check::Options,
    orig: &OriginalState,
    orig_ir: &Ir,
    orig_baseline: &check::Baseline,
    over_budget: Option<&OverBudget>,
    all_refinements: &[RefinementConfig],
    orig_refs: &OriginalRefinements,
    typechecker: Option<&Typechecker>,
    data: &'static TableAccess,
    keep: &dyn Fn(&str) -> bool,
) -> (Observed, MutantWork) {
    let path = dir.join(&mutant.at.file);
    let source = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            return (
                Observed::LoadErr(format!("cannot read {}: {e}", path.display())),
                MutantWork::default(),
            );
        }
    };
    if let Err(why) = validate_edits(&source, &mutant.edits) {
        return (Observed::LoadErr(why), MutantWork::default());
    }
    let mutated = mutant.apply(&source);
    let loaded = match load_with_data(dir, Some((&mutant.at.file, &mutated)), data) {
        Ok(loaded) => loaded,
        Err(e) => return (Observed::LoadErr(e.to_string()), MutantWork::default()),
    };
    // Per-mutant TypeScript type check runs before `not_modeled` / `same_ir` /
    // model checking: a mutant that fails `tsc` is `Invalid`, never `Killed`,
    // `Survived`, or `NotCovered`.
    if let Some(tc) = typechecker {
        match tc.check_mutant(&mutant.at.file, &source, &mutated) {
            CheckResult::Pass => {}
            CheckResult::TypeError(why) => {
                return (Observed::LoadErr(why), MutantWork::default());
            }
            CheckResult::ToolError(why) => {
                return (Observed::ToolErr(why), MutantWork::default());
            }
        }
    }
    // Code the extractor does not follow becomes "anything may happen" and
    // breaks promises by itself, so stop before running the checker.
    if not_modeled_why(orig, &loaded.ir.uncovered, loaded.calls.havoc).is_some() {
        return (
            Observed::Extracted {
                uncovered: loaded.ir.uncovered,
                havoc_calls: loaded.calls.havoc,
                same_ir: false,
                unselected_may_read: false,
                check: None,
            },
            MutantWork::default(),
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
                unselected_may_read: false,
                check: None,
            },
            MutantWork::default(),
        );
    }
    // Under `--entity`, when no selected slice was unbuilt on the original,
    // cheaply prove whether the IR diff can affect any selected entity's model
    // before compiling or checking any selected model.
    let has_unbuilt_selected =
        over_budget.is_some_and(|ob| !ob.unbuilt.is_empty()) || !orig_refs.unbuilt.is_empty();
    if orig.scoped
        && !has_unbuilt_selected
        && !ir_diff_may_affect_entities(
            orig_ir,
            &loaded.ir,
            &opts.scope,
            &opts.entity_scopes,
            all_refinements,
            keep,
        )
    {
        let unselected_may_read = ir_diff_may_affect_entities(
            orig_ir,
            &loaded.ir,
            &opts.scope,
            &opts.entity_scopes,
            all_refinements,
            &|e| !keep(e),
        );
        return (
            Observed::Extracted {
                uncovered: loaded.ir.uncovered,
                havoc_calls: loaded.calls.havoc,
                same_ir: false,
                unselected_may_read,
                check: Some(Ok(Checked {
                    changed: Vec::new(),
                    too_large: BTreeSet::new(),
                    findings: Vec::new(),
                })),
            },
            MutantWork::default(),
        );
    }
    match check_mutant(
        &loaded,
        project_root,
        opts,
        orig,
        orig_baseline,
        over_budget,
        orig_refs,
        keep,
    ) {
        Ok((checked, work)) => {
            let unselected_may_read = if orig.scoped && checked.changed.is_empty() {
                ir_diff_may_affect_entities(
                    orig_ir,
                    &loaded.ir,
                    &opts.scope,
                    &opts.entity_scopes,
                    all_refinements,
                    &|e| !keep(e),
                )
            } else {
                false
            };
            (
                Observed::Extracted {
                    same_ir: false,
                    uncovered: loaded.ir.uncovered,
                    havoc_calls: loaded.calls.havoc,
                    unselected_may_read,
                    check: Some(Ok(checked)),
                },
                work,
            )
        }
        Err(e) => (
            Observed::Extracted {
                same_ir: false,
                uncovered: loaded.ir.uncovered,
                havoc_calls: loaded.calls.havoc,
                unselected_may_read: false,
                check: Some(Err(e)),
            },
            MutantWork::default(),
        ),
    }
}

/// Checks `loaded` against `orig_baseline` and `orig_refs`, never re-running
/// the model checker on slices that already went over budget on the original
/// project and never compiling unselected entities under `--entity`.
#[allow(clippy::too_many_arguments)]
fn check_mutant(
    loaded: &crate::Loaded,
    project_root: &Path,
    opts: &check::Options,
    orig: &OriginalState,
    orig_baseline: &check::Baseline,
    over_budget: Option<&OverBudget>,
    orig_refs: &OriginalRefinements,
    keep: &dyn Fn(&str) -> bool,
) -> Result<(Checked, MutantWork), String> {
    let mutant_started = Instant::now();
    let (mut checked, mut work) =
        check_builtin_and_promises(loaded, opts, orig_baseline, over_budget, keep)?;
    if !orig_refs.selected.is_empty() {
        let ref_end = mutant_started + Duration::from_secs(opts.budget.total);
        let (ref_checked, ref_work) =
            check_refinements(loaded, project_root, opts, orig, orig_refs, ref_end)?;
        checked.changed.extend(ref_checked.changed);
        checked.too_large.extend(ref_checked.too_large);
        checked.findings.extend(ref_checked.findings);
        work.built.extend(ref_work.built);
        work.checked.extend(ref_work.checked);
    }
    Ok((checked, work))
}

/// Checks selected built-in and user-promise slices on `loaded`, skipping any
/// slice that already went over budget on the original project.
fn check_builtin_and_promises(
    loaded: &crate::Loaded,
    opts: &check::Options,
    orig_baseline: &check::Baseline,
    over_budget: Option<&OverBudget>,
    keep: &dyn Fn(&str) -> bool,
) -> Result<(Checked, MutantWork), String> {
    let Some(ob) = over_budget else {
        let mut inc = check::check_since_of(&loaded.ir, opts, orig_baseline, keep)
            .map_err(|e| e.to_string())?;
        loaded.functions.annotate(&mut inc.report);
        let too_large = builtin_too_large_slices(&inc.report);
        let findings = baseline::entries(&inc.report, &[])
            .into_iter()
            .map(Kill::from)
            .collect();
        let built: Vec<String> = check::slice_keys(&loaded.ir)
            .into_iter()
            .filter(|(e, _)| keep(e))
            .map(|(_, k)| k)
            .collect();
        return Ok((
            Checked {
                changed: inc.changed,
                too_large,
                findings,
            },
            MutantWork {
                built,
                checked: inc.checked,
            },
        ));
    };

    let mut work = MutantWork::default();

    // 1. Determine which original over-budget selected slices this mutant
    //    changed, compiling ONLY those `built_over` slices (never unselected
    //    entities or `unbuilt` slices) and running zero model-checker work.
    let mut changed_over: BTreeSet<String> = ob.unbuilt.iter().cloned().collect();
    let built_over: BTreeSet<String> = ob.too_large.difference(&ob.unbuilt).cloned().collect();
    if !built_over.is_empty() {
        let (slices, built_keys) = slices_budgeted_of(&loaded.ir, opts, &opts.budget, &built_over);
        work.built.extend(built_keys);
        for key in &built_over {
            // Any slice that hit a build budget (`over.is_some()`) is always
            // treated as changed (matching `check_since_of`), as is any slice
            // differing from `ob.orig_slices[key]` (which is guaranteed to have
            // `over: None`).
            let changed = match slices.get(key) {
                Some(s) => s.over.is_some() || ob.orig_slices.get(key) != Some(s),
                None => true,
            };
            if changed {
                changed_over.insert(key.clone());
            }
        }
    }

    // 2. Check only the selected slices that finished within budget on the
    //    original.
    let mut check_ir = loaded.ir.clone();
    check_ir.promises.retain(|p| {
        keep(&p.entity) && !ob.too_large.contains(&format!("{}: {}", p.entity, p.name))
    });
    let mut fully_over_entities = BTreeSet::new();
    let mut mixed_over_entities = BTreeSet::new();
    for entity in &check_ir.entities {
        if keep(&entity.name) && ob.too_large.contains(&entity.name) {
            let has_kept_promise = check_ir.promises.iter().any(|p| p.entity == entity.name);
            if has_kept_promise {
                mixed_over_entities.insert(entity.name.clone());
            } else {
                fully_over_entities.insert(entity.name.clone());
            }
        }
    }

    let mut all_changed: BTreeSet<String> = changed_over;
    let mut all_too_large: BTreeSet<String> = BTreeSet::new();
    let mut all_findings: Vec<Kill> = Vec::new();

    // 2a. Non-mixed selected entities: reuse `orig_baseline` directly.
    let keep_non_mixed = |entity: &str| {
        keep(entity)
            && !fully_over_entities.contains(entity)
            && !mixed_over_entities.contains(entity)
    };
    let has_non_mixed = check::slice_keys(&check_ir)
        .into_iter()
        .any(|(e, _)| keep_non_mixed(e));
    if has_non_mixed {
        let mut inc = check::check_since_of(&check_ir, opts, orig_baseline, &keep_non_mixed)
            .map_err(|e| e.to_string())?;
        loaded.functions.annotate(&mut inc.report);
        work.built.extend(
            check::slice_keys(&check_ir)
                .into_iter()
                .filter(|(e, _)| keep_non_mixed(e))
                .map(|(_, k)| k),
        );
        work.checked.extend(inc.checked);
        all_changed.extend(inc.changed);
        all_too_large.extend(builtin_too_large_slices(&inc.report));
        all_findings.extend(
            baseline::entries(&inc.report, &[])
                .into_iter()
                .map(Kill::from)
                .filter(|e| !ob.too_large.contains(&kill_slice_key(e))),
        );
    }

    // 2b. Rare mixed case: a selected entity's built-in slice was over budget
    //     while one of its user promises stayed within budget. Compare its
    //     under-budget promises with `slices_budgeted_of`, and check only the
    //     ones that changed while skipping the built-in slice via a built-in-
    //     only `Baseline::unchecked` (compiling zero unselected entities).
    if !mixed_over_entities.is_empty() {
        let mixed_promise_keys: BTreeSet<String> = check_ir
            .promises
            .iter()
            .filter(|p| mixed_over_entities.contains(&p.entity))
            .map(|p| format!("{}: {}", p.entity, p.name))
            .collect();
        let (mutant_mixed_promises, built_keys) =
            slices_budgeted_of(&check_ir, opts, &opts.budget, &mixed_promise_keys);
        work.built.extend(built_keys);
        let changed_mixed_promises: BTreeSet<String> = mixed_promise_keys
            .iter()
            .filter(|k| match mutant_mixed_promises.get(*k) {
                Some(s) => s.over.is_some() || ob.orig_slices.get(*k) != Some(s),
                None => true,
            })
            .cloned()
            .collect();
        if !changed_mixed_promises.is_empty() {
            let mut mixed_ir = check_ir.clone();
            mixed_ir
                .promises
                .retain(|p| changed_mixed_promises.contains(&format!("{}: {}", p.entity, p.name)));
            let active_mixed: BTreeSet<String> =
                mixed_ir.promises.iter().map(|p| p.entity.clone()).collect();
            let skip_builtin = builtin_slices_for_mixed(&mixed_ir, &active_mixed, opts);
            let baseline = check::Baseline::unchecked(skip_builtin);
            let keep_mixed = |entity: &str| active_mixed.contains(entity);
            let mut inc = check::check_since_of(&mixed_ir, opts, &baseline, &keep_mixed)
                .map_err(|e| e.to_string())?;
            loaded.functions.annotate(&mut inc.report);
            work.checked.extend(
                inc.checked
                    .into_iter()
                    .filter(|k| !mixed_over_entities.contains(k)),
            );
            all_changed.extend(
                inc.changed
                    .into_iter()
                    .filter(|k| !mixed_over_entities.contains(k)),
            );
            for key in builtin_too_large_slices(&inc.report) {
                if !mixed_over_entities.contains(&key) {
                    all_too_large.insert(key);
                }
            }
            all_findings.extend(
                baseline::entries(&inc.report, &[])
                    .into_iter()
                    .map(Kill::from)
                    .filter(|e| !ob.too_large.contains(&kill_slice_key(e))),
            );
        }
    }

    // 3. Reconstruct `changed` in canonical slice order.
    let mut changed = Vec::with_capacity(all_changed.len());
    for (entity, key) in check::slice_keys(&loaded.ir) {
        if keep(entity) && all_changed.remove(&key) {
            changed.push(key);
        }
    }
    changed.extend(all_changed);

    Ok((
        Checked {
            changed,
            too_large: all_too_large,
            findings: all_findings,
        },
        work,
    ))
}

/// Checks selected `[[refinements]]` slices that changed between the original
/// and `loaded`, skipping any refinement that already went over budget or was
/// already violated on the original project and never rebuilding unbuilt
/// original refinements.
fn check_refinements(
    loaded: &crate::Loaded,
    project_root: &Path,
    opts: &check::Options,
    orig: &OriginalState,
    orig_refs: &OriginalRefinements,
    ref_end: Instant,
) -> Result<(Checked, MutantWork), String> {
    check::validate_scopes(&loaded.ir, &opts.scope, &opts.entity_scopes)
        .map_err(|e| e.to_string())?;
    let mut work = MutantWork::default();
    let mut changed_set: BTreeSet<String> = orig_refs.unbuilt.iter().cloned().collect();
    let mut too_large: BTreeSet<String> = BTreeSet::new();
    let mut findings: Vec<Kill> = Vec::new();

    let buildable: Vec<RefinementConfig> = orig_refs
        .selected
        .iter()
        .filter(|cfg| {
            cfg.target_entity().is_ok_and(|entity| {
                !orig_refs
                    .unbuilt
                    .contains(&format!("{entity}: refinement/{}", cfg.name))
            })
        })
        .cloned()
        .collect();

    if !buildable.is_empty() {
        let mutant_slices = check::refine::slices_of(
            &loaded.ir,
            project_root,
            &buildable,
            opts,
            &|_| true,
            Some((&opts.budget, ref_end)),
        )
        .map_err(|e| e.to_string())?;

        let mut to_check: Vec<check::refine::RefinementSlice> = Vec::new();
        for slice in mutant_slices {
            let key = slice.key();
            work.built.push(key.clone());
            let changed = slice.is_over() || orig_refs.slices.get(&key) != Some(&slice);
            if !changed {
                continue;
            }
            changed_set.insert(key.clone());
            if orig.too_large.contains(&key) || orig.violated_refinements.contains(&key) {
                // Already over budget or already violated on the original:
                // skip checker work (single-counterexample refinement checks
                // cannot soundly diff against an already-violated baseline).
                continue;
            }
            if slice.is_over() {
                // Hit build budget on the mutant: no verdict (`unknown`).
                too_large.insert(key);
                continue;
            }
            work.checked.push(key);
            to_check.push(slice);
        }

        if !to_check.is_empty() {
            let slice_refs: Vec<&check::refine::RefinementSlice> = to_check.iter().collect();
            let mut reports = check::refine::check_slices_isolated(
                &slice_refs,
                &opts.checker,
                &opts.budget,
                ref_end,
            )
            .map_err(|e| e.to_string())?;
            let opaque_positions = uncovered_positions(&loaded.ir.uncovered);
            for rep in &mut reports {
                for f in &mut rep.findings {
                    f.function = Some(loaded.functions.name(&f.at));
                }
                let key = format!("{}: refinement/{}", rep.entity, rep.name);
                if rep.verdict == Verdict::TooLarge {
                    too_large.insert(key);
                } else if rep.verdict == Verdict::Violated {
                    findings.extend(refinement_kills(rep, &opaque_positions));
                }
            }
        }
    }

    let mut changed = Vec::with_capacity(changed_set.len());
    for cfg in &orig_refs.selected {
        if let Ok(entity) = cfg.target_entity() {
            let key = format!("{entity}: refinement/{}", cfg.name);
            if changed_set.remove(&key) {
                changed.push(key);
            }
        }
    }
    changed.extend(changed_set);

    Ok((
        Checked {
            changed,
            too_large,
            findings,
        },
        work,
    ))
}

/// Builds `check::Slice` ONLY for the built-in slices of `mixed_entities`
/// (never compiling any unselected or other entity), preserving every other
/// entity's status field name inside `Entity::fields` so `summaries::resolve`
/// behaves identically to `check_since_of`.
fn builtin_slices_for_mixed(
    ir: &Ir,
    mixed_entities: &BTreeSet<String>,
    opts: &check::Options,
) -> Vec<check::Slice> {
    let mut builtin_ir = ir.clone();
    builtin_ir.promises.clear();
    for entity in &mut builtin_ir.entities {
        if !mixed_entities.contains(&entity.name)
            && let Some(sf) = entity.status.take()
            && !entity.fields.iter().any(|f| f.name == sf.field)
        {
            entity.fields.push(NumField {
                name: sf.field,
                enum_name: Some(sf.enum_name),
                values: entity.states.iter().map(|s| s.name.clone()).collect(),
                at: sf.at,
                scale: None,
            });
        }
    }
    let build_seconds = opts.budget.seconds.saturating_mul(4).max(30);
    let build_budget = check::Budget {
        seconds: build_seconds,
        total: build_seconds.saturating_mul((mixed_entities.len() as u64).max(1)),
        states: opts.budget.states,
        exit: opts.budget.exit,
    };
    check::slices_budgeted_with_scopes(
        &builtin_ir,
        opts.instances,
        opts.values,
        opts.rows,
        opts.symmetry,
        &opts.scope,
        &opts.entity_scopes,
        &build_budget,
    )
    .into_iter()
    .map(|s| s.budgeted(&opts.budget))
    .collect()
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

    // Only cache selected slices that are actually needed:
    // 1. over-budget slices that built within budget on the original (`runs > 0`),
    // 2. under-budget promises belonging to a mixed over-budget entity (whose
    //    built-in slice is in `orig_too_large`).
    let wanted: BTreeSet<String> = check::slice_keys(orig_ir)
        .into_iter()
        .filter(|(e, k)| {
            keep(e)
                && !unbuilt.contains(k)
                && (orig_too_large.contains(k) || orig_too_large.contains(*e))
        })
        .map(|(_, k)| k)
        .collect();
    let (orig_slices, cache_built) = if wanted.is_empty() {
        (BTreeMap::new(), Vec::new())
    } else {
        // Every slice in `wanted` is selected AND built within budget on the
        // original (`runs > 0`). Build with a generous compilation deadline
        // and re-stamp `opts.budget` so `orig_slices[k]` has `over: None`
        // (ensuring any mutant slice hitting `Over::Time` compares unequal),
        // compiling ONLY `wanted` slices (never unselected or `unbuilt` ones).
        let build_seconds = opts.budget.seconds.saturating_mul(4).max(30);
        let build_budget = check::Budget {
            seconds: build_seconds,
            total: build_seconds.saturating_mul((wanted.len() as u64).max(1)),
            states: opts.budget.states,
            exit: opts.budget.exit,
        };
        let (mut slices, built) = slices_budgeted_of(orig_ir, opts, &build_budget, &wanted);
        let mut timed_out = Vec::new();
        for (key, slice) in &mut slices {
            if slice.over.is_some() {
                timed_out.push(key.clone());
            } else {
                slice.budget = (opts.budget.seconds, opts.budget.total, opts.budget.states);
            }
        }
        for key in timed_out {
            slices.remove(&key);
            // Only move genuinely over-budget slices into `unbuilt`; an
            // under-budget mixed-entity promise removed from `orig_slices`
            // safely falls back to re-checking via `check_since_of` without
            // falsely marking it changed on every IR-changing mutant.
            if orig_too_large.contains(&key) {
                unbuilt.insert(key);
            }
        }
        (slices, built)
    };

    OverBudget {
        too_large: orig_too_large.clone(),
        unbuilt,
        orig_slices,
        cache_built,
    }
}

/// Builds [`SelectedSlice`] fingerprints ONLY for slice keys in `wanted`
/// (skipping all unselected entities and `unbuilt` slices completely), using
/// the full intact `ir.entities` so `summaries::resolve` and related-row
/// rewriting match `check::check_since_of` identically.
fn slices_budgeted_of(
    ir: &Ir,
    opts: &check::Options,
    budget: &check::Budget,
    wanted: &BTreeSet<String>,
) -> (BTreeMap<String, SelectedSlice>, Vec<String>) {
    if wanted.is_empty() {
        return (BTreeMap::new(), Vec::new());
    }
    let end = Instant::now() + Duration::from_secs(budget.total);
    let bound = || {
        Some(check::run::Budget {
            states: budget.states,
            deadline: end.min(Instant::now() + Duration::from_secs(budget.seconds)),
        })
    };
    let budget_tuple = (budget.seconds, budget.total, budget.states);

    let default_scoped = (!opts.scope.is_empty()).then(|| opts.scope.apply_shared(ir));
    let mut per_entity_scoped: BTreeMap<String, (Vec<Entity>, Vec<std::sync::Arc<Process>>)> =
        BTreeMap::new();
    for (name, es) in &opts.entity_scopes {
        if !es.is_empty() {
            per_entity_scoped.insert(name.clone(), es.apply_shared(ir));
        }
    }

    let mut out = BTreeMap::new();
    let mut built = Vec::new();

    for raw_entity in ir
        .entities
        .iter()
        .filter(|e| e.status.is_some() && wanted.contains(&e.name))
    {
        let eff_scope = opts.scope_for(&raw_entity.name);
        let (ir_entities, processes): (&[Entity], check::model::Processes<'_>) =
            if eff_scope.is_empty() {
                (
                    ir.entities.as_slice(),
                    check::model::Processes::Plain(&ir.processes),
                )
            } else if let Some((entities, shared)) = per_entity_scoped.get(&raw_entity.name) {
                (entities.as_slice(), check::model::Processes::Shared(shared))
            } else if let Some((entities, shared)) = &default_scoped {
                (entities.as_slice(), check::model::Processes::Shared(shared))
            } else {
                (
                    ir.entities.as_slice(),
                    check::model::Processes::Plain(&ir.processes),
                )
            };
        let Some(entity) = ir_entities.iter().find(|e| e.name == raw_entity.name) else {
            continue;
        };
        built.push(entity.name.clone());
        let ir_ref = check::model::IrRef {
            ir: ir.ir,
            entities: ir_entities,
            processes,
            transition_tables: &ir.transition_tables,
            promises: &ir.promises,
            providers: &ir.providers,
        };
        let model = check::model::compile_collapsed(
            ir_ref,
            entity,
            opts.instances,
            opts.values,
            check::model::Target::Status,
            1,
            false,
            bound(),
        );
        let kept = model.as_ref().map(model_kept).unwrap_or_default();
        let kept_procs: Vec<Process> = processes
            .iter()
            .enumerate()
            .filter(|(i, p)| kept.contains(i) || op_names_entity(&p.body, &entity.name))
            .map(|(_, p)| p.clone())
            .collect();
        let slice_entities = vec![entity.clone()];
        let excluded = (!eff_scope.is_empty())
            .then(|| excluded_for_slice(ir, &slice_entities, None, eff_scope));
        out.insert(
            entity.name.clone(),
            SelectedSlice {
                ir_version: ir.ir,
                entities: slice_entities,
                processes: kept_procs,
                transition_tables: ir
                    .transition_tables
                    .iter()
                    .filter(|t| t.entity == entity.name)
                    .cloned()
                    .collect(),
                promises: Vec::new(),
                providers: ir
                    .providers
                    .iter()
                    .filter(|p| p.entity == entity.name)
                    .cloned()
                    .collect(),
                instances: opts.instances,
                values: None,
                rows: 1,
                symmetry: opts.symmetry,
                budget: budget_tuple,
                excluded,
                over: model.err(),
            },
        );
    }

    for promise in &ir.promises {
        let key = format!("{}: {}", promise.entity, promise.name);
        if !wanted.contains(&key) {
            continue;
        }
        let eff_scope = opts.scope_for(&promise.entity);
        let (ir_entities, processes): (&[Entity], check::model::Processes<'_>) =
            if eff_scope.is_empty() {
                (
                    ir.entities.as_slice(),
                    check::model::Processes::Plain(&ir.processes),
                )
            } else if let Some((entities, shared)) = per_entity_scoped.get(&promise.entity) {
                (entities.as_slice(), check::model::Processes::Shared(shared))
            } else if let Some((entities, shared)) = &default_scoped {
                (entities.as_slice(), check::model::Processes::Shared(shared))
            } else {
                (
                    ir.entities.as_slice(),
                    check::model::Processes::Plain(&ir.processes),
                )
            };
        let Some(entity) = ir_entities.iter().find(|e| e.name == promise.entity) else {
            continue;
        };
        built.push(key.clone());
        let ir_ref = check::model::IrRef {
            ir: ir.ir,
            entities: ir_entities,
            processes,
            transition_tables: &ir.transition_tables,
            promises: &ir.promises,
            providers: &ir.providers,
        };
        let model = check::model::compile_collapsed(
            ir_ref,
            entity,
            opts.instances,
            opts.values,
            check::model::Target::Promise(promise),
            opts.rows,
            false,
            bound(),
        );
        let kept = match &model {
            Ok(m) => model_kept(m),
            Err(_) => processes
                .iter()
                .enumerate()
                .filter(|(_, p)| op_names_entity(&p.body, &entity.name))
                .map(|(i, _)| i)
                .collect(),
        };
        let (multi, msgs) = match &model {
            Ok(m) => (m.multi(), m.msgs > 0),
            Err(_) => (true, true),
        };
        let mut terms = Vec::new();
        if let Rule::Holds(holds) = &promise.rule {
            holds.counts(&mut terms);
        }
        let mut slice_entities = vec![entity.clone()];
        for r in promise.related() {
            if let Some(e) = ir_entities.iter().find(|e| e.name == r.entity)
                && !slice_entities.iter().any(|x| x.name == e.name)
            {
                slice_entities.push(e.clone());
            }
        }
        let mut writers = BTreeSet::new();
        if multi {
            let mut todo: Vec<&str> = entity.relations.iter().map(|r| r.entity.as_str()).collect();
            while let Some(name) = todo.pop() {
                if slice_entities.iter().any(|e| e.name == name) {
                    continue;
                }
                if let Some(e) = ir_entities.iter().find(|e| e.name == name) {
                    todo.extend(e.relations.iter().map(|r| r.entity.as_str()));
                    slice_entities.push(e.clone());
                }
            }
            for (i, p) in processes.iter().enumerate() {
                if slice_entities[1..]
                    .iter()
                    .any(|e| op_changes_entity(&p.body, &e.name))
                {
                    writers.insert(i);
                }
            }
        }
        if terms.iter().any(|t| matches!(t, Term::Count { .. })) {
            let mut names: Vec<String> = terms
                .iter()
                .filter_map(|t| match t {
                    Term::Count { count } => Some(count.entity.clone()),
                    _ => None,
                })
                .collect();
            if msgs {
                names.extend(
                    processes
                        .iter()
                        .filter_map(|p| p.delivery.as_ref())
                        .map(|d| d.entity.clone()),
                );
            }
            for name in names {
                if !slice_entities.iter().any(|e| e.name == name)
                    && let Some(e) = ir_entities.iter().find(|e| e.name == name)
                {
                    slice_entities.push(e.clone());
                }
            }
        }
        let kept_procs: Vec<Process> = processes
            .iter()
            .enumerate()
            .filter(|(i, _)| kept.contains(i) || writers.contains(i))
            .map(|(_, p)| p.clone())
            .collect();
        let excluded = (!eff_scope.is_empty())
            .then(|| excluded_for_slice(ir, &slice_entities, Some(promise), eff_scope));
        let rows = match &model {
            Ok(m) => m.rows,
            Err(_) if promise.rows.len() == 2 => opts.rows.max(2),
            Err(_) => 1,
        };
        out.insert(
            key,
            SelectedSlice {
                ir_version: ir.ir,
                entities: slice_entities,
                processes: kept_procs,
                transition_tables: Vec::new(),
                promises: vec![promise.clone()],
                providers: ir
                    .providers
                    .iter()
                    .filter(|p| p.entity == entity.name)
                    .cloned()
                    .collect(),
                instances: opts.instances,
                values: Some(opts.values),
                rows,
                symmetry: opts.symmetry,
                budget: budget_tuple,
                excluded,
                over: model.err(),
            },
        );
    }

    (out, built)
}

fn model_kept(model: &check::model::Model) -> BTreeSet<usize> {
    let collapsed = model.collapsed.iter().map(|(pid, _)| *pid);
    let dropped = model
        .havoc
        .iter()
        .flat_map(|h| &h.dropped)
        .map(|(pid, _)| *pid);
    model
        .procs
        .iter()
        .map(|p| p.pid)
        .chain(collapsed)
        .chain(dropped)
        .map(|pid| pid - 1)
        .collect()
}

fn excluded_for_slice(
    ir: &Ir,
    slice_entities: &[Entity],
    promise: Option<&UserPromise>,
    scope: &check::Scope,
) -> Vec<check::report::Excluded> {
    let mut entities: Vec<&str> = slice_entities.iter().map(|e| e.name.as_str()).collect();
    let mut counts_calls = false;
    if let Some(UserPromise {
        rule: Rule::Holds(holds),
        ..
    }) = promise
    {
        let mut terms = Vec::new();
        holds.counts(&mut terms);
        counts_calls = terms.iter().any(|t| matches!(t, Term::Calls { .. }));
        if terms.iter().any(|t| matches!(t, Term::Count { .. })) {
            entities.extend(
                ir.processes
                    .iter()
                    .filter_map(|p| p.delivery.as_ref())
                    .map(|d| d.entity.as_str()),
            );
        }
    }
    let keeps = |ops: &[Op]| {
        entities.iter().any(|e| op_names_entity(ops, e))
            || any_op(ops, &|op| match op {
                Op::Lock {
                    lock:
                        Lock::Key {
                            key: Key::Known { parts, .. },
                        },
                    ..
                } => parts.iter().all(|part| match part {
                    KeyPart::Row { row, .. } => entities.contains(&row.as_str()),
                    KeyPart::Text(_) => true,
                }),
                Op::Call { .. } => counts_calls,
                Op::Write { related, .. } => related
                    .iter()
                    .any(|r| entities.contains(&r.entity.as_str())),
                _ => false,
            })
    };
    ir.processes
        .iter()
        .filter(|p| {
            !scope.admits(p)
                && (keeps(&p.body)
                    || p.delivery
                        .as_ref()
                        .is_some_and(|d| entities.contains(&d.entity.as_str())))
        })
        .map(|p| check::report::Excluded {
            process: p.id.clone(),
            trigger: p.trigger.clone(),
            at: p.at.clone(),
            writes: entities.iter().any(|e| op_writes_entity(&p.body, e)),
        })
        .collect()
}

/// Sound IR-level over-approximation: returns `false` ONLY when it is
/// guaranteed that no slice (built-in, user promise, or refinement) of any
/// entity matched by `target_pred` can differ between `orig_ir` and
/// `mutant_ir` (nor fail scope validation). Never builds any model.
fn ir_diff_may_affect_entities(
    orig_ir: &Ir,
    mutant_ir: &Ir,
    scope: &check::Scope,
    entity_scopes: &BTreeMap<String, check::Scope>,
    refinements: &[RefinementConfig],
    target_pred: &dyn Fn(&str) -> bool,
) -> bool {
    let mut target_entities = BTreeSet::new();
    let mut counts_calls = false;
    let mut counts_rows = false;
    let mut lease_fields = BTreeSet::new();

    for r in refinements {
        if let Ok(entity) = r.target_entity()
            && target_pred(entity)
        {
            target_entities.insert(entity.to_owned());
        }
    }

    for ir in [orig_ir, mutant_ir] {
        for e in &ir.entities {
            if target_pred(&e.name)
                && (e.status.is_some() || ir.promises.iter().any(|p| p.entity == e.name))
            {
                target_entities.insert(e.name.clone());
            }
        }
        for p in &ir.promises {
            if !target_pred(&p.entity) {
                continue;
            }
            target_entities.insert(p.entity.clone());
            for r in p.related() {
                target_entities.insert(r.entity.clone());
            }
            match &p.rule {
                Rule::Holds(holds) => {
                    let mut terms = Vec::new();
                    holds.counts(&mut terms);
                    if terms.iter().any(|t| matches!(t, Term::Calls { .. })) {
                        counts_calls = true;
                    }
                    for t in terms {
                        if let Term::Count { count } = t {
                            counts_rows = true;
                            target_entities.insert(count.entity.clone());
                        }
                    }
                }
                Rule::Lease(l) => {
                    lease_fields.insert(l.field.clone());
                }
            }
        }
    }
    if counts_rows {
        for ir in [orig_ir, mutant_ir] {
            for p in &ir.processes {
                if let Some(d) = &p.delivery {
                    target_entities.insert(d.entity.clone());
                }
            }
        }
    }
    // Transitively close over entity relations (for multi-row promises and
    // related-row lookups/locks).
    loop {
        let mut grew = false;
        let snapshot: Vec<String> = target_entities.iter().cloned().collect();
        for ir in [orig_ir, mutant_ir] {
            for name in &snapshot {
                if let Some(e) = ir.entities.iter().find(|e| e.name == *name) {
                    for rel in &e.relations {
                        grew |= target_entities.insert(rel.entity.clone());
                    }
                }
            }
        }
        if !grew {
            break;
        }
    }

    if target_entities.is_empty() && !counts_calls && lease_fields.is_empty() {
        return false;
    }
    if orig_ir.ir != mutant_ir.ir {
        return true;
    }
    let has_decimal = |ir: &Ir| {
        ir.entities
            .iter()
            .any(|e| e.fields.iter().any(|f| f.scale.is_some()))
    };
    if has_decimal(orig_ir) != has_decimal(mutant_ir) {
        return true;
    }
    for name in &target_entities {
        let a = orig_ir.entities.iter().find(|e| e.name == *name);
        let b = mutant_ir.entities.iter().find(|e| e.name == *name);
        if a != b {
            return true;
        }
    }
    let orig_tables: Vec<&TransitionTable> = orig_ir
        .transition_tables
        .iter()
        .filter(|t| target_entities.contains(&t.entity))
        .collect();
    let mut_tables: Vec<&TransitionTable> = mutant_ir
        .transition_tables
        .iter()
        .filter(|t| target_entities.contains(&t.entity))
        .collect();
    if orig_tables != mut_tables {
        return true;
    }
    let orig_promises: Vec<&UserPromise> = orig_ir
        .promises
        .iter()
        .filter(|p| target_pred(&p.entity))
        .collect();
    let mut_promises: Vec<&UserPromise> = mutant_ir
        .promises
        .iter()
        .filter(|p| target_pred(&p.entity))
        .collect();
    if orig_promises != mut_promises {
        return true;
    }
    let orig_providers: Vec<&Provider> = orig_ir
        .providers
        .iter()
        .filter(|p| target_entities.contains(&p.entity))
        .collect();
    let mut_providers: Vec<&Provider> = mutant_ir
        .providers
        .iter()
        .filter(|p| target_entities.contains(&p.entity))
        .collect();
    if orig_providers != mut_providers {
        return true;
    }

    let mut provider_entities: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for ir in [orig_ir, mutant_ir] {
        for prov in &ir.providers {
            provider_entities
                .entry(prov.name.as_str())
                .or_default()
                .insert(prov.entity.as_str());
        }
    }

    let process_may_affect = |p: &Process| -> bool {
        if p.delivery
            .as_ref()
            .is_some_and(|d| target_entities.contains(&d.entity))
        {
            return true;
        }
        if let Some(cb) = &p.callback {
            let hits = provider_entities
                .get(cb.provider.as_str())
                .is_none_or(|es| es.iter().any(|e| target_entities.contains(*e)));
            if hits {
                return true;
            }
        }
        any_op(&p.body, &|op| {
            match op {
            Op::Create { entity, .. }
            | Op::Read { entity, .. }
            | Op::ReadMany { entity, .. }
            | Op::Aggregate { entity, .. }
            | Op::Havoc { entity, .. }
            | Op::Claim { entity, .. }
            | Op::Lock {
                lock: Lock::Row { entity, .. },
                ..
            } => target_entities.contains(entity),
            Op::Write {
                entity,
                related,
                matches,
                set,
                ..
            } => {
                target_entities.contains(entity)
                    || related.iter().any(|r| target_entities.contains(&r.entity))
                    || (!lease_fields.is_empty()
                        && (matches.iter().any(|m| lease_fields.contains(&m.field))
                            || set.keys().any(|f| lease_fields.contains(f))))
            }
            Op::Lock {
                lock: Lock::Key { key },
                ..
            } => match key {
                Key::Unknown => true,
                Key::Known { parts, .. } => {
                    parts.iter().all(|part| match part {
                        KeyPart::Text(_) => true,
                        KeyPart::Row { row, .. } => target_entities.contains(row),
                    }) || parts.iter().any(|part| {
                        matches!(part, KeyPart::Row { row, .. } if target_entities.contains(row))
                    })
                }
            },
            Op::Ask { provider, .. } => provider_entities
                .get(provider.as_str())
                .is_none_or(|es| es.iter().any(|e| target_entities.contains(*e))),
            Op::Call { .. } => counts_calls,
            Op::If { cond, .. } => {
                !lease_fields.is_empty() && cond_mentions_lease(cond, &lease_fields)
            }
            Op::Transaction { .. }
            | Op::ForEach { .. }
            | Op::Block { .. }
            | Op::Throw { .. }
            | Op::Leave { .. } => false,
        }
        })
    };

    let orig_rel: Vec<&Process> = orig_ir
        .processes
        .iter()
        .filter(|p| process_may_affect(p))
        .collect();
    let mut_rel: Vec<&Process> = mutant_ir
        .processes
        .iter()
        .filter(|p| process_may_affect(p))
        .collect();
    if orig_rel != mut_rel {
        return true;
    }
    if check::validate_scopes(mutant_ir, scope, entity_scopes).is_err() {
        return true;
    }
    false
}

fn cond_mentions_lease(cond: &Cond, lease_fields: &BTreeSet<String>) -> bool {
    match cond {
        Cond::Elapsed { stamp, .. } => lease_fields
            .iter()
            .any(|f| stamp.ends_with(&format!(".{f}"))),
        Cond::Not(c) => cond_mentions_lease(c, lease_fields),
        Cond::And(cs) | Cond::Or(cs) => cs.iter().any(|c| cond_mentions_lease(c, lease_fields)),
        _ => false,
    }
}

fn any_op(ops: &[Op], f: &dyn Fn(&Op) -> bool) -> bool {
    ops.iter().any(|op| {
        f(op)
            || match op {
                Op::Transaction { body, .. }
                | Op::ForEach { body, .. }
                | Op::Block { body, .. } => any_op(body, f),
                Op::If {
                    then, otherwise, ..
                } => any_op(then, f) || any_op(otherwise, f),
                Op::Create { .. }
                | Op::Read { .. }
                | Op::ReadMany { .. }
                | Op::Write { .. }
                | Op::Aggregate { .. }
                | Op::Havoc { .. }
                | Op::Lock { .. }
                | Op::Claim { .. }
                | Op::Throw { .. }
                | Op::Leave { .. }
                | Op::Ask { .. }
                | Op::Call { .. } => false,
            }
    })
}

fn op_names_entity(ops: &[Op], entity: &str) -> bool {
    any_op(ops, &|op| match op {
        Op::Create { entity: e, .. }
        | Op::Read { entity: e, .. }
        | Op::ReadMany { entity: e, .. }
        | Op::Write { entity: e, .. }
        | Op::Aggregate { entity: e, .. }
        | Op::Havoc { entity: e, .. }
        | Op::Claim { entity: e, .. }
        | Op::Lock {
            lock: Lock::Row { entity: e, .. },
            ..
        } => e == entity,
        Op::Lock {
            lock: Lock::Key { key },
            ..
        } => match key {
            Key::Unknown => false,
            Key::Known { parts, .. } => parts
                .iter()
                .any(|p| matches!(p, KeyPart::Row { row, .. } if row == entity)),
        },
        _ => false,
    })
}

fn op_changes_entity(ops: &[Op], entity: &str) -> bool {
    any_op(ops, &|op| {
        matches!(
            op,
            Op::Write { entity: e, .. } | Op::Havoc { entity: e, .. } if e == entity
        )
    })
}

fn op_writes_entity(ops: &[Op], entity: &str) -> bool {
    op_changes_entity(ops, entity)
        || any_op(ops, &|op| {
            matches!(
                op,
                Op::Create { entity: e, .. } | Op::Claim { entity: e, .. } if e == entity
            ) || matches!(op, Op::Call { .. })
        })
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
    let (uncovered, havoc_calls, same_ir, unselected_may_read, check) = match obs {
        Observed::LoadErr(err) => return no_verdict(Status::Invalid, first_line(&err)),
        Observed::ToolErr(err) => return no_verdict(Status::Unknown, first_line(&err)),
        Observed::Extracted {
            uncovered,
            havoc_calls,
            same_ir,
            unselected_may_read,
            check,
        } => (uncovered, havoc_calls, same_ir, unselected_may_read, check),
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
    // model the original could not finish — or in a refinement that already
    // failed on the original (single-counterexample short-circuit) — is not
    // known to be new.
    let mut left = orig.findings.clone();
    let mut new = Vec::new();
    for entry in checked.findings {
        let slice_key = kill_slice_key(&entry);
        match left.get_mut(&finding_name(&entry)) {
            Some(n) if *n > 0 => *n -= 1,
            _ if orig.too_large.contains(&slice_key)
                || orig.violated_refinements.contains(&slice_key) => {}
            _ => new.push(entry),
        }
    }
    // A finding at code the extractor does not follow is the model's
    // "anything may happen" there, not a promise noticing the mutation.
    let (opaque, killed_by): (Vec<Kill>, Vec<Kill>) = new.into_iter().partition(|e| e.opaque);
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

    let pre_violated: Vec<&str> = covered_by
        .iter()
        .filter(|k| orig.violated_refinements.contains(*k))
        .map(String::as_str)
        .collect();
    if !pre_violated.is_empty() {
        let why = format!(
            "already violated on the original: {}",
            pre_violated.join(", ")
        );
        return Decision {
            status: Status::Unknown,
            covered_by,
            killed_by: Vec::new(),
            why: Some(why),
        };
    }

    if covered_by.is_empty() {
        // The IR changed. With `--entity` the models left out were never
        // built; if one of them may read the mutated code, we cannot say
        // `not_covered`. When none of them can read it either, no model in the
        // project changed (`not_covered`).
        if orig.scoped && unselected_may_read {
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

/// Multiset of `(file, why)` for non-exact not-covered entries, ignoring line
/// and column because a mutation may shift columns. Exact omissions are left
/// out so an exact entry on the original can never cancel a new non-exact
/// entry on a mutant.
fn uncovered_multiset(uncovered: &[Uncovered]) -> BTreeMap<(String, String), usize> {
    counted(
        uncovered
            .iter()
            .filter(|u| !u.exact)
            .map(|u| (u.at.file.clone(), u.why.clone())),
    )
}

/// Why the mutant is `not_modeled`, if it introduced a non-exact not-covered
/// entry or more calls not followed than the original. Entries marked
/// `exact: true` match database runtime semantics when left out of the IR and
/// do not withhold a verdict.
fn not_modeled_why(
    orig: &OriginalState,
    uncovered: &[Uncovered],
    havoc_calls: usize,
) -> Option<String> {
    let mut remaining = orig.uncovered.clone();
    let mut extra = Vec::new();
    for u in uncovered {
        if u.exact {
            continue;
        }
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

/// Exact `(file, line, column)` positions of all non-exact extractor
/// `uncovered` entries, used to mark refinement findings at unfollowed code as
/// `opaque`.
fn uncovered_positions(uncovered: &[Uncovered]) -> BTreeSet<(String, u32, u32)> {
    uncovered
        .iter()
        .filter(|u| !u.exact)
        .map(|u| (u.at.file.clone(), u.at.line, u.at.column))
        .collect()
}

/// Converts a violated [`check::RefinementReport`]'s findings into line-free,
/// deterministic [`Kill`] entries (matching `baseline::entries` discipline
/// without weakening `anabasis.baseline.toml`'s refusal of `refinement/...`).
fn refinement_kills(
    report: &check::RefinementReport,
    opaque_positions: &BTreeSet<(String, u32, u32)>,
) -> Vec<Kill> {
    if report.verdict != Verdict::Violated {
        return Vec::new();
    }
    let promise = format!("refinement/{}", report.name);
    report
        .findings
        .iter()
        .map(|f| {
            let opaque = opaque_positions.contains(&(f.at.file.clone(), f.at.line, f.at.column))
                || f.trace.iter().any(|s| {
                    opaque_positions.contains(&(s.at.file.clone(), s.at.line, s.at.column))
                        || s.what.contains("runs code anabasis cannot follow")
                });
            Kill {
                promise: promise.clone(),
                entity: report.entity.clone(),
                file: Some(f.at.file.clone()),
                function: Some(
                    f.function
                        .clone()
                        .unwrap_or_else(|| baseline::TOP_LEVEL.to_owned()),
                ),
                transition: None,
                state: None,
                dead: None,
                kind: Some(f.kind),
                property: Some(f.property.clone()),
                opaque,
            }
        })
        .collect()
}

/// The slice key of every built-in or user-promise slice that went over its
/// budget in `report`.
fn builtin_too_large_slices(report: &check::Report) -> BTreeSet<String> {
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

/// The `Slice::key` / `RefinementSlice::key` of every slice that went over its
/// budget in `report`.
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
    let refinements = report
        .refinements
        .iter()
        .filter(|r| r.verdict == Verdict::TooLarge)
        .map(|r| format!("{}: refinement/{}", r.entity, r.name));
    entities.chain(promises).chain(refinements).collect()
}

/// What a finding is compared by: its name without `opaque`, which says
/// whether a not-covered entry sits at the finding's line and column, not what
/// the finding is. A mutant that moves either would otherwise turn a finding
/// the original has into a new one.
fn finding_name(entry: &Kill) -> Kill {
    Kill {
        opaque: false,
        ..entry.clone()
    }
}

/// Maps a finding entry to the slice key that owns it: `Entity` for a built-in
/// promise, `Entity: name` for `promise/name`, and `Entity: refinement/name`
/// for `refinement/name`.
fn kill_slice_key(entry: &Kill) -> String {
    if let Some(name) = entry.promise.strip_prefix("promise/") {
        format!("{}: {name}", entry.entity)
    } else if entry.promise.starts_with("refinement/") {
        format!("{}: {}", entry.entity, entry.promise)
    } else {
        entry.entity.clone()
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

    fn entry(promise: &str, entity: &str, func: &str) -> Kill {
        Kill {
            promise: promise.into(),
            entity: entity.into(),
            file: Some("src/a.ts".into()),
            function: Some(func.into()),
            transition: None,
            state: None,
            dead: None,
            kind: None,
            property: None,
            opaque: false,
        }
    }

    fn refine_entry(
        name: &str,
        entity: &str,
        func: &str,
        kind: check::RefinementViolationKind,
        property: &str,
    ) -> Kill {
        Kill {
            promise: format!("refinement/{name}"),
            entity: entity.into(),
            file: Some("src/ledger.ts".into()),
            function: Some(func.into()),
            transition: None,
            state: None,
            dead: None,
            kind: Some(kind),
            property: Some(property.into()),
            opaque: false,
        }
    }

    fn orig_empty() -> OriginalState {
        OriginalState {
            findings: BTreeMap::new(),
            too_large: BTreeSet::new(),
            violated_refinements: BTreeSet::new(),
            uncovered: BTreeMap::new(),
            havoc_calls: 0,
            scoped: false,
        }
    }

    fn uncovered(file: &str, line: u32, column: u32, why: &str) -> Uncovered {
        Uncovered::new(loc(file, line, column), why)
    }

    fn exact_uncovered(file: &str, line: u32, column: u32, why: &str) -> Uncovered {
        Uncovered::exact(loc(file, line, column), why)
    }

    #[test]
    fn decide_table_covers_every_rule_and_ordering() {
        let f_order = entry("transition-is-guarded", "Order", "OrdersService.advance");
        let f_wallet = entry(
            "promise/closed-wallet-is-empty",
            "Wallet",
            "WalletsService.close",
        );
        let f_ref_inv = refine_entry(
            "ledger-balance",
            "LedgerAccount",
            "closeAccount",
            check::RefinementViolationKind::Invariant,
            "LedgerStrong!ClosedIsEmpty",
        );
        let f_ref_step = refine_entry(
            "ledger-balance",
            "LedgerAccount",
            "closeAccount",
            check::RefinementViolationKind::Step,
            "[][LedgerStrong!Next]_vars",
        );
        let u_orig = uncovered("src/a.ts", 10, 5, "raw SQL");
        let u_shifted = uncovered("src/a.ts", 10, 12, "raw SQL");
        let u_new = uncovered("src/a.ts", 20, 3, "dynamic call");
        let u_exact = exact_uncovered("src/a.ts", 30, 5, "lock outside tx");
        let u_non_exact_same_text = uncovered("src/a.ts", 30, 5, "lock outside tx");

        struct Case {
            name: &'static str,
            orig: OriginalState,
            obs: Observed,
            status: Status,
            covered_by: Vec<&'static str>,
            killed_by: Vec<Kill>,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
                    check: None,
                },
                status: Status::NotModeled,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("src/a.ts:10:12: raw SQL"),
            },
            Case {
                name: "new exact uncovered entry does not withhold killed verdict",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![u_exact.clone()],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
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
                name: "new exact + new non-exact uncovered entry -> not_modeled before killed",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![u_exact.clone(), u_new.clone()],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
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
                name: "original exact entry never cancels a new non-exact entry with same file and why",
                orig: OriginalState {
                    uncovered: uncovered_multiset(std::slice::from_ref(&u_exact)),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![u_non_exact_same_text.clone()],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_order.clone()],
                    })),
                },
                status: Status::NotModeled,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("src/a.ts:30:5: lock outside tx"),
            },
            Case {
                name: "new exact uncovered entry with more havoc calls -> still not_modeled",
                orig: OriginalState {
                    havoc_calls: 1,
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![u_exact.clone()],
                    havoc_calls: 2,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_order.clone()],
                    })),
                },
                status: Status::NotModeled,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("havoc"),
            },
            Case {
                name: "checker error -> unknown with first line",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![Kill {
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![Kill {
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
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["Order".into(), "Wallet: closed-wallet-is-empty".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![
                            Kill {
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
                name: "--entity: the IR changed, no selected model did, excluded entity may read -> unknown",
                orig: OriginalState {
                    scoped: true,
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: true,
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
                name: "--entity: the IR changed, no selected model did, no excluded entity can read -> not_covered",
                orig: OriginalState {
                    scoped: true,
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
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
                name: "external tool error (tsc spawn failure) -> unknown with first line",
                orig: orig_empty(),
                obs: Observed::ToolErr("failed to run tsc\npermission denied".into()),
                status: Status::Unknown,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("failed to run tsc"),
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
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
                    unselected_may_read: false,
                    check: None,
                },
                status: Status::Unknown,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("checker did not run"),
            },
            Case {
                name: "new refinement finding kills mutant",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["LedgerAccount: refinement/ledger-balance".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_ref_inv.clone()],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![f_ref_inv.clone()],
                why_contains: None,
            },
            Case {
                name: "pre-existing refinement violation does not falsely kill",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_ref_inv.clone(), 1)]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["LedgerAccount: refinement/ledger-balance".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_ref_inv.clone()],
                    })),
                },
                status: Status::Survived,
                covered_by: vec!["LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![],
                why_contains: None,
            },
            Case {
                name: "new refinement property in same function kills despite pre-existing violation",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_ref_inv.clone(), 1)]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["LedgerAccount: refinement/ledger-balance".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_ref_step.clone()],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![f_ref_step.clone()],
                why_contains: None,
            },
            Case {
                name: "second refinement finding with same identity (multiplicity 1->2) kills",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_ref_inv.clone(), 1)]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["LedgerAccount: refinement/ledger-balance".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_ref_inv.clone(), f_ref_inv.clone()],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![f_ref_inv.clone()],
                why_contains: None,
            },
            Case {
                name: "opaque refinement finding only -> not_modeled, never killed",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["LedgerAccount: refinement/ledger-balance".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![Kill {
                            opaque: true,
                            ..f_ref_inv.clone()
                        }],
                    })),
                },
                status: Status::NotModeled,
                covered_by: vec!["LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![],
                why_contains: Some("refinement/ledger-balance"),
            },
            Case {
                name: "new uncovered entry with refinement finding -> not_modeled before killed",
                orig: orig_empty(),
                obs: Observed::Extracted {
                    uncovered: vec![u_new.clone()],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["LedgerAccount: refinement/ledger-balance".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_ref_inv.clone()],
                    })),
                },
                status: Status::NotModeled,
                covered_by: vec![],
                killed_by: vec![],
                why_contains: Some("src/a.ts:20:3: dynamic call"),
            },
            Case {
                name: "finding on refinement too large on original does not kill -> unknown",
                orig: OriginalState {
                    too_large: BTreeSet::from(["LedgerAccount: refinement/ledger-balance".into()]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec![
                            "LedgerAccount".into(),
                            "LedgerAccount: refinement/ledger-balance".into(),
                        ],
                        too_large: BTreeSet::new(),
                        findings: vec![f_ref_inv.clone()],
                    })),
                },
                status: Status::Unknown,
                covered_by: vec!["LedgerAccount", "LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![],
                why_contains: Some("LedgerAccount: refinement/ledger-balance"),
            },
            Case {
                name: "finding on refinement already violated on original does not kill -> unknown",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_ref_inv.clone(), 1)]),
                    violated_refinements: BTreeSet::from([
                        "LedgerAccount: refinement/ledger-balance".into(),
                    ]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec!["LedgerAccount: refinement/ledger-balance".into()],
                        too_large: BTreeSet::new(),
                        findings: vec![f_ref_step.clone()],
                    })),
                },
                status: Status::Unknown,
                covered_by: vec!["LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![],
                why_contains: Some("already violated on the original"),
            },
            Case {
                name: "clean promise kills even when refinement on same entity was already violated on original",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_ref_inv.clone(), 1)]),
                    violated_refinements: BTreeSet::from([
                        "LedgerAccount: refinement/ledger-balance".into(),
                    ]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec![
                            "LedgerAccount".into(),
                            "LedgerAccount: refinement/ledger-balance".into(),
                        ],
                        too_large: BTreeSet::new(),
                        findings: vec![
                            f_ref_step.clone(),
                            entry("transition-is-guarded", "LedgerAccount", "closeAccount"),
                        ],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["LedgerAccount", "LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![entry(
                    "transition-is-guarded",
                    "LedgerAccount",
                    "closeAccount",
                )],
                why_contains: None,
            },
            Case {
                name: "already-violated refinement on original does not taint unrelated mutant -> survived",
                orig: OriginalState {
                    findings: BTreeMap::from([(f_ref_inv.clone(), 1)]),
                    violated_refinements: BTreeSet::from([
                        "LedgerAccount: refinement/ledger-balance".into(),
                    ]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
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
                name: "under-budget refinement kills even when built-in entity slice was over budget on original",
                orig: OriginalState {
                    too_large: BTreeSet::from(["LedgerAccount".into()]),
                    ..orig_empty()
                },
                obs: Observed::Extracted {
                    uncovered: vec![],
                    havoc_calls: 0,
                    same_ir: false,
                    unselected_may_read: false,
                    check: Some(Ok(Checked {
                        changed: vec![
                            "LedgerAccount".into(),
                            "LedgerAccount: refinement/ledger-balance".into(),
                        ],
                        too_large: BTreeSet::new(),
                        findings: vec![f_ref_inv.clone()],
                    })),
                },
                status: Status::Killed,
                covered_by: vec!["LedgerAccount", "LedgerAccount: refinement/ledger-balance"],
                killed_by: vec![f_ref_inv.clone()],
                why_contains: None,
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
            let name = entry.file_name();
            if name == "node_modules" || name == "generated" {
                continue;
            }
            let dst = to.join(&name);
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
        let (report, _, work_per_mutant) =
            run_recording_work(&tmp, &Options::default(), mutants).expect("run_recording_work");
        let _ = fs::remove_dir_all(&tmp);

        let over = "Queue: paused-queue-runs-nothing";
        assert_eq!(report.original.too_large, vec![over]);
        assert_eq!(report.mutants.len(), work_per_mutant.len());

        let mut saw_unknown = false;
        for (outcome, work) in report.mutants.iter().zip(work_per_mutant.iter()) {
            assert!(
                !work.checked.iter().any(|k| k == over),
                "over-budget original slice `{over}` was re-checked on {}: {:?}",
                outcome.id,
                work.checked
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
        let (report, _, work_per_mutant) =
            run_recording_work(&tmp, &Options::default(), mutants).expect("run_recording_work");
        let _ = fs::remove_dir_all(&tmp);

        assert_eq!(report.original.too_large, vec!["Order"]);
        for (outcome, work) in report.mutants.iter().zip(work_per_mutant.iter()) {
            assert!(
                work.checked.is_empty(),
                "over-budget built-in slice `Order` was re-checked on {}: {:?}",
                outcome.id,
                work.checked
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
        let (report, _, work_per_mutant) =
            run_recording_work(&tmp, &Options::default(), mutants).expect("run_recording_work");
        let _ = fs::remove_dir_all(&tmp);

        // Built-in `Order` is over budget while user promise `Order: amount-non-negative` fits.
        assert_eq!(report.original.too_large, vec!["Order"]);
        assert_eq!(report.mutants.len(), work_per_mutant.len());

        let mut saw_killed = false;
        let mut saw_unknown = false;
        for (outcome, work) in report.mutants.iter().zip(work_per_mutant.iter()) {
            assert!(
                !work.checked.iter().any(|k| k == "Order"),
                "over-budget built-in slice `Order` was re-checked on {}: {:?}",
                outcome.id,
                work.checked
            );
            for entry in &outcome.killed_by {
                assert_ne!(
                    kill_slice_key(entry),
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

    #[test]
    fn entity_filter_never_builds_or_checks_unselected_entities_and_skips_unrelated_mutants() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/two-entities");
        let tmp = std::env::temp_dir().join(format!(
            "anabasis-entity-cheap-filter-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        copy_dir_recursive(&root, &tmp);

        let mutants = crate::mutate::generate(&tmp).expect("generate mutants");
        assert!(
            mutants.iter().any(|m| m.at.file.contains("orders"))
                && mutants.iter().any(|m| m.at.file.contains("invoices")),
            "expected mutants in both orders and invoices: {mutants:#?}"
        );

        let opts = Options {
            entities: vec!["Order".into()],
            ..Options::default()
        };
        let (report, cache_built, work_per_mutant) =
            run_recording_work(&tmp, &opts, mutants).expect("run_recording_work");
        assert!(cache_built.is_empty());

        let mut saw_order_killed = false;
        let mut saw_invoice_skipped = false;
        for (outcome, work) in report.mutants.iter().zip(work_per_mutant.iter()) {
            assert!(
                !work.built.iter().any(|k| k == "Invoice")
                    && !work.checked.iter().any(|k| k == "Invoice"),
                "unselected `Invoice` was built or checked on {}: {work:?}",
                outcome.id
            );
            if outcome.mutant.at.file.contains("invoices") {
                saw_invoice_skipped = true;
                assert!(
                    work.built.is_empty() && work.checked.is_empty(),
                    "mutant on unselected `Invoice` must skip building/checking `Order`: {work:?}"
                );
                assert_eq!(outcome.status, Status::Unknown, "{outcome:#?}");
                assert!(
                    outcome
                        .why
                        .as_deref()
                        .is_some_and(|w| w.contains("--entity")),
                    "{outcome:#?}"
                );
            } else {
                saw_order_killed = true;
                assert_eq!(outcome.status, Status::Killed, "{outcome:#?}");
                assert!(
                    work.checked.iter().any(|k| k == "Order"),
                    "mutant on selected `Order` must check `Order`: {work:?}"
                );
            }
        }
        assert!(saw_order_killed);
        assert!(saw_invoice_skipped);

        // Also prove `slices_budgeted_of` skips unselected `Invoice` when
        // selected `Order` goes over budget on the original.
        let toml_path = tmp.join("anabasis.toml");
        let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
        toml.push_str("\n[check.budget]\nstates = 2\n");
        fs::write(&toml_path, toml).expect("write tight budget");

        let mutants = crate::mutate::generate(&tmp).expect("generate mutants");
        let (over_report, cache_built, work_per_mutant) =
            run_recording_work(&tmp, &opts, mutants).expect("run_recording_work over budget");
        let _ = fs::remove_dir_all(&tmp);

        assert_eq!(over_report.original.too_large, vec!["Order"]);
        assert!(
            !cache_built.iter().any(|k| k == "Invoice"),
            "over-budget cache built unselected `Invoice`: {cache_built:?}"
        );
        for (outcome, work) in over_report.mutants.iter().zip(work_per_mutant.iter()) {
            assert!(
                !work.built.iter().any(|k| k == "Invoice")
                    && !work.checked.iter().any(|k| k == "Invoice"),
                "over-budget run built/checked unselected `Invoice` on {}: {work:?}",
                outcome.id
            );
            if outcome.mutant.at.file.contains("invoices") {
                assert!(
                    work.built.is_empty() && work.checked.is_empty(),
                    "unselected `Invoice` mutant must skip compiling over-budget `Order`: {work:?}"
                );
                assert_eq!(outcome.status, Status::Unknown, "{outcome:#?}");
                assert!(
                    outcome
                        .why
                        .as_deref()
                        .is_some_and(|w| w.contains("--entity")),
                    "{outcome:#?}"
                );
            } else {
                assert_eq!(outcome.status, Status::Unknown, "{outcome:#?}");
                assert!(
                    outcome.why.as_deref().is_some_and(|w| w.contains("Order")),
                    "{outcome:#?}"
                );
            }
        }
    }

    #[test]
    fn ir_diff_may_affect_entities_catches_relations_locks_and_ignores_disjoint_entities() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/two-entities");
        let orig = crate::extract(&root).expect("extract two-entities");
        let scope = check::Scope::default();
        let no_entity_scopes = BTreeMap::new();
        let keep_order = |e: &str| e == "Order";
        let keep_invoice = |e: &str| e == "Invoice";

        // Identical IR affects neither.
        assert!(!ir_diff_may_affect_entities(
            &orig,
            &orig,
            &scope,
            &no_entity_scopes,
            &[],
            &keep_order
        ));
        assert!(!ir_diff_may_affect_entities(
            &orig,
            &orig,
            &scope,
            &no_entity_scopes,
            &[],
            &keep_invoice
        ));

        // Mutating an Invoice process affects Invoice, NOT Order.
        let mut mut_inv = orig.clone();
        let inv_proc = mut_inv
            .processes
            .iter_mut()
            .find(|p| p.id.contains("Invoice"))
            .expect("invoice process");
        inv_proc.body.clear();
        assert!(!ir_diff_may_affect_entities(
            &orig,
            &mut_inv,
            &scope,
            &no_entity_scopes,
            &[],
            &keep_order
        ));
        assert!(ir_diff_may_affect_entities(
            &orig,
            &mut_inv,
            &scope,
            &no_entity_scopes,
            &[],
            &keep_invoice
        ));

        // Adding a constant-key advisory lock to an Invoice process CAN block
        // Order (constant keys are global), so Order MUST report `true`!
        let mut mut_const_lock = orig.clone();
        let inv_proc = mut_const_lock
            .processes
            .iter_mut()
            .find(|p| p.id.contains("Invoice"))
            .expect("invoice process");
        inv_proc.body.push(Op::Lock {
            lock: Lock::Key {
                key: Key::Known {
                    func: None,
                    parts: vec![KeyPart::Text("global-lock".into())],
                },
            },
            throws: false,
            at: loc("src/invoices.controller.ts", 1, 1),
            via: Vec::new(),
        });
        assert!(ir_diff_may_affect_entities(
            &orig,
            &mut_const_lock,
            &scope,
            &no_entity_scopes,
            &[],
            &keep_order
        ));

        // Adding a row-keyed advisory lock scoped strictly to Invoice does NOT
        // affect Order, while it DOES affect Invoice.
        let mut mut_inv_lock = orig.clone();
        let inv_proc = mut_inv_lock
            .processes
            .iter_mut()
            .find(|p| p.id.contains("Invoice"))
            .expect("invoice process");
        inv_proc.body.push(Op::Lock {
            lock: Lock::Key {
                key: Key::Known {
                    func: None,
                    parts: vec![
                        KeyPart::Text("inv:".into()),
                        KeyPart::Row {
                            row: "Invoice".into(),
                            field: "id".into(),
                            value: "id".into(),
                        },
                    ],
                },
            },
            throws: false,
            at: loc("src/invoices.controller.ts", 1, 1),
            via: Vec::new(),
        });
        assert!(!ir_diff_may_affect_entities(
            &orig,
            &mut_inv_lock,
            &scope,
            &no_entity_scopes,
            &[],
            &keep_order
        ));
        assert!(ir_diff_may_affect_entities(
            &orig,
            &mut_inv_lock,
            &scope,
            &no_entity_scopes,
            &[],
            &keep_invoice
        ));
    }

    #[test]
    fn over_budget_refinement_slice_is_not_rechecked_on_mutants() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/refine-ledger/fixed");
        let tmp = std::env::temp_dir().join(format!(
            "anabasis-over-budget-refine-skip-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        copy_dir_recursive(&root, &tmp);

        // With `values = [-2, 4]` and `states = 4`, built-in `LedgerAccount`
        // stays under budget (status-only model has 3 distinct states), while
        // `LedgerAccount: refinement/ledger-balance` (tracking `status` +
        // `balance`) goes over budget on the original!
        let toml_path = tmp.join("anabasis.toml");
        let mut toml = fs::read_to_string(&toml_path).expect("anabasis.toml");
        toml.push_str("\n[check]\nvalues = [-2, 4]\n\n[check.budget]\nstates = 4\n");
        fs::write(&toml_path, toml).expect("write tight budget");

        let mutants = crate::mutate::generate(&tmp).expect("generate mutants");
        assert!(!mutants.is_empty());
        let (report, _, work_per_mutant) =
            run_recording_work(&tmp, &Options::default(), mutants).expect("run_recording_work");
        let _ = fs::remove_dir_all(&tmp);

        let ref_key = "LedgerAccount: refinement/ledger-balance";
        assert!(
            report.original.too_large.iter().any(|k| k == ref_key),
            "expected `{ref_key}` in original.too_large, got {:?}",
            report.original.too_large
        );
        assert_eq!(report.mutants.len(), work_per_mutant.len());

        let mut saw_unknown = false;
        for (outcome, work) in report.mutants.iter().zip(work_per_mutant.iter()) {
            assert!(
                !work.checked.iter().any(|k| k == ref_key),
                "over-budget original refinement `{ref_key}` was re-checked on {}: {:?}",
                outcome.id,
                work.checked
            );
            for kill in &outcome.killed_by {
                assert_ne!(
                    kill_slice_key(kill),
                    ref_key,
                    "over-budget refinement `{ref_key}` must never kill mutant {}: {kill:#?}",
                    outcome.id
                );
            }
            if outcome.status == Status::Unknown {
                saw_unknown = true;
                assert!(
                    outcome.why.as_deref().is_some_and(|w| w.contains(ref_key)),
                    "unknown outcome must name `{ref_key}`: {outcome:#?}"
                );
            }
        }
        assert!(
            saw_unknown,
            "expected at least one Unknown mutant touching `{ref_key}` (e.g. balance guard): {:#?}",
            report.mutants
        );
    }

    #[test]
    fn entity_filter_never_builds_or_checks_unselected_refinements() {
        let tmp = std::env::temp_dir().join(format!(
            "anabasis-entity-refine-filter-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("prisma")).expect("prisma");
        fs::create_dir_all(tmp.join("src")).expect("src");
        fs::create_dir_all(tmp.join("specs")).expect("specs");

        // Two entities: `Order` (with status enum + refinement) and `Vault`
        // (NO status enum, NO user promises — ONLY a refinement!), plus an
        // unmodeled `AuditLog` (no status enum, no promise, no refinement).
        fs::write(
            tmp.join("prisma/schema.prisma"),
            "datasource db {\n  provider = \"postgresql\"\n}\n\
             enum OrderStatus {\n  OPEN\n  CLOSED\n}\n\
             model Order {\n  id String @id\n  status OrderStatus @default(OPEN)\n}\n\
             model Vault {\n  id String @id\n  balance Int @default(0)\n}\n\
             model AuditLog {\n  id String @id\n  note String\n}\n",
        )
        .expect("schema");
        fs::write(
            tmp.join("anabasis.toml"),
            "[entry_points]\nmode = \"generic\"\n\
             [entities.Order]\nterminal = [\"CLOSED\"]\n\n\
             [[refinements]]\n\
             name = \"order-spec\"\n\
             spec = \"specs/OrderSpec.tla\"\n\
             entity = \"Order\"\n\
             [refinements.mapping]\n\
             state = \"committed\"\n\n\
             [[refinements]]\n\
             name = \"vault-spec\"\n\
             spec = \"specs/VaultSpec.tla\"\n\
             entity = \"Vault\"\n\
             fields = [\"balance\"]\n\
             invariants = [\"NonNegative\"]\n\
             [refinements.mapping]\n\
             balance = \"IF committed = \\\"absent\\\" THEN 0 ELSE cvals.balance\"\n",
        )
        .expect("toml");
        fs::write(
            tmp.join("specs/OrderSpec.tla"),
            "---- MODULE OrderSpec ----\n\
             VARIABLE state\n\
             vars == <<state>>\n\
             Init == state = \"absent\"\n\
             Create == state = \"absent\" /\\ state' = \"OPEN\"\n\
             Close == state = \"OPEN\" /\\ state' = \"CLOSED\"\n\
             Next == Create \\/ Close\n\
             ====\n",
        )
        .expect("order spec");
        fs::write(
            tmp.join("specs/VaultSpec.tla"),
            "---- MODULE VaultSpec ----\n\
             EXTENDS Integers\n\
             VARIABLE balance\n\
             vars == <<balance>>\n\
             NonNegative == balance >= 0\n\
             Init == balance = 0\n\
             Create == balance = 0 /\\ balance' = 0\n\
             Withdraw == balance >= 1 /\\ balance' = balance - 1\n\
             Next == Create \\/ Withdraw\n\
             ====\n",
        )
        .expect("vault spec");
        fs::write(
            tmp.join("src/orders.ts"),
            "import { OrderStatus, PrismaClient } from '@prisma/client';\n\
             export async function createOrder(prisma: PrismaClient) {\n\
               return prisma.order.create({ data: { status: OrderStatus.OPEN } });\n\
             }\n\
             export async function closeOrder(prisma: PrismaClient, id: string) {\n\
               return prisma.order.updateMany({\n\
                 where: { id, status: OrderStatus.OPEN },\n\
                 data: { status: OrderStatus.CLOSED },\n\
               });\n\
             }\n",
        )
        .expect("orders");
        fs::write(
            tmp.join("src/vaults.ts"),
            "import { PrismaClient } from '@prisma/client';\n\
             export async function createVault(prisma: PrismaClient) {\n\
               return prisma.vault.create({ data: { balance: 0 } });\n\
             }\n\
             export async function withdrawVault(prisma: PrismaClient, id: string) {\n\
               return prisma.vault.updateMany({\n\
                 where: { id, balance: { gte: 1 } },\n\
                 data: { balance: { decrement: 1 } },\n\
               });\n\
             }\n",
        )
        .expect("vaults");
        fs::write(
            tmp.join("src/audit.ts"),
            "import { PrismaClient } from '@prisma/client';\n\
             export async function renameLog(prisma: PrismaClient, id: string) {\n\
               return prisma.auditLog.updateMany({\n\
                 where: { id, note: 'draft' },\n\
                 data: { note: 'final' },\n\
               });\n\
             }\n",
        )
        .expect("audit");

        let mutants = crate::mutate::generate(&tmp).expect("generate mutants");
        assert!(
            mutants.iter().any(|m| m.at.file.contains("orders"))
                && mutants.iter().any(|m| m.at.file.contains("vaults"))
                && mutants.iter().any(|m| m.at.file.contains("audit")),
            "expected mutants across orders, vaults, audit: {mutants:#?}"
        );

        // 1. Select `--entity Order`: Vault refinement must NEVER be built/checked;
        //    Vault mutant gets `Unknown` (excluded refinement reads it);
        //    AuditLog mutant gets `NotCovered` (no model reads it).
        let opts_order = Options {
            entities: vec!["Order".into()],
            ..Options::default()
        };
        let (rep_order, _, work_order) =
            run_recording_work(&tmp, &opts_order, mutants.clone()).expect("run Order");
        for (o, w) in rep_order.mutants.iter().zip(work_order.iter()) {
            assert!(
                !w.built.iter().any(|k| k.contains("Vault"))
                    && !w.checked.iter().any(|k| k.contains("Vault")),
                "unselected Vault refinement was built/checked on {}: {w:?}",
                o.id
            );
            if o.mutant.at.file.contains("orders") {
                assert_eq!(o.status, Status::Killed, "{o:#?}");
                assert!(
                    w.checked
                        .iter()
                        .any(|k| k == "Order: refinement/order-spec"),
                    "{w:?}"
                );
            } else if o.mutant.at.file.contains("vaults") {
                assert!(w.built.is_empty() && w.checked.is_empty(), "{w:?}");
                assert_eq!(
                    o.status,
                    Status::Unknown,
                    "unselected Vault refinement must yield Unknown, not NotCovered: {o:#?}"
                );
                assert!(
                    o.why.as_deref().is_some_and(|w| w.contains("--entity")),
                    "{o:#?}"
                );
            } else {
                assert!(w.built.is_empty() && w.checked.is_empty(), "{w:?}");
                assert_eq!(
                    o.status,
                    Status::NotCovered,
                    "unmodeled AuditLog mutant must yield NotCovered: {o:#?}"
                );
            }
        }

        // 2. Select `--entity Vault` (a refinement-only entity with NO status enum
        //    and NO user promises!): Order slices must NEVER be built/checked;
        //    Vault mutant MUST be KILLED by `refinement/vault-spec` alone!
        let opts_vault = Options {
            entities: vec!["Vault".into()],
            ..Options::default()
        };
        let (rep_vault, _, work_vault) =
            run_recording_work(&tmp, &opts_vault, mutants).expect("run Vault");
        let _ = fs::remove_dir_all(&tmp);

        for (o, w) in rep_vault.mutants.iter().zip(work_vault.iter()) {
            assert!(
                !w.built.iter().any(|k| k.contains("Order"))
                    && !w.checked.iter().any(|k| k.contains("Order")),
                "unselected Order slice was built/checked on {}: {w:?}",
                o.id
            );
            if o.mutant.at.file.contains("vaults") {
                assert_eq!(o.status, Status::Killed, "{o:#?}");
                assert_eq!(o.covered_by, vec!["Vault: refinement/vault-spec"]);
                assert_eq!(o.killed_by.len(), 1);
                assert_eq!(o.killed_by[0].promise, "refinement/vault-spec");
                assert_eq!(
                    o.killed_by[0].kind,
                    Some(check::RefinementViolationKind::Invariant)
                );
                assert_eq!(
                    o.killed_by[0].property.as_deref(),
                    Some("VaultSpec!NonNegative")
                );
                assert!(
                    w.checked
                        .iter()
                        .any(|k| k == "Vault: refinement/vault-spec"),
                    "{w:?}"
                );
            } else if o.mutant.at.file.contains("orders") {
                assert!(w.built.is_empty() && w.checked.is_empty(), "{w:?}");
                assert_eq!(o.status, Status::Unknown, "{o:#?}");
            } else {
                assert!(w.built.is_empty() && w.checked.is_empty(), "{w:?}");
                assert_eq!(o.status, Status::NotCovered, "{o:#?}");
            }
        }
    }

    #[test]
    fn refinement_slice_equality_ignores_unrelated_entity_metadata_changes() {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/refine-escrow/fixed");
        let loaded = load_with_data(&root, None, &crate::adapter::prisma::PRISMA)
            .expect("load refine-escrow/fixed");
        let opts =
            crate::options(check::Checker::everystate(), &loaded.config, None).expect("options");
        let project_root = root.canonicalize().expect("canon");

        // Add an unrelated entity `AuditLog` to the IR, then mutate its
        // `generated` and `set_later` metadata. `Escrow: refinement/escrow-lifecycle`
        // must compare EQUAL because its processes never touch `AuditLog` and
        // `has_decimal` is unchanged.
        let mut ir_a = loaded.ir.clone();
        ir_a.entities.push(Entity {
            name: "AuditLog".into(),
            status: None,
            states: Vec::new(),
            default: None,
            terminal: Vec::new(),
            generated: Vec::new(),
            set_later: Vec::new(),
            fields: Vec::new(),
            times: Vec::new(),
            relations: Vec::new(),
            keys: Vec::new(),
        });
        let mut ir_b = ir_a.clone();
        let audit = ir_b
            .entities
            .iter_mut()
            .find(|e| e.name == "AuditLog")
            .expect("AuditLog");
        audit.generated.push("id".into());
        audit.set_later.push("note".into());

        let slices_a =
            check::refine::slices(&ir_a, &project_root, &loaded.config.refinements, &opts)
                .expect("slices_a");
        let slices_b =
            check::refine::slices(&ir_b, &project_root, &loaded.config.refinements, &opts)
                .expect("slices_b");
        assert_eq!(
            slices_a, slices_b,
            "unrelated entity metadata changes must not make Escrow refinement slice unequal"
        );

        // Adding a `Decimal` field on `AuditLog` DOES flip `decimal_project`,
        // so the refinement slice MUST compare unequal.
        let mut ir_dec = ir_a.clone();
        let audit_dec = ir_dec
            .entities
            .iter_mut()
            .find(|e| e.name == "AuditLog")
            .expect("AuditLog");
        audit_dec.fields.push(NumField {
            name: "amount".into(),
            enum_name: None,
            values: Vec::new(),
            at: loc("prisma/schema.prisma", 1, 1),
            scale: Some(2),
        });
        let slices_dec =
            check::refine::slices(&ir_dec, &project_root, &loaded.config.refinements, &opts)
                .expect("slices_dec");
        assert_ne!(
            slices_a, slices_dec,
            "cross-entity Decimal metadata change must make refinement slice unequal"
        );
    }
}
