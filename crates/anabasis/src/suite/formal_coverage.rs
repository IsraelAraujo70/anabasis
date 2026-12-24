//! Formal TLA+ model coverage aggregation and minimal uncovered-action witness discovery
//! across all passing specs in a suite.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::formal::{
    self, ActionRisk, ModelCoverageReport, ModelRisk, SuiteFormalRun, WitnessBudget, risk_order,
};
use crate::lifecycle::Workbench;
use crate::redact;
use crate::spec::FormalSpec;

use super::discovery::LoadedSpec;
use super::report::SuiteItem;
use super::scheduler::SuiteStatus;

/// Aggregated TLA+ model coverage entry serialized under `suite.json`'s `formal_coverage`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalModelCoverage {
    /// Logical TLA+ spec reference declared in the suite specs (e.g. `WalletLedger.tla`).
    pub spec: String,
    /// Redacted [`ModelCoverageReport`] returned by [`formal::compute_model_coverage`].
    #[serde(flatten)]
    pub report: ModelCoverageReport,
    /// Which uncovered actions matter most, and why (absent in reports written before it existed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<ModelRisk>,
}

/// One uncovered action in the order of [`SuiteOutput::uncovered_by_risk`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RankedGap {
    /// Position in the list, from 1.
    pub rank: usize,
    /// Logical TLA+ spec reference of the model the action is in.
    pub spec: String,
    #[serde(flatten)]
    pub risk: ActionRisk,
}

impl RankedGap {
    pub fn redacted(&self) -> Self {
        Self {
            rank: self.rank,
            spec: redact::text(&self.spec, &[]),
            risk: self.risk.redacted(&[]),
        }
    }
}

/// Every uncovered action of every model, most important first: what can be covered now before
/// what needs a bigger search before what the model cannot fire, then by [`ActionRisk::score`].
/// A tie is broken by the shorter path, then by the name of the action and of the model.
pub(super) fn rank_uncovered(coverage: &[FormalModelCoverage]) -> Vec<RankedGap> {
    let mut all: Vec<(&str, &ActionRisk)> = coverage
        .iter()
        .filter_map(|c| c.risk.as_ref().map(|r| (c.spec.as_str(), r)))
        .flat_map(|(spec, r)| r.actions.iter().map(move |a| (spec, a)))
        .collect();
    all.sort_by(|(sa, a), (sb, b)| risk_order(a, b).then_with(|| sa.cmp(sb)));
    all.into_iter()
        .enumerate()
        .map(|(i, (spec, risk))| RankedGap {
            rank: i + 1,
            spec: spec.to_string(),
            risk: risk.clone(),
        })
        .collect()
}

impl FormalModelCoverage {
    pub fn redacted(&self) -> Self {
        Self {
            spec: redact::text(&self.spec, &[]),
            report: self.report.redacted(&[]),
            risk: self.risk.as_ref().map(|r| r.redacted(&[])),
        }
    }
}

/// Canonical grouping key for a TLA+ model configuration across specs in a suite.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct FormalModelKey {
    spec_key: String,
    cfg_key: Option<String>,
    specification: Option<String>,
    init: Option<String>,
    next: Option<String>,
    constants_json: String,
    invariants: Vec<String>,
    respect_constraints: bool,
}

struct FormalModelGroup {
    spec_label: String,
    representative: FormalSpec,
    runs: Vec<SuiteFormalRun>,
}

fn canonical_formal_key(
    formal: &FormalSpec,
    workbench: &Workbench,
    search_roots: &[PathBuf],
) -> FormalModelKey {
    let (spec_key, cfg_key) =
        match formal::resolve_formal_paths(formal, &workbench.config.formal, search_roots) {
            Ok(resolved) => {
                let sp = resolved
                    .spec_path
                    .canonicalize()
                    .unwrap_or(resolved.spec_path);
                let cp = resolved
                    .cfg_path
                    .map(|p| p.canonicalize().unwrap_or(p).display().to_string());
                (sp.display().to_string(), cp)
            }
            Err(_) => (formal.spec.clone(), formal.cfg.clone()),
        };

    let constants_json =
        serde_json::to_string(&formal.constants).unwrap_or_else(|_| "{}".to_string());
    let invariants: Vec<String> = formal
        .invariants
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    FormalModelKey {
        spec_key,
        cfg_key,
        specification: formal.specification.clone(),
        init: formal.init.clone(),
        next: formal.next.clone(),
        constants_json,
        invariants,
        respect_constraints: formal.constraints.unwrap_or(true),
    }
}

fn build_suite_formal_search_roots(
    workbench: &Workbench,
    suite_dir: &Path,
    resolved_sha: Option<&str>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !roots.iter().any(|existing| existing == &p) {
            roots.push(p);
        }
    };

    if let (Some(sha), Some(_)) = (resolved_sha, &workbench.repo) {
        for cand in workbench.clean_worktree_candidates(sha) {
            if cand.is_dir() {
                push_unique(cand);
                break;
            }
        }
    }
    if let Some(repo) = &workbench.repo
        && repo.is_dir()
    {
        push_unique(repo.clone());
    }
    push_unique(workbench.config_dir.clone());
    push_unique(suite_dir.to_path_buf());
    roots
}

/// Groups formal reports across all specs in the suite by canonical TLA+ model key
/// and calls [`formal::compute_model_coverage`] for each referenced model.
pub(super) fn compute_suite_formal_coverage(
    workbench: &Workbench,
    suite_dir: &Path,
    resolved_sha: Option<&str>,
    specs: &[LoadedSpec],
    items: &[SuiteItem],
) -> (Vec<FormalModelCoverage>, Vec<String>) {
    let search_roots = build_suite_formal_search_roots(workbench, suite_dir, resolved_sha);
    let mut groups: BTreeMap<FormalModelKey, FormalModelGroup> = BTreeMap::new();

    for (loaded, item) in specs.iter().zip(items.iter()) {
        let Some(formal_spec) = &loaded.spec.formal else {
            continue;
        };
        let key = canonical_formal_key(formal_spec, workbench, &search_roots);
        let group = groups.entry(key).or_insert_with(|| FormalModelGroup {
            spec_label: formal_spec.spec.clone(),
            representative: formal_spec.clone(),
            runs: Vec::new(),
        });

        // Only passing specs contribute conforming formal behavior traces to action coverage.
        if item.status == SuiteStatus::Pass
            && let Some(report) = &item.attempt_formal_report
        {
            group.runs.push(SuiteFormalRun {
                spec_id: item.id.clone(),
                report: report.clone(),
            });
        }
    }

    let mut coverage = Vec::new();
    let mut warnings = Vec::new();

    for group in groups.into_values() {
        let budget = WitnessBudget {
            respect_constraints: group.representative.constraints.unwrap_or(true),
            ..WitnessBudget::default()
        };
        match formal::compute_model_coverage_and_risk(
            &group.representative,
            &workbench.config.formal,
            &search_roots,
            &group.runs,
            budget,
        ) {
            Ok((report, risk)) => {
                coverage.push(
                    FormalModelCoverage {
                        spec: group.spec_label,
                        report,
                        risk: Some(risk),
                    }
                    .redacted(),
                );
            }
            Err(err) => {
                let msg = redact::text(
                    &format!(
                        "failed to compute formal coverage for '{}': {err}",
                        group.spec_label
                    ),
                    &[],
                );
                eprintln!("anabasis: {msg}");
                warnings.push(msg);
            }
        }
    }

    (coverage, warnings)
}
