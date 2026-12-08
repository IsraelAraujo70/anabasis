//! anabasis reads a NestJS + Prisma backend, extracts what can affect each
//! status, and model-checks promises about it.
//!
//! [`extract`] is milestone M1: project in, [`ir::Ir`] out. [`check`] is M2:
//! IR in, a TLA+ model per entity, a model checker run on it, and a verdict
//! per promise out. M3 checks again only what changed: [`check_changed`]
//! against an earlier commit, [`watch`] on every save. M4 adds the promises
//! a user writes in `anabasis.promises.ts` ([`promises`]), each checked on a
//! model of its own slice. [`mutate`] asks the opposite question: which
//! small concurrency bugs, planted in the code, the promises would notice.

pub mod adapter;
pub mod baseline;
pub mod check;
mod config;
pub mod conform;
pub(crate) mod extract;
mod git;
pub mod ir;
pub mod mermaid;
pub mod mutate;
mod project;
pub mod promises;
pub mod tla;
pub mod watch;

pub use config::RefinementConfig;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use miette::{LabeledSpan, NamedSource, Report, miette};
use oxc_allocator::Allocator;

/// Extracts the IR of the project at `dir`: the directory holding
/// `prisma/schema.prisma` and (optionally) `anabasis.toml`.
pub fn extract(dir: &Path) -> Result<ir::Ir, Report> {
    load(dir).map(|loaded| loaded.ir)
}

/// Extracts the project at `dir` and checks every promise with `checker`,
/// keeping the generated models in `out` when given. Each finding is marked
/// known or new when the project has a baseline ([`baseline`]).
pub fn check_project(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
) -> Result<check::Report, Report> {
    let known = baseline::read(dir)?;
    let mut report = check_all(dir, checker, out)?;
    if let Some(entries) = known {
        baseline::apply(&mut report, &entries);
    }
    Ok(report)
}

/// Every finding, each named by the function that holds it.
fn check_all(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
) -> Result<check::Report, Report> {
    let Loaded {
        ir,
        calls,
        config,
        functions,
        ..
    } = load(dir)?;
    let started = std::time::Instant::now();
    let opts = options(checker, &config, out)?;
    let mut report = check::check(&ir, &opts)?;
    if !config.refinements.is_empty() {
        let root = dir
            .canonicalize()
            .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
        let mut ref_opts = opts.clone();
        ref_opts.budget.total = opts
            .budget
            .total
            .saturating_sub(started.elapsed().as_secs());
        report.refinements = check::refine::check_all(&ir, &root, &config.refinements, &ref_opts)?;
    }
    report.calls = calls;
    functions.annotate(&mut report);
    add_project_exclude_note(&mut report, &config);
    Ok(report)
}

fn add_project_exclude_note(report: &mut check::Report, config: &config::Config) {
    if !config.project.exclude.is_empty() {
        report.notes.push(format!(
            "project excludes source paths matching [project].exclude: {} (imports into excluded paths are treated as external)",
            config.project.exclude.join(", ")
        ));
    }
}

