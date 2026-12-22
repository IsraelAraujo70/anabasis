//! Mode 3 (`suite-uncovered`): reads `formal_coverage` from `suite.json`, uses
//! pre-computed uncovered-action witnesses (or bounded BFS fallback), and emits
//! one validated reproduction YAML per uncovered action.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::formal::{WitnessStep, validate_model};

use super::action_map::ActionMap;
use super::emit::{
    build_probe_formal_spec, build_search_roots, compile_trace_to_spec, display_path,
    write_yaml_file,
};
use super::placeholders::parse_action_label_params;
use super::trace::{
    ActionSearchOutcome, ExtractedTrace, TraceKind, TraceTransition, search_action_witness,
};
use super::{
    SkippedSynthesis, SynthesizeMode, SynthesizeOptions, SynthesizeReport, SynthesizeStatus,
    SynthesizedSpecSummary,
};

#[derive(Debug, Clone, Deserialize)]
struct SuiteJsonInput {
    #[serde(default)]
    formal_coverage: Vec<SuiteCoverageEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct SuiteCoverageEntry {
    #[serde(default)]
    spec: Option<String>,
    #[serde(default)]
    spec_path: Option<String>,
    #[serde(default)]
    cfg_path: Option<String>,
    #[serde(default)]
    uncovered_actions: Vec<SuiteUncoveredEntry>,
}

#[derive(Debug, Clone, Deserialize)]
struct SuiteUncoveredEntry {
    action: String,
    #[serde(default)]
    witness: Option<Vec<WitnessStep>>,
}

pub(super) fn synthesize_suite_uncovered(
    opts: &SynthesizeOptions<'_>,
    action_map: &ActionMap,
    concurrency_enabled: bool,
) -> Result<SynthesizeReport> {
    let suite_path = opts
        .suite
        .ok_or_else(|| anyhow!("--suite <SUITE.json> is required in suite-uncovered mode"))?;

    if let Some(out) = opts.out
        && out.exists()
        && !out.is_dir()
    {
        bail!(
            "--out '{}' must be a directory in suite-uncovered mode",
            out.display()
        );
    }

    let raw_suite = std::fs::read_to_string(suite_path)
        .with_context(|| format!("failed to read suite report {}", suite_path.display()))?;
    let suite_data: SuiteJsonInput = serde_json::from_str(&raw_suite)
        .with_context(|| format!("failed to parse suite JSON in {}", suite_path.display()))?;

    // A map is about one model, and a suite may cover several.
    let model = opts
        .spec
        .or(action_map.formal.spec.as_deref().map(Path::new));
    let matching_entries: Vec<&SuiteCoverageEntry> = suite_data
        .formal_coverage
        .iter()
        .filter(|entry| entry_matches_spec_filter(entry, model))
        .collect();

    if matching_entries.is_empty() {
        return Ok(SynthesizeReport {
            status: SynthesizeStatus::NoUncoveredActions,
            mode: SynthesizeMode::SuiteUncovered,
            spec_path: opts.spec.map(display_path),
            cfg_path: opts.cfg.map(display_path),
            violation: None,
            invariant: None,
            budget_exceeded: false,
            states_explored: 0,
            message: "No matching formal_coverage entries found in suite.json.".to_string(),
            specs: Vec::new(),
            skipped: Vec::new(),
        });
    }

    let mut emitted_ids: BTreeSet<String> = BTreeSet::new();
    let mut specs: Vec<SynthesizedSpecSummary> = Vec::new();
    let mut skipped: Vec<SkippedSynthesis> = Vec::new();
    let mut total_states_explored = 0usize;
    let mut any_budget_exceeded = false;
    let mut report_spec_path: Option<String> = opts.spec.map(display_path);
    let mut report_cfg_path: Option<String> = opts.cfg.map(display_path);

    if let Some(out_dir) = opts.out {
        std::fs::create_dir_all(out_dir)
            .with_context(|| format!("failed to create output directory {}", out_dir.display()))?;
    }

    for entry in matching_entries {
        let resolved_entry_spec =
            resolve_entry_spec_path(entry, opts.spec, action_map, suite_path, opts.search_roots);
        let resolved_entry_cfg = opts
            .cfg
            .map(Path::to_path_buf)
            .or_else(|| entry.cfg_path.as_deref().map(PathBuf::from));

        if report_spec_path.is_none() {
            report_spec_path = resolved_entry_spec.as_deref().map(display_path);
        }
        if report_cfg_path.is_none() {
            report_cfg_path = resolved_entry_cfg.as_deref().map(display_path);
        }

        // The witnesses in the report are enough to write the specs, but not to know the names.
        if let Some(path) = resolved_entry_spec.as_deref().filter(|p| p.is_file()) {
            let formal = build_probe_formal_spec(path, resolved_entry_cfg.as_deref(), action_map)?;
            let roots = build_search_roots(opts, path);
            let model = validate_model(&formal, opts.formal_defaults, &roots)
                .map_err(|e| anyhow!("{e}"))?;
            action_map.check_names(&model.declared_actions)?;
        }

        let root_name = resolved_entry_spec
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .or_else(|| {
                entry
                    .spec
                    .as_deref()
                    .and_then(|s| Path::new(s).file_stem())
                    .and_then(|s| s.to_str())
            })
            .unwrap_or("Model")
            .to_string();

        for uncovered in &entry.uncovered_actions {
            if let Some(reason) = action_map.cannot_exercise(&uncovered.action) {
                skipped.push(SkippedSynthesis {
                    action: uncovered.action.clone(),
                    reason: reason.to_string(),
                });
                continue;
            }
            let trace_opt = if let Some(witness_steps) = &uncovered.witness
                && witness_steps.len() >= 2
            {
                Some(trace_from_witness_steps(
                    &uncovered.action,
                    &root_name,
                    resolved_entry_spec.clone(),
                    resolved_entry_cfg.clone(),
                    witness_steps,
                )?)
            } else if let Some(spec_path) = &resolved_entry_spec {
                let probe_formal =
                    build_probe_formal_spec(spec_path, resolved_entry_cfg.as_deref(), action_map)?;
                let search_roots = build_search_roots(opts, spec_path);
                match search_action_witness(
                    &probe_formal,
                    action_map,
                    opts.formal_defaults,
                    &search_roots,
                    &uncovered.action,
                    opts.max_states,
                    opts.max_depth,
                )? {
                    ActionSearchOutcome::Found { trace } => {
                        total_states_explored =
                            total_states_explored.saturating_add(trace.states_explored);
                        Some(trace)
                    }
                    ActionSearchOutcome::Unreachable {
                        states_explored,
                        hit_budget,
                        ..
                    } => {
                        total_states_explored =
                            total_states_explored.saturating_add(states_explored);
                        if hit_budget {
                            any_budget_exceeded = true;
                        }
                        skipped.push(SkippedSynthesis {
                            action: uncovered.action.clone(),
                            reason: if hit_budget {
                                "unreachable within search budget".to_string()
                            } else {
                                "unreachable from Init".to_string()
                            },
                        });
                        None
                    }
                }
            } else {
                skipped.push(SkippedSynthesis {
                    action: uncovered.action.clone(),
                    reason: "no pre-computed witness in suite.json and no --spec path available for fallback search".to_string(),
                });
                None
            };

            let Some(trace) = trace_opt else {
                continue;
            };

            if let Some(unmapped) = trace
                .transitions
                .iter()
                .find(|tr| !action_map.actions.contains_key(&tr.action))
            {
                skipped.push(SkippedSynthesis {
                    action: uncovered.action.clone(),
                    reason: format!("unmapped action '{}' in witness", unmapped.action),
                });
                continue;
            }

            let compiled = compile_trace_to_spec(
                &trace,
                action_map,
                concurrency_enabled,
                opts.out,
                opts.search_roots,
                Some(&mut emitted_ids),
            )?;
            if let Err(e) = compiled.spec.check_reads_state() {
                skipped.push(SkippedSynthesis {
                    action: uncovered.action.clone(),
                    reason: format!("{e:#}"),
                });
                continue;
            }

            let out_file = if let Some(out_dir) = opts.out {
                let target_file = out_dir.join(format!("{}.yaml", compiled.spec.id));
                write_yaml_file(&target_file, &compiled.yaml)?;
                Some(target_file)
            } else {
                None
            };

            specs.push(SynthesizedSpecSummary {
                id: compiled.spec.id.clone(),
                title: compiled.spec.title.clone(),
                target: uncovered.action.clone(),
                yaml: out_file.is_none().then_some(compiled.yaml),
                out_file,
                steps: compiled.spec.steps.len(),
                trace_len: compiled.trace_len,
                concurrent_groups: compiled.concurrent_groups,
                actions: compiled.actions,
                not_driven: compiled.not_driven,
            });
        }
    }

    let status = if specs.is_empty() {
        SynthesizeStatus::NoUncoveredActions
    } else {
        SynthesizeStatus::Synthesized
    };
    let message = if specs.is_empty() {
        format!(
            "No uncovered-action specs synthesized ({} skipped).",
            skipped.len()
        )
    } else {
        format!(
            "Synthesized {} uncovered-action reproduction spec(s) ({} skipped).",
            specs.len(),
            skipped.len()
        )
    };

    Ok(SynthesizeReport {
        status,
        mode: SynthesizeMode::SuiteUncovered,
        spec_path: report_spec_path,
        cfg_path: report_cfg_path,
        violation: None,
        invariant: None,
        budget_exceeded: any_budget_exceeded,
        states_explored: total_states_explored,
        message,
        specs,
        skipped,
    })
}

fn entry_matches_spec_filter(entry: &SuiteCoverageEntry, spec_filter: Option<&Path>) -> bool {
    let Some(filter) = spec_filter else {
        return true;
    };
    let filter_name = filter.file_name().and_then(|s| s.to_str());
    let filter_disp = display_path(filter);

    for candidate in [entry.spec.as_deref(), entry.spec_path.as_deref()]
        .into_iter()
        .flatten()
    {
        if candidate == filter_disp {
            return true;
        }
        if let Some(fname) = filter_name
            && Path::new(candidate).file_name().and_then(|s| s.to_str()) == Some(fname)
        {
            return true;
        }
    }
    false
}

fn resolve_entry_spec_path(
    entry: &SuiteCoverageEntry,
    cli_spec: Option<&Path>,
    action_map: &ActionMap,
    suite_path: &Path,
    search_roots: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(spec) = cli_spec {
        return Some(spec.to_path_buf());
    }
    let suite_dir = suite_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    for raw in [
        entry.spec_path.as_deref(),
        entry.spec.as_deref(),
        action_map.formal.spec.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        let p = Path::new(raw);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
        let rel = suite_dir.join(p);
        if rel.is_file() {
            return Some(rel);
        }
        for root in search_roots {
            let candidate = root.join(p);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    entry
        .spec_path
        .as_deref()
        .or(entry.spec.as_deref())
        .map(PathBuf::from)
}

fn trace_from_witness_steps(
    target_action: &str,
    root_name: &str,
    spec_path: Option<PathBuf>,
    cfg_path: Option<PathBuf>,
    steps: &[WitnessStep],
) -> Result<ExtractedTrace> {
    if steps.len() < 2 {
        bail!("witness for action '{target_action}' must contain Init and at least one transition");
    }

    let initial_state = steps[0].state.clone();
    let mut transitions = Vec::with_capacity(steps.len() - 1);
    let mut prev_state = initial_state.clone();

    for (idx, step) in steps.iter().skip(1).enumerate() {
        let action = step.action.clone().ok_or_else(|| {
            anyhow!(
                "witness for action '{target_action}': step {} is missing an action name",
                idx + 1
            )
        })?;
        let params = step
            .action_label
            .as_deref()
            .map(parse_action_label_params)
            .unwrap_or_default();
        transitions.push(TraceTransition {
            action,
            action_label: step.action_label.clone(),
            params,
            named_params: BTreeMap::new(),
            prev_state,
            state: step.state.clone(),
        });
        prev_state = step.state.clone();
    }

    Ok(ExtractedTrace {
        kind: TraceKind::ActionWitness {
            target_action: target_action.to_string(),
        },
        root_name: root_name.to_string(),
        spec_path,
        cfg_path,
        initial_state,
        transitions,
        states_explored: 0,
    })
}
