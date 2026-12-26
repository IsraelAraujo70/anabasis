//! Directory suite runner (`anabasis run <DIR>`): pre-validates all `*.yaml`
//! specs before touching any service or slot, runs them concurrently across
//! available slots with a retry-once policy and optional time budget, copies
//! replays of non-passing specs safely (without following escaping symlinks),
//! aggregates TLA+ action coverage + minimal uncovered-action witnesses via
//! [`crate::formal::compute_model_coverage`], and writes redacted `suite.json`
//! and `suite.md`.

mod discovery;
mod formal_coverage;
mod replays;
mod report;
mod scheduler;
#[cfg(test)]
mod tests;

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::containers::{self, RunningContainers};
use crate::lifecycle::{
    RunOnceOptions, SlotContext, SlotReservation, WarmEnvironment, Workbench, create_unique_dir,
    short_sha, utc_timestamp,
};

pub use self::discovery::{
    LoadedSpec, SuiteListEntry, SuiteListOutput, discover_and_validate_specs, filter_specs_by_tags,
    list_suite_specs, validate_suite_params,
};
pub(crate) use self::discovery::{choose_by_name, is_file_of_tests, load_one};
pub use self::formal_coverage::{FormalModelCoverage, RankedGap};
pub use self::replays::{FailedStep, collect_failed_replays, extract_failed_step};
pub(crate) use self::report::format_duration_ms;
pub use self::report::{
    MAX_SUITE_MARKDOWN_CHARS, SuiteItem, SuiteOutput, build_suite_output, serialize_redacted_json,
    write_suite_outputs,
};
pub use self::scheduler::{
    Attempt, SuiteStatus, classify_attempts, execute_queue, execute_queue_ordered,
    execute_queue_with_state,
};

use self::formal_coverage::{check_priority_models, compute_suite_formal_coverage};

/// Options controlling [`run_suite`].
#[derive(Debug, Clone, Default)]
pub struct SuiteOptions<'a> {
    pub sha: Option<&'a str>,
    pub parallel: u8,
    pub budget_min: Option<u64>,
    /// Optional exact duration override (used by tests to verify sub-minute deadlines).
    pub budget_override: Option<Duration>,
    pub out_dir: Option<&'a Path>,
    pub skip_formal: bool,
    /// Optional tag filter: specs must contain at least one of these tags.
    pub tags: &'a [String],
    /// File of tests only: the ids to run, or patterns with `*`.
    pub names: &'a [String],
}

// -----------------------------------------------------------------------------
// Main suite orchestrator (`run_suite`)
// -----------------------------------------------------------------------------