/// Like [`check_project`], then rewrites the project's baseline so that it
/// accepts every finding, keeping the reason of each entry still matched.
/// The report is marked against the new baseline.
pub fn update_baseline(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
) -> Result<check::Report, Report> {
    // A file this anabasis cannot read is replaced, its reasons lost: the
    // error it gives `check` sends the user here.
    let (old, lost) = match baseline::read(dir) {
        Ok(old) => (old.unwrap_or_default(), None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let mut report = check_all(dir, checker, out)?;
    // Its findings are unknown: the new baseline would drop their entries.
    if report.too_large() {
        return Err(miette!(
            "cannot update {}: a model went over its budget, so its findings are unknown; raise `[check.budget]` in anabasis.toml or lower the model's bounds",
            baseline::FILE
        ));
    }
    if let Some(e) = lost {
        report.notes.push(format!(
            "the old {} could not be read, so its reasons are lost: {e}",
            baseline::FILE
        ));
    }
    let entries = baseline::entries(&report, &old);
    baseline::write(dir, entries.clone())?;
    baseline::apply(&mut report, &entries);
    Ok(report)
}

/// Like [`check_project`], but checks only the named entities (their
/// built-in promises and the user promises about them); the report lists
/// the other slices as not selected, and baseline entries about them are
/// not stale. A name that is not an entity with a status, nor the model of
/// a user promise, is an error.
pub fn check_entities(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
    names: &[String],
) -> Result<check::Report, Report> {
    let known_findings = baseline::read(dir)?;
    let Loaded {
        ir,
        calls,
        config,
        functions,
        ..
    } = load(dir)?;
    let opts = options(checker, &config, out)?;
    let keys = validate_entities_with_refinements(&ir, &config.refinements, names)?;
    // Only the selected entities' slices are built: on a large project the
    // others' models would take the memory and time of the whole check.
    let selected = |entity: &str| names.iter().any(|n| n == entity);
    let started = std::time::Instant::now();
    let mut report =
        check::check_since_of(&ir, &opts, &check::Baseline::default(), &selected)?.report;
    if !config.refinements.is_empty() {
        let selected_refs: Vec<config::RefinementConfig> = config
            .refinements
            .iter()
            .filter(|r| r.target_entity().is_ok_and(selected))
            .cloned()
            .collect();
        if !selected_refs.is_empty() {
            let root = dir
                .canonicalize()
                .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
            let mut ref_opts = opts.clone();
            ref_opts.budget.total = opts
                .budget
                .total
                .saturating_sub(started.elapsed().as_secs());
            report.refinements = check::refine::check_all(&ir, &root, &selected_refs, &ref_opts)?;
        }
    }
    report.not_selected = keys
        .into_iter()
        .filter(|(e, _)| !selected(e))
        .map(|(_, key)| key)
        .collect();
    report.calls = calls;
    functions.annotate(&mut report);
    add_project_exclude_note(&mut report, &config);
    if let Some(entries) = known_findings {
        baseline::apply(&mut report, &entries);
    }
    Ok(report)
}

/// Like [`check_project`], but checks only the entities whose slice differs
/// from the one at the merge base of `rev` and `HEAD`, in the git repository
/// holding `dir`; the report lists the others as unchanged. The project is
/// read from the working tree, uncommitted changes included.
pub fn check_changed(
    dir: &Path,
    checker: check::Checker,
    out: Option<PathBuf>,
    rev: &str,
) -> Result<check::Report, Report> {
    let known = baseline::read(dir)?;
    let Loaded {
        ir,
        calls,
        config,
        functions,
        ..
    } = load(dir)?;
    let opts = options(checker, &config, out)?;
    let base = git::snapshot(dir, rev)?;
    let read = match &base.incomplete {
        Some(why) => Err(miette!("{why}")),
        None => load(&base.project).and_then(|Loaded { ir, config, .. }| {
            let base_opts = options(opts.checker.clone(), &config, None)?;
            // The base's budget: a slice under another budget is checked.
            let slices = check::slices_budgeted_with_scopes(
                &ir,
                base_opts.instances,
                base_opts.values,
                check::DEFAULT_ROWS,
                check::DEFAULT_SYMMETRY,
                &base_opts.scope,
                &base_opts.entity_scopes,
                &base_opts.budget,
            );
            let ref_slices = if config.refinements.is_empty() {
                Vec::new()
            } else {
                check::refine::slices(&ir, &base.project, &config.refinements, &base_opts)?
                    .into_iter()
                    .map(|s| s.budgeted(&base_opts.budget))
                    .collect()
            };
            Ok((check::Baseline::unchecked(slices), ref_slices))
        }),
    };
    let mut notes = Vec::new();
    let (baseline, base_ref_slices) = read.unwrap_or_else(|e| {
        notes.push(format!(
            "the project at {} cannot be read, so every entity is checked: {e}",
            base.commit
        ));
        (check::Baseline::default(), Vec::new())
    });
    let started = std::time::Instant::now();
    let mut report = check::check_since(&ir, &opts, &baseline)?.report;
    if !config.refinements.is_empty() {
        let root = dir
            .canonicalize()
            .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
        let base_map: std::collections::BTreeMap<String, check::refine::RefinementSlice> =
            base_ref_slices.into_iter().map(|s| (s.key(), s)).collect();
        let cur_slices = check::refine::slices(&ir, &root, &config.refinements, &opts)?;
        let mut to_check = Vec::new();
        for slice in cur_slices {
            let slice = slice.budgeted(&opts.budget);
            let key = slice.key();
            if !slice.is_over()
                && base_map
                    .get(&key)
                    .is_some_and(|earlier| !earlier.is_over() && earlier == &slice)
            {
                report.unchanged.push(key);
            } else {
                to_check.push(slice.config);
            }
        }
        if !to_check.is_empty() {
            let mut ref_opts = opts.clone();
            ref_opts.budget.total = opts
                .budget
                .total
                .saturating_sub(started.elapsed().as_secs());
            report.refinements = check::refine::check_all(&ir, &root, &to_check, &ref_opts)?;
        }
    }
    report.since = Some(base.commit.clone());
    report.notes.extend(notes);
    report.calls = calls;
    functions.annotate(&mut report);
    add_project_exclude_note(&mut report, &config);
    if let Some(entries) = known {
        baseline::apply(&mut report, &entries);
    }
    Ok(report)
}

/// Where the paths of `check --format sarif` start for the project at
/// `dir`: the root of the git repository holding it, so code scanning finds
/// the files, or the project itself outside a repository.
pub fn sarif_root(dir: &Path) -> Result<check::sarif::Root, Report> {
    let project = dir
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
    Ok(match git::toplevel(&project)? {
        Some(root) => check::sarif::Root::new(&root, &project, None),
        None => check::sarif::Root::new(
            &project,
            &project,
            Some("the project is in no git repository: paths are relative to the project".into()),
        ),
    })
}

/// Checks the runs recorded in the trace at `trace` (written by
/// `anabasis.trace.ts`) against the models of the project at `dir`, with
/// everystate's `conform`; keeps the generated modules and observations in
/// `out` when given.
pub fn conform_project(
    dir: &Path,
    trace: &Path,
    out: Option<PathBuf>,
) -> Result<conform::Report, Report> {
    let Loaded {
        ir,
        config,
        database,
        ..
    } = load(dir)?;
    let root = dir
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
    let text = std::fs::read_to_string(trace)
        .map_err(|e| miette!("cannot read {}: {e}", trace.display()))?;
    let events = conform::trace::parse(&text).map_err(|e| miette!("{}: {e}", trace.display()))?;
    conform::conform(
        &ir,
        &root,
        &events,
        &conform::Options {
            database,
            instances: instances(&config)?,
            values: values(&config)?,
            out,
        },
    )
}

/// Validates `--entity` names against the entities `ir` and `refinements`
/// check, returning every `(entity, slice_key)`. Empty `names` selects all
/// entities.
pub(crate) fn validate_entities_with_refinements<'a>(
    ir: &'a ir::Ir,
    refinements: &'a [config::RefinementConfig],
    names: &[String],
) -> Result<Vec<(&'a str, String)>, Report> {
    let mut keys = check::slice_keys(ir);
    for r in refinements {
        if let Ok(entity) = r.target_entity() {
            keys.push((entity, format!("{entity}: refinement/{}", r.name)));
        }
    }
    if !names.is_empty() {
        let known: std::collections::BTreeSet<&str> = keys.iter().map(|(e, _)| *e).collect();
        if let Some(unknown) = names.iter().find(|n| !known.contains(n.as_str())) {
            let list: Vec<&str> = known.into_iter().collect();
            return Err(miette!(
                "--entity {unknown}: not an entity anabasis checks in this project (it checks: {})",
                list.join(", ")
            ));
        }
    }
    Ok(keys)
}

/// The check options `anabasis.toml` asks for.
fn options(
    checker: check::Checker,
    config: &config::Config,
    out: Option<PathBuf>,
) -> Result<check::Options, Report> {
    Ok(check::Options {
        checker,
        instances: instances(config)?,
        values: values(config)?,
        rows: match config.check.rows.unwrap_or(check::DEFAULT_ROWS) {
            n @ 2..=4 => n,
            n => {
                return Err(miette!(
                    "anabasis.toml: [check] rows = {n}: the rows of a promise over two rows are 2 to 4"
                ));
            }
        },
        symmetry: config.check.symmetry.unwrap_or(check::DEFAULT_SYMMETRY),
        budget: budget(config)?,
        scope: config.scope.clone(),
        entity_scopes: config
            .entities
            .iter()
            .filter_map(|(name, cfg)| cfg.scope.as_ref().map(|s| (name.clone(), s.clone())))
            .collect(),
        out,
    })
}

fn budget(config: &config::Config) -> Result<check::Budget, Report> {
    let given = &config.check.budget;
    let default = check::Budget::default();
    let budget = check::Budget {
        seconds: given.seconds.unwrap_or(default.seconds),
        total: given.total.unwrap_or(default.total),
        states: given.states.unwrap_or(default.states),
        exit: given.exit.unwrap_or(default.exit),
    };
    if budget.seconds == 0 || budget.total == 0 || budget.states == 0 {
        return Err(miette!(
            "anabasis.toml: [check.budget] seconds, total and states must be at least 1"
        ));
    }
    // A model over its budget is never a pass: 0 would let it be one.
    if budget.exit == 0 {
        return Err(miette!(
            "anabasis.toml: [check.budget] exit must not be 0: a model over its budget is not covered, never a pass"
        ));
    }
    Ok(budget)
}

fn values(config: &config::Config) -> Result<(i64, i64), Report> {
    match config.check.values {
        None => Ok(check::DEFAULT_VALUES),
        Some([lo, hi]) if lo < hi && (hi - lo) <= 64 => Ok((lo, hi)),
        Some([lo, hi]) => Err(miette!(
            "anabasis.toml: [check] values = [{lo}, {hi}] must be a range with the first below the second, and at most 64 apart"
        )),
    }
}

fn instances(config: &config::Config) -> Result<u32, Report> {
    match config.check.instances.unwrap_or(check::DEFAULT_INSTANCES) {
        0 => Err(miette!(
            "anabasis.toml: [check] instances must be at least 1"
        )),
        n => Ok(n),
    }
}

/// A project read: its IR, its configuration, its database adapter, and
/// its named functions.
struct Loaded {
    ir: ir::Ir,
    calls: check::report::CallCounts,
    config: config::Config,
    database: &'static dyn adapter::Database,
    functions: baseline::Functions,
}

fn load(dir: &Path) -> Result<Loaded, Report> {
    load_with(dir, None)
}

/// [`load`], with one source file's text replaced in memory
/// ([`project::Project::load_with`]).
fn load_with(dir: &Path, replaced: Option<(&str, &str)>) -> Result<Loaded, Report> {
    let allocator = Allocator::default();
    let project = project::Project::load_with(&allocator, dir, replaced)?;
    check_config(&project)?;
    let mut promises = promises::read(&project)?;
    let real_promises = promises.promises.len();
    add_refinement_field_hints(&project, &mut promises)?;
    let (mut ir, calls) = extract::extract(&project, &promises)?;
    ir.promises.truncate(real_promises);
    let functions = baseline::Functions::of(&project);
    Ok(Loaded {
        ir,
        calls,
        functions,
        database: project.database,
        config: project.config,
    })
}

/// Synthesizes temporary `UserPromise` entries naming every numeric/enum field
/// required by `[[refinements]]` so `extract::extract` tracks those entities
/// and fields in the IR without modifying `extract/`. Stripped from
/// `ir.promises` immediately after extraction.
pub(crate) fn add_refinement_field_hints(
    project: &project::Project<'_>,
    promises: &mut promises::Promises,
) -> Result<(), Report> {
    for cfg in &project.config.refinements {
        let (entity, mut fields) = check::refine::tracked_fields_for(cfg, &project.schema)?;
        if fields.is_empty() {
            // Even for a status-only refinement, emit a hint on `status` so
            // `extract` marks the entity as promised and auto-discovers `Int`
            // `where` filters guarding status transitions.
            if let Some(model) = project.schema.model(&entity)
                && model
                    .field("status")
                    .is_some_and(|f| project.schema.enum_def(&f.ty).is_some())
            {
                fields.push("status".into());
            } else {
                continue;
            }
        }
        let terms: Vec<ir::Expr> = fields
            .iter()
            .map(|f| ir::Expr::Cmp {
                left: ir::Term::Field {
                    field: f.clone(),
                    row: None,
                    via: None,
                },
                op: ir::CmpOp::Eq,
                right: ir::Term::Field {
                    field: f.clone(),
                    row: None,
                    via: None,
                },
            })
            .collect();
        let expr = if terms.len() == 1 {
            terms.into_iter().next().expect("non-empty")
        } else {
            ir::Expr::And(terms)
        };
        promises.promises.push(ir::UserPromise {
            name: format!("__anabasis_refine_hint_{}", cfg.name),
            entity,
            at: ir::Loc {
                file: "anabasis.toml".into(),
                line: 1,
                column: 1,
            },
            kind: ir::PromiseKind::Always,
            rows: Vec::new(),
            rule: ir::Rule::Holds(expr),
        });
    }
    Ok(())
}

/// Writes `anabasis.d.ts` (the declarations the promises file is checked
/// against) and `anabasis.trace.ts` (the instrumentation `conform` reads the
/// traces of) into the project at `dir`, and a starter `anabasis.promises.ts`
/// and `anabasis.toml` when there is none. Refuses a directory without
/// `prisma/schema.prisma`, writing nothing. Returns the files written.
pub fn init(dir: &Path) -> Result<Vec<PathBuf>, Report> {
    let root = dir
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
    if !root.is_dir() {
        return Err(miette!(
            "{} is not a directory: the project root is the directory holding prisma/schema.prisma",
            root.display()
        ));
    }
    let schema_path = root.join("prisma/schema.prisma");
    let schema_text = std::fs::read_to_string(&schema_path).map_err(|e| {
        if matches!(
            e.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ) {
            miette!(
                "no prisma/schema.prisma in {}: the project root is the directory holding prisma/schema.prisma",
                root.display()
            )
        } else {
            miette!("cannot read {}: {e}", schema_path.display())
        }
    })?;
    let config_path = root.join("anabasis.toml");
    let starter_config = match std::fs::symlink_metadata(&config_path) {
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let schema = adapter::prisma::schema::parse(&schema_text).map_err(|e| {
                let offset: usize = schema_text
                    .split_inclusive('\n')
                    .take(e.line.saturating_sub(1) as usize)
                    .map(str::len)
                    .sum();
                miette!(
                    labels = vec![LabeledSpan::at_offset(offset, "here")],
                    "{}",
                    e.message
                )
                .with_source_code(NamedSource::new(
                    "prisma/schema.prisma",
                    schema_text.clone(),
                ))
            })?;
            Some(starter_config(&schema))
        }
        Err(e) => {
            return Err(miette!("cannot inspect {}: {e}", config_path.display()));
        }
    };

    let mut written = Vec::new();
    let decl = root.join(promises::DECLARATIONS_FILE);
    std::fs::write(&decl, promises::DECLARATIONS)
        .map_err(|e| miette!("cannot write {}: {e}", decl.display()))?;
    written.push(decl);
    let trace = root.join(conform::trace::FILE);
    std::fs::write(&trace, conform::trace::SOURCE)
        .map_err(|e| miette!("cannot write {}: {e}", trace.display()))?;
    written.push(trace);
    let file = root.join(promises::FILE);
    if !file.exists() {
        std::fs::write(&file, promises::STARTER)
            .map_err(|e| miette!("cannot write {}: {e}", file.display()))?;
        written.push(file);
    }
    if let Some(text) = starter_config {
        std::fs::write(&config_path, text)
            .map_err(|e| miette!("cannot write {}: {e}", config_path.display()))?;
        written.push(config_path);
    }
    Ok(written)
}

