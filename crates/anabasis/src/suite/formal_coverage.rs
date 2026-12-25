//! Formal TLA+ model coverage aggregation and minimal uncovered-action witness discovery
//! across all passing specs in a suite.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::formal::{
    self, ActionRisk, ModelCoverageReport, ModelRisk, PRIORITY_FACTOR, SuiteFormalRun,
    WitnessBudget, mark_priority, risk_order_by,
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
    /// The model is in `formal.priority_models`: the scores of its actions count more in
    /// `uncovered_by_risk`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub priority: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// One uncovered action in the order of [`SuiteOutput::uncovered_by_risk`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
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
    let mut all: Vec<(&str, &ActionRisk, f64)> = coverage
        .iter()
        .filter_map(|c| {
            let factor = if c.priority { PRIORITY_FACTOR } else { 1.0 };
            c.risk.as_ref().map(|r| (c.spec.as_str(), r, factor))
        })
        .flat_map(|(spec, r, f)| r.actions.iter().map(move |a| (spec, a, f)))
        .collect();
    all.sort_by(|(sa, a, fa), (sb, b, fb)| {
        risk_order_by(a, a.score * fa, b, b.score * fb).then_with(|| sa.cmp(sb))
    });
    all.into_iter()
        .enumerate()
        .map(|(i, (spec, risk, _))| RankedGap {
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
            priority: self.priority,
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
    priority: bool,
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

/// Refuses `formal.priority_models` that no search root has, before anything runs.
pub(super) fn check_priority_models(workbench: &Workbench, suite_dir: &Path) -> anyhow::Result<()> {
    let roots = build_suite_formal_search_roots(workbench, suite_dir, None);
    let problems = formal::priority_model_problems(&workbench.config.formal, &roots);
    if problems.is_empty() {
        return Ok(());
    }
    anyhow::bail!("{}", problems.join("\n"))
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
    let priority_files = formal::priority_model_files(&workbench.config.formal, &search_roots);
    let mut groups: BTreeMap<FormalModelKey, FormalModelGroup> = BTreeMap::new();

    for (loaded, item) in specs.iter().zip(items.iter()) {
        let Some(formal_spec) = &loaded.spec.formal else {
            continue;
        };
        let key = canonical_formal_key(formal_spec, workbench, &search_roots);
        let priority = priority_files.iter().any(|f| f == Path::new(&key.spec_key));
        let group = groups.entry(key).or_insert_with(|| FormalModelGroup {
            spec_label: formal_spec.spec.clone(),
            priority,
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
            Ok((report, mut risk)) => {
                if group.priority {
                    mark_priority(&mut risk);
                }
                coverage.push(
                    FormalModelCoverage {
                        spec: group.spec_label,
                        report,
                        risk: Some(risk),
                        priority: group.priority,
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