/// Runs an entire reproduction suite from `dir`:
/// 1. Validates CLI/parallel/slot parameters and pre-validates EVERY `*.yaml` in `dir`
///    (returns `Err` -> exit `3` before touching services/slots).
/// 2. Resolves `--sha` (or `HEAD` when Level 2 `repo` is configured).
/// 3. Executes specs concurrently across up to `opts.parallel` slots with retry-once
///    and optional `--budget-min`.
/// 4. Copies replays for non-passing specs safely to `<out>/replays/<id>.{html,md}`.
/// 5. Aggregates TLA+ formal action coverage and minimal witnesses (unless `--no-formal`).
/// 6. Atomically writes redacted `suite.json` and `suite.md` into `<out>`.
pub fn run_suite(workbench: &Workbench, dir: &Path, opts: SuiteOptions<'_>) -> Result<SuiteOutput> {
    validate_suite_params(workbench, &opts)?;
    let (all_specs, skipped_subdirs) = discover_and_validate_specs(dir, &workbench.config)?;
    let (all_specs, out_of) = choose_by_name(dir, all_specs, opts.names)?;
    let specs = filter_specs_by_tags(all_specs, opts.tags)?;

    let resolved_sha: Option<String> = match opts.sha {
        Some(sha_ref) => Some(workbench.resolve_sha(sha_ref)?),
        None if workbench.repo.is_some() => Some(workbench.resolve_sha("HEAD")?),
        None => None,
    };

    let out_dir = match opts.out_dir {
        Some(custom) => {
            std::fs::create_dir_all(custom).with_context(|| {
                format!(
                    "failed to create suite output directory '{}'",
                    custom.display()
                )
            })?;
            custom.to_path_buf()
        }
        None => {
            let suffix = resolved_sha.as_deref().map(short_sha).unwrap_or("local");
            create_unique_dir(
                &workbench.workdir.join("suite"),
                &format!("{}-{suffix}", utc_timestamp()),
            )?
        }
    };

    let budget = opts.budget_override.or_else(|| {
        opts.budget_min
            .map(|m| Duration::from_secs(m.saturating_mul(60)))
    });

    let started = Instant::now();
    let sha_ref = resolved_sha.as_deref();
    let skip_formal = opts.skip_formal;
    if !skip_formal {
        check_priority_models(workbench, dir)?;
    }
    let use_suite_containers = containers::has_suite_scoped_containers(&workbench.config);
    // `lifecycle.reuse_environment`: each worker keeps its services up between specs that need
    // the same environment, so a worker goes on with the specs that need the one it has.
    let reuse_environment = workbench.reuse_environment_enabled();
    let environments: Option<Vec<String>> = reuse_environment.then(|| {
        specs
            .iter()
            .map(|loaded| workbench.environment_key(&loaded.spec, sha_ref.unwrap_or("")))
            .collect()
    });

    // Per-worker RAII state for `scope: suite` containers.
    // Field declaration order guarantees `suite_containers` drops (removing Docker containers)
    // BEFORE `reservation` drops (releasing the slot lock).
    struct SuiteWorkerState {
        // Field order is drop order: the reusable environment goes first, then suite-scoped
        // containers, then the slot lock.
        warm: Option<WarmEnvironment>,
        initialized: bool,
        suite_containers: Option<RunningContainers>,
        startup_err: Option<String>,
        reservation: Option<Arc<SlotReservation>>,
    }

    impl SuiteWorkerState {
        fn ensure_started(&mut self, workbench: &Workbench, sha_ref: Option<&str>) {
            if self.initialized {
                return;
            }
            self.initialized = true;
            if workbench.config.is_level2() || sha_ref.is_some() {
                let sha = sha_ref.unwrap_or("");
                match workbench.reserve_slots(&[sha]) {
                    Ok(mut reserved) => {
                        if let Some(res) = reserved.pop() {
                            match RunningContainers::start_suite_containers(
                                &workbench.config,
                                &res.context,
                            ) {
                                Ok(running) => {
                                    self.suite_containers = Some(running);
                                    self.reservation = Some(res);
                                }
                                Err(err) => {
                                    self.startup_err = Some(format!("{err:#}"));
                                }
                            }
                        } else {
                            self.startup_err =
                                Some("failed to reserve slot for suite containers".to_string());
                        }
                    }
                    Err(err) => {
                        self.startup_err = Some(format!("{err:#}"));
                    }
                }
            } else {
                match SlotContext::new(
                    &workbench.config,
                    0,
                    "",
                    workbench.workdir.clone(),
                    workbench.config_dir.clone(),
                )
                .and_then(|ctx| RunningContainers::start_suite_containers(&workbench.config, &ctx))
                {
                    Ok(running) => {
                        self.suite_containers = Some(running);
                    }
                    Err(err) => {
                        self.startup_err = Some(format!("{err:#}"));
                    }
                }
            }
        }
    }

    let mut items = execute_queue_ordered(
        &specs,
        environments.as_deref(),
        usize::from(opts.parallel),
        budget,
        || SuiteWorkerState {
            warm: reuse_environment.then(WarmEnvironment::new),
            initialized: false,
            suite_containers: None,
            startup_err: None,
            reservation: None,
        },
        |state, loaded, repeat| {
            if use_suite_containers || reuse_environment {
                // A reusing worker holds one slot for its whole life: the services it keeps
                // running live on that slot's ports.
                state.ensure_started(workbench, sha_ref);
                if let Some(err) = &state.startup_err {
                    return Attempt::inconclusive(format!("suite containers startup: {err}"));
                }
            }

            let attempt_dir = match create_unique_dir(
                &workbench.evidence_root(),
                &format!("run-{}-{}", utc_timestamp(), loaded.id),
            ) {
                Ok(d) => d,
                Err(err) => {
                    return Attempt::inconclusive(format!(
                        "failed to create attempt evidence dir: {err:#}"
                    ));
                }
            };

            let spec_dir = loaded
                .file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(dir);

            match workbench.run_once(
                &loaded.spec,
                RunOnceOptions {
                    sha: sha_ref,
                    reservation: state.reservation.as_deref(),
                    reused_containers: state.suite_containers.as_ref(),
                    warm: state.warm.as_ref(),
                    fresh_environment: repeat,
                    out_dir: Some(&attempt_dir),
                    spec_dir: Some(spec_dir),
                    skip_formal,
                    generate_replay: true,
                    ..RunOnceOptions::default()
                },
            ) {
                Ok(result) => Attempt::from_run_result(result),
                Err(err) => Attempt::inconclusive(format!("run failed to start: {err:#}")),
            }
        },
    );

    collect_failed_replays(&out_dir, &mut items);

    let (formal_coverage, formal_coverage_warnings) = if skip_formal {
        (Vec::new(), Vec::new())
    } else {
        compute_suite_formal_coverage(workbench, dir, sha_ref, &specs, &items)
    };

    let mut output = build_suite_output(
        resolved_sha,
        dir.to_path_buf(),
        out_dir.clone(),
        opts.parallel,
        opts.budget_min,
        started.elapsed(),
        skipped_subdirs,
        items,
        formal_coverage,
        formal_coverage_warnings,
    )
    .redacted();
    output.out_of = out_of;

    write_suite_outputs(&out_dir, &output)?;
    Ok(output)
}