/// Every model in `schema` that has a `status` field typed by an `enum`, in
/// schema order, with its enum definition.
fn status_models(
    schema: &adapter::Schema,
) -> Vec<(
    &adapter::prisma::schema::ModelDef,
    &adapter::prisma::schema::EnumDef,
)> {
    schema
        .models
        .iter()
        .filter_map(|m| {
            let status = m.field("status")?;
            let states = schema.enum_def(&status.ty)?;
            Some((m, states))
        })
        .collect()
}

/// Starter `anabasis.toml` listing each model with a `status` enum and its
/// statuses, all commented out so nothing is guessed as terminal.
fn starter_config(schema: &adapter::Schema) -> String {
    let models = status_models(schema);
    let mut out =
        String::from("# Which statuses are final: once there, a row never leaves them.\n");
    if models.is_empty() {
        out.push_str("# No model in prisma/schema.prisma has a `status` enum yet.\n");
        return out;
    }
    out.push_str("# Uncomment and keep the terminal ones.\n");
    for (i, (model, states)) in models.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let key = toml_key(&model.name);
        let values: Vec<String> = states
            .values
            .iter()
            .map(|(v, _)| serde_json::to_string(v).expect("string serializes"))
            .collect();
        let _ = writeln!(out, "# [entities.{key}]");
        let _ = writeln!(out, "# terminal = [{}]", values.join(", "));
    }
    out
}

fn toml_key(name: &str) -> String {
    if !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        name.to_owned()
    } else {
        serde_json::to_string(name).expect("string serializes")
    }
}

/// `anabasis.toml` may only name entities and statuses that exist.
fn check_config(project: &project::Project<'_>) -> Result<(), Report> {
    let models = status_models(&project.schema);
    for (name, entity) in &project.config.entities {
        let states = models
            .iter()
            .find(|(m, _)| m.name == *name)
            .map(|(_, states)| *states);
        let Some(states) = states else {
            // Allow `[entities.<Name>] scope = ...` on any schema model (e.g.
            // a model with user promises or refinements and no status enum) as
            // long as it does not declare `terminal` statuses (#230).
            if entity.terminal.is_empty()
                && entity.scope.is_some()
                && project.schema.model(name).is_some()
            {
                continue;
            }
            let names: Vec<&str> = models.iter().map(|(m, _)| m.name.as_str()).collect();
            if names.is_empty() {
                return Err(miette!(
                    "anabasis.toml: `{name}` is not a model with a `status` enum in prisma/schema.prisma (no model in prisma/schema.prisma has a `status` enum)"
                ));
            }
            let list = names.join(", ");
            return match closest_model(name, &names) {
                Some(suggestion) => Err(miette!(
                    "anabasis.toml: `{name}` is not a model with a `status` enum in prisma/schema.prisma; did you mean {suggestion}? (models with a `status` enum: {list})"
                )),
                None => Err(miette!(
                    "anabasis.toml: `{name}` is not a model with a `status` enum in prisma/schema.prisma (models with a `status` enum: {list})"
                )),
            };
        };
        for terminal in &entity.terminal {
            if !states.values.iter().any(|(v, _)| v == terminal) {
                return Err(miette!(
                    "anabasis.toml: `{terminal}` is not a status of {name} (it has {})",
                    states
                        .values
                        .iter()
                        .map(|(v, _)| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
        }
    }
    if let Some(min_score) = project.config.mutate.min_score {
        mutate::validate_min_score(min_score, "anabasis.toml: [mutate] min_score")?;
    }
    if !project.config.refinements.is_empty() {
        check::refine::validate_configs(
            &project.config.refinements,
            &project.root,
            &project.schema,
        )?;
    }
    Ok(())
}

/// The unique candidate close to `name` (by case-insensitive optimal string
/// alignment distance), or `None` when none is close or two tie.
fn closest_model<'a>(name: &str, candidates: &[&'a str]) -> Option<&'a str> {
    if name.is_empty() {
        return None;
    }
    let query_lower: Vec<char> = name.to_lowercase().chars().collect();
    let query_exact: Vec<char> = name.chars().collect();
    let mut best: Option<((usize, usize), &'a str)> = None;
    let mut tied = false;
    for &candidate in candidates {
        let cand_lower: Vec<char> = candidate.to_lowercase().chars().collect();
        let max_len = query_lower.len().max(cand_lower.len());
        let max_dist = (max_len / 3).min(3);
        let ci = edit_distance(&query_lower, &cand_lower);
        if ci > max_dist {
            continue;
        }
        let cand_exact: Vec<char> = candidate.chars().collect();
        let key = (ci, edit_distance(&query_exact, &cand_exact));
        match best {
            Some((best_key, _)) if key < best_key => {
                best = Some((key, candidate));
                tied = false;
            }
            Some((best_key, prev)) if key == best_key && prev != candidate => {
                tied = true;
            }
            None => {
                best = Some((key, candidate));
                tied = false;
            }
            _ => {}
        }
    }
    if tied { None } else { best.map(|(_, m)| m) }
}

/// Optimal string alignment distance (insertions, deletions, substitutions,
/// and adjacent transpositions), counting Unicode scalar values.
fn edit_distance(a: &[char], b: &[char]) -> usize {
    let (m, n) = (a.len(), b.len());
    if m == 0 {
        return n;
    }
    if n == 0 {
        return m;
    }
    let mut prev2 = vec![0usize; n + 1];
    let mut prev1: Vec<usize> = (0..=n).collect();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (prev1[j] + 1).min(curr[j - 1] + 1).min(prev1[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(prev2[j - 2] + 1);
            }
            curr[j] = best;
        }
        std::mem::swap(&mut prev2, &mut prev1);
        std::mem::swap(&mut prev1, &mut curr);
    }
    prev1[n]
}

#[cfg(test)]
mod tests {
    use super::{closest_model, edit_distance};

    fn dist(a: &str, b: &str) -> usize {
        let a: Vec<char> = a.chars().collect();
        let b: Vec<char> = b.chars().collect();
        edit_distance(&a, &b)
    }

    #[test]
    fn edit_distance_handles_edits_transpositions_and_empty() {
        assert_eq!(dist("", ""), 0);
        assert_eq!(dist("", "abc"), 3);
        assert_eq!(dist("abc", ""), 3);
        assert_eq!(dist("invoice", "invoice"), 0);
        assert_eq!(dist("invoce", "invoice"), 1);
        assert_eq!(dist("inovice", "invoice"), 1);
        assert_eq!(dist("invoiice", "invoice"), 1);
        assert_eq!(dist("invoyce", "invoice"), 1);
        assert_eq!(dist("café", "cafe"), 1);
    }

    #[test]
    fn closest_model_matches_typos_and_case_without_bogus_suggestions() {
        let models = ["Order", "Invoice", "Subscription"];
        assert_eq!(closest_model("Invoce", &models), Some("Invoice"));
        assert_eq!(closest_model("Inovice", &models), Some("Invoice"));
        assert_eq!(closest_model("invoice", &models), Some("Invoice"));
        assert_eq!(closest_model("INVOICE", &models), Some("Invoice"));
        assert_eq!(closest_model("Odrer", &models), Some("Order"));
        assert_eq!(closest_model("Subscrption", &models), Some("Subscription"));
        assert_eq!(closest_model("Refund", &models), None);
        assert_eq!(closest_model("Stock", &models), None);
        assert_eq!(closest_model("", &models), None);

        // Short names only match case-insensitively, never another short name.
        assert_eq!(closest_model("a", &["A"]), Some("A"));
        assert_eq!(closest_model("A", &["B"]), None);

        // Ties between distinct candidates produce no guess; duplicates do not tie.
        assert_eq!(closest_model("OrderC", &["OrderA", "OrderB"]), None);
        assert_eq!(
            closest_model("Invoce", &["Invoice", "Invoice"]),
            Some("Invoice")
        );
    }
}
