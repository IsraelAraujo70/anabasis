//! Model-guided concurrency fuzzing and automatic shrinking (`anabasis explore`).
//!
//! Uses the embedded `everystate` TLA+ engine to drive a live API through
//! coverage-guided sequential and concurrent (`http_concurrent`) traces derived
//! from a `.tla`/`.cfg` model and `action_map.yaml`. When a real violation
//! (`FormalStatus::Invariant`, `FormalStatus::Mismatch`, or concrete `Proof`
//! step failure) is detected, automatically shrinks the failing trace using
//! model-grounded delta-debugging (prefix search, single-step deletion, and
//! concurrent burst size reduction) down to the smallest valid reproduction
//! YAML, writing `repro-<n>.yaml`, dual-track `repro-<n>-replay.{html,md}`,
//! `explore.json`, and `explore.md`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use everystate::checker::{CheckOptions, Checker, LnCheck};
use everystate::eval::StateRef;
use everystate::model::Model;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::FormalDefaults;
use crate::containers::{self, RunningContainers};
use crate::formal::{self, FormalStatus};
use crate::lifecycle::{
    RunOnceOptions, SlotContext, SlotReservation, Workbench, attach_run_replay,
};
use crate::redact;
use crate::runner::{Outcome, RunResult};
use crate::spec::{
    FormalMode, FormalSpec, HttpConcurrentExpect, HttpConcurrentStep, HttpStep,
    MAX_CONCURRENT_REQUESTS, MAX_FORMAL_HIDDEN, ObserveSpec, ReproductionSpec, Role, StatusExpect,
    StatusOneOf, Step,
};
use crate::synthesize::{
    ActionMap, ActionTemplate, TraceTransition, build_probe_formal_spec, compact_spec_observations,
    display_path, expand_transition_steps, format_output_formal_path, hash_state,
    interpolate_initial_observe, merge_observations, render_and_validate_spec, slugify,
    state_passes_constraints, state_to_json_map, transition_from_action,
};

/// Stack size (8 MiB) for the dedicated `everystate` model driver thread.
const EVERYSTATE_THREAD_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Maximum file size copied for `replay.html` or `replay.md` (64 MiB).
const MAX_COPIED_REPLAY_BYTES: u64 = 64 * 1024 * 1024;

/// Default number of exploration iterations (`--iterations`).
pub const DEFAULT_EXPLORE_ITERATIONS: usize = 20;

/// Default maximum trace depth per iteration (`--max-depth`).
pub const DEFAULT_EXPLORE_MAX_DEPTH: usize = 8;

/// Default deterministic PRNG seed (`--seed`).
pub const DEFAULT_EXPLORE_SEED: u64 = 42;

/// Default probability of injecting a concurrent burst (`--concurrency`).
pub const DEFAULT_EXPLORE_CONCURRENCY: f64 = 0.35;

/// Default maximum distinct bugs to collect before stopping (`--max-bugs`).
pub const DEFAULT_EXPLORE_MAX_BUGS: usize = 1;

/// Default maximum live shrinking runs per discovered bug (`--shrink-budget`).
pub const DEFAULT_EXPLORE_SHRINK_BUDGET: usize = 20;

/// HTTP client rejection status codes tolerated from losing requests in a
/// competing (non-commuting) concurrent burst.
const COMPETING_BURST_CLIENT_STATUSES: &[u16] = &[400, 404, 409, 412, 422, 429];

// -----------------------------------------------------------------------------
// Deterministic PRNG (SplitMix64 — pure Rust, zero external crates)
// -----------------------------------------------------------------------------

/// Cross-platform deterministic SplitMix64 PRNG keyed by `--seed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Creates a new generator initialized with `seed`.
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generates the next pseudo-random `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generates a uniform `f64` in `[0.0, 1.0)` using the top 53 bits.
    pub fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Generates a uniform index in `0..upper` without modulo bias.
    pub fn gen_range(&mut self, upper: usize) -> usize {
        assert!(upper > 0, "SplitMix64::gen_range requires upper > 0");
        let u = upper as u64;
        let zone = u64::MAX - (u64::MAX % u);
        loop {
            let v = self.next_u64();
            if v < zone {
                return (v % u) as usize;
            }
        }
    }

    /// Samples an index from `weights` proportionally to positive finite weights.
    /// Falls back to uniform selection if all weights are non-positive.
    pub fn pick_weighted(&mut self, weights: &[f64]) -> usize {
        assert!(
            !weights.is_empty(),
            "pick_weighted requires non-empty slice"
        );
        let total: f64 = weights
            .iter()
            .copied()
            .filter(|w| w.is_finite() && *w > 0.0)
            .sum();
        if !total.is_finite() || total <= 0.0 {
            return self.gen_range(weights.len());
        }
        let target = self.next_f64() * total;
        let mut acc = 0.0;
        let mut last_positive = 0usize;
        for (idx, &w) in weights.iter().enumerate() {
            if w.is_finite() && w > 0.0 {
                last_positive = idx;
                acc += w;
                if target < acc {
                    return idx;
                }
            }
        }
        last_positive
    }
}

// -----------------------------------------------------------------------------
// Public Options & Report Schema (`explore.json` + `explore.md`)
// -----------------------------------------------------------------------------

/// Options passed to [`run_explore`].
#[derive(Debug, Clone)]
pub struct ExploreOptions<'a> {
    pub spec: &'a Path,
    pub cfg: Option<&'a Path>,
    pub map: &'a Path,
    pub sha: Option<&'a str>,
    pub iterations: usize,
    pub max_depth: usize,
    pub seed: u64,
    pub concurrency: f64,
    pub max_bugs: usize,
    pub shrink_budget: usize,
    pub out_dir: Option<&'a Path>,
}

/// Metadata for one discovered and automatically shrunk failing reproduction.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ShrunkRepro {
    pub id: String,
    pub original_steps: usize,
    pub shrunk_steps: usize,
    pub kind: String,
    pub summary: String,
    pub yaml_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariant_name: Option<String>,
}

impl ShrunkRepro {
    pub fn redacted(&self) -> Self {
        Self {
            id: redact::text(&self.id, &[]),
            original_steps: self.original_steps,
            shrunk_steps: self.shrunk_steps,
            kind: redact::text(&self.kind, &[]),
            summary: redact::text(&redact::marked(&self.summary, redact::MAX_ONE_LINE), &[]),
            yaml_path: redact::text(&self.yaml_path, &[]),
            replay_path: self.replay_path.as_deref().map(|p| redact::text(p, &[])),
            formal_status: self.formal_status.as_deref().map(|s| redact::text(s, &[])),
            invariant_name: self.invariant_name.as_deref().map(|s| redact::text(s, &[])),
        }
    }
}

/// Complete redacted report emitted to `explore.json` and stdout by `anabasis explore`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExploreReport {
    pub spec: String,
    pub seed: u64,
    pub iterations: usize,
    pub unique_states: usize,
    pub total_actions: usize,
    pub covered_actions: Vec<String>,
    pub uncovered_actions: Vec<String>,
    pub coverage_pct: f64,
    pub bugs_found: usize,
    pub inconclusive_runs: usize,
    pub duration_ms: u64,
    pub shrunk_repros: Vec<ShrunkRepro>,
    /// Number of iterations that completed with `Outcome::Pass` (used for exit code).
    #[serde(skip)]
    pub(crate) passed_runs: usize,
    /// Output directory where `explore.json`, `explore.md`, and `repro-*.yaml` were written.
    #[serde(skip)]
    pub out_dir: PathBuf,
}

impl ExploreReport {
    /// Exit code per the Anabasis v2 contract:
    /// - `1` if one or more real bugs were discovered (`bugs_found > 0`).
    /// - `0` if no bugs were found and at least one iteration passed (`passed_runs > 0`).
    /// - `2` if no iteration passed (all runs were `Inconclusive` / environment errors).
    pub fn exit_code(&self) -> u8 {
        if self.bugs_found > 0 {
            crate::cli::EXIT_FAIL
        } else if self.passed_runs > 0 {
            crate::cli::EXIT_OK
        } else {
            crate::cli::EXIT_INCONCLUSIVE
        }
    }

    /// Returns a copy with all dynamic strings scrubbed through [`crate::redact`].
    pub fn redacted(&self) -> Self {
        Self {
            spec: redact::text(&self.spec, &[]),
            seed: self.seed,
            iterations: self.iterations,
            unique_states: self.unique_states,
            total_actions: self.total_actions,
            covered_actions: self
                .covered_actions
                .iter()
                .map(|a| redact::text(a, &[]))
                .collect(),
            uncovered_actions: self
                .uncovered_actions
                .iter()
                .map(|a| redact::text(a, &[]))
                .collect(),
            coverage_pct: self.coverage_pct,
            bugs_found: self.bugs_found,
            inconclusive_runs: self.inconclusive_runs,
            duration_ms: self.duration_ms,
            shrunk_repros: self
                .shrunk_repros
                .iter()
                .map(ShrunkRepro::redacted)
                .collect(),
            passed_runs: self.passed_runs,
            out_dir: self.out_dir.clone(),
        }
    }

    /// Renders a human-readable Markdown summary (`explore.md`).
    pub fn render_markdown(&self) -> String {
        let clean = self.redacted();
        let mut md = String::new();
        md.push_str("# Anabasis Explore Report\n\n");

        let verdict = if clean.bugs_found > 0 {
            format!("FAIL ({} bug(s) discovered)", clean.bugs_found)
        } else if clean.passed_runs > 0 {
            "PASS (no bugs discovered)".to_string()
        } else {
            "INCONCLUSIVE (no successful iterations)".to_string()
        };

        md.push_str("| Metric | Value |\n");
        md.push_str("| --- | --- |\n");
        md.push_str(&format!("| Verdict | **{verdict}** |\n"));
        md.push_str(&format!("| TLA+ Spec | `{}` |\n", md_cell(&clean.spec)));
        md.push_str(&format!("| Seed | `{}` |\n", clean.seed));
        md.push_str(&format!("| Iterations | {} |\n", clean.iterations));
        md.push_str(&format!("| Unique States | {} |\n", clean.unique_states));
        md.push_str(&format!(
            "| Action Coverage | {}/{} ({:.1}%) |\n",
            clean.covered_actions.len(),
            clean.total_actions,
            clean.coverage_pct
        ));
        md.push_str(&format!("| Bugs Found | {} |\n", clean.bugs_found));
        md.push_str(&format!(
            "| Inconclusive Runs | {} |\n",
            clean.inconclusive_runs
        ));
        md.push_str(&format!(
            "| Duration | {} |\n\n",
            format_duration_ms(clean.duration_ms)
        ));

        md.push_str("## TLA+ Action Coverage\n\n");
        if clean.covered_actions.is_empty() {
            md.push_str("- **Covered:** _none_\n");
        } else {
            let list: Vec<String> = clean
                .covered_actions
                .iter()
                .map(|a| format!("`{}`", md_cell(a)))
                .collect();
            md.push_str(&format!("- **Covered:** {}\n", list.join(", ")));
        }
        if clean.uncovered_actions.is_empty() {
            md.push_str("- **Uncovered:** _none_\n\n");
        } else {
            let list: Vec<String> = clean
                .uncovered_actions
                .iter()
                .map(|a| format!("`{}`", md_cell(a)))
                .collect();
            md.push_str(&format!("- **Uncovered:** {}\n\n", list.join(", ")));
        }

        md.push_str("## Discovered Bugs\n\n");
        if clean.shrunk_repros.is_empty() {
            md.push_str("No bugs discovered.\n");
        } else {
            md.push_str(
                "| Bug | Kind | Steps (orig → shrunk) | Formal / Invariant | Repro YAML | Dual-Track Replay | Summary |\n",
            );
            md.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
            for repro in &clean.shrunk_repros {
                let formal_cell = match (&repro.formal_status, &repro.invariant_name) {
                    (Some(st), Some(inv)) => format!("`{}` (`{}`)", md_cell(st), md_cell(inv)),
                    (Some(st), None) => format!("`{}`", md_cell(st)),
                    (None, Some(inv)) => format!("`{}`", md_cell(inv)),
                    (None, None) => "—".to_string(),
                };
                let yaml_link = format_md_link(&repro.yaml_path);
                let replay_link = repro
                    .replay_path
                    .as_deref()
                    .map(format_md_link)
                    .unwrap_or_else(|| "—".to_string());
                md.push_str(&format!(
                    "| `{}` | `{}` | {} → {} | {} | {} | {} | {} |\n",
                    md_cell(&repro.id),
                    md_cell(&repro.kind),
                    repro.original_steps,
                    repro.shrunk_steps,
                    formal_cell,
                    yaml_link,
                    replay_link,
                    md_cell(&repro.summary),
                ));
            }
        }

        md
    }
}

/// Serializes [`ExploreReport`] to pretty-printed JSON after passing the full
/// JSON tree through the single-exit [`redact::value`] pipeline.
pub fn serialize_redacted_json(report: &ExploreReport) -> Result<String> {
    let clean_report = report.redacted();
    let raw =
        serde_json::to_value(&clean_report).context("failed to serialize explore report JSON")?;
    let clean = redact::value(&raw, &[]);
    serde_json::to_string_pretty(&clean).context("failed to format explore.json")
}

// -----------------------------------------------------------------------------
// Internal Trace & Failure Representations
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) enum CandidateEvent {
    Sequential {
        act_idx: usize,
        transition: TraceTransition,
    },
    ConcurrentBurst {
        act_indices: Vec<usize>,
        transitions: Vec<TraceTransition>,
        commuting: bool,
    },
}

impl CandidateEvent {
    fn plan(&self) -> EventPlan {
        match self {
            CandidateEvent::Sequential { act_idx, .. } => {
                EventPlan::Sequential { act_idx: *act_idx }
            }
            CandidateEvent::ConcurrentBurst {
                act_indices,
                commuting,
                ..
            } => EventPlan::ConcurrentBurst {
                act_indices: act_indices.clone(),
                commuting: *commuting,
            },
        }
    }

    fn action_signature(&self) -> String {
        match self {
            CandidateEvent::Sequential { transition, .. } => transition.action.clone(),
            CandidateEvent::ConcurrentBurst { transitions, .. } => {
                let mut names: Vec<&str> = transitions.iter().map(|t| t.action.as_str()).collect();
                names.sort_unstable();
                format!("concurrent({})", names.join("+"))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum EventPlan {
    Sequential {
        act_idx: usize,
    },
    ConcurrentBurst {
        act_indices: Vec<usize>,
        commuting: bool,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct CandidateTrace {
    pub(crate) root_name: String,
    pub(crate) spec_path: PathBuf,
    pub(crate) cfg_path: Option<PathBuf>,
    pub(crate) init_index: usize,
    pub(crate) initial_state: BTreeMap<String, Value>,
    pub(crate) events: Vec<CandidateEvent>,
    pub(crate) visited_state_hashes: Vec<u64>,
}

impl CandidateTrace {
    fn event_plans(&self) -> Vec<EventPlan> {
        self.events.iter().map(CandidateEvent::plan).collect()
    }

    fn executed_action_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for ev in &self.events {
            match ev {
                CandidateEvent::Sequential { transition, .. } => {
                    names.push(transition.action.clone());
                }
                CandidateEvent::ConcurrentBurst { transitions, .. } => {
                    for tr in transitions {
                        names.push(tr.action.clone());
                    }
                }
            }
        }
        names
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FailureKind {
    FormalInvariant(Option<String>),
    FormalMismatch,
    ConcreteProof,
}

impl FailureKind {
    fn classify(result: &RunResult) -> Option<Self> {
        if result.outcome != Outcome::Fail {
            return None;
        }
        if let Some(report) = &result.formal_report {
            match report.status {
                FormalStatus::Invariant => {
                    let inv = report
                        .diagnostics
                        .as_ref()
                        .and_then(|d| d.invariant_name.clone());
                    return Some(Self::FormalInvariant(inv));
                }
                FormalStatus::Mismatch => {
                    return Some(Self::FormalMismatch);
                }
                _ => {}
            }
        }
        Some(Self::ConcreteProof)
    }

    /// Returns `true` when `candidate` preserves the failure nature of `self`.
    fn matches_for_shrink(&self, candidate: &Self) -> bool {
        match (self, candidate) {
            (Self::FormalInvariant(Some(expected)), Self::FormalInvariant(Some(actual))) => {
                expected == actual
            }
            (Self::FormalInvariant(None), Self::FormalInvariant(_)) => true,
            (Self::FormalMismatch, Self::FormalMismatch | Self::FormalInvariant(_)) => true,
            (Self::ConcreteProof, _) => true,
            _ => false,
        }
    }

    fn kind_str(&self) -> &'static str {
        match self {
            Self::FormalInvariant(_) => "formal_invariant",
            Self::FormalMismatch => "formal_mismatch",
            Self::ConcreteProof => "concrete_proof",
        }
    }

    fn invariant_name(&self) -> Option<String> {
        match self {
            Self::FormalInvariant(inv) => inv.clone(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BugFingerprint {
    kind: String,
    invariant_name: Option<String>,
    action_sequence: Vec<String>,
}

impl BugFingerprint {
    fn from_bug(kind: &FailureKind, trace: &CandidateTrace) -> Self {
        Self {
            kind: kind.kind_str().to_string(),
            invariant_name: kind.invariant_name(),
            action_sequence: trace
                .events
                .iter()
                .map(CandidateEvent::action_signature)
                .collect(),
        }
    }
}

// -----------------------------------------------------------------------------
// Persistent `everystate` Model Worker Thread
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct ModelInitInfo {
    pub(crate) spec_path: PathBuf,
    pub(crate) declared_actions: Vec<String>,
}

enum ModelCmd {
    GenerateTrace {
        max_depth: usize,
        concurrency: f64,
        confirmed_covered: BTreeSet<String>,
        reply: mpsc::Sender<Result<CandidateTrace>>,
    },
    RegroundTrace {
        init_index: usize,
        plan: Vec<EventPlan>,
        reply: mpsc::Sender<Result<Option<CandidateTrace>>>,
    },
}

pub(crate) struct ModelDriver {
    pub(crate) info: ModelInitInfo,
    cmd_tx: Option<mpsc::Sender<ModelCmd>>,
    handle: Option<JoinHandle<()>>,
}

impl ModelDriver {
    pub(crate) fn spawn(
        formal_spec: FormalSpec,
        defaults: FormalDefaults,
        search_roots: Vec<PathBuf>,
        action_map: &ActionMap,
        seed: u64,
    ) -> Result<Self> {
        let mapped_actions: BTreeSet<String> = action_map.actions.keys().cloned().collect();
        let http_groupable_actions = detect_http_groupable_actions(action_map);
        let same_action_groups = action_map.concurrency.same_action_groups.clone();

        let (init_tx, init_rx) = mpsc::channel::<Result<ModelInitInfo>>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<ModelCmd>();

        let handle = std::thread::Builder::new()
            .name("anabasis-explore-model".to_string())
            .stack_size(EVERYSTATE_THREAD_STACK_BYTES)
            .spawn(move || {
                everystate::arena::run(move || {
                    run_model_worker(
                        formal_spec,
                        defaults,
                        search_roots,
                        mapped_actions,
                        http_groupable_actions,
                        same_action_groups,
                        seed,
                        init_tx,
                        cmd_rx,
                    );
                });
            })
            .context("failed to spawn everystate exploration worker thread")?;

        let info = init_rx
            .recv()
            .map_err(|_| anyhow!("everystate exploration worker terminated before init"))??;

        Ok(Self {
            info,
            cmd_tx: Some(cmd_tx),
            handle: Some(handle),
        })
    }

    pub(crate) fn generate_trace(
        &self,
        max_depth: usize,
        concurrency: f64,
        confirmed_covered: &BTreeSet<String>,
    ) -> Result<CandidateTrace> {
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| anyhow!("model driver already shut down"))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(ModelCmd::GenerateTrace {
            max_depth,
            concurrency,
            confirmed_covered: confirmed_covered.clone(),
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("everystate model worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("everystate model worker dropped reply channel"))?
    }

    fn reground_trace(
        &self,
        init_index: usize,
        plan: Vec<EventPlan>,
    ) -> Result<Option<CandidateTrace>> {
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| anyhow!("model driver already shut down"))?;
        let (reply_tx, reply_rx) = mpsc::channel();
        tx.send(ModelCmd::RegroundTrace {
            init_index,
            plan,
            reply: reply_tx,
        })
        .map_err(|_| anyhow!("everystate model worker channel closed"))?;
        reply_rx
            .recv()
            .map_err(|_| anyhow!("everystate model worker dropped reply channel"))?
    }
}

impl Drop for ModelDriver {
    fn drop(&mut self) {
        self.cmd_tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_model_worker(
    formal_spec: FormalSpec,
    defaults: FormalDefaults,
    search_roots: Vec<PathBuf>,
    mapped_actions: BTreeSet<String>,
    http_groupable_actions: BTreeSet<String>,
    same_action_groups: Vec<String>,
    seed: u64,
    init_tx: mpsc::Sender<Result<ModelInitInfo>>,
    cmd_rx: mpsc::Receiver<ModelCmd>,
) {
    let loaded = match formal::load_model(&formal_spec, &defaults, &search_roots) {
        Ok(l) => l,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow!("{e}")));
            return;
        }
    };

    let model = &loaded.model;
    let respect_constraints = formal_spec.constraints.unwrap_or(true);
    let ck = Checker::new(
        model,
        CheckOptions {
            check_deadlock: false,
            record_graph: false,
            lncheck: LnCheck::Off,
            par: None,
            store: None,
        },
    );

    if let Some(res) = ck.check_assumptions() {
        let _ = init_tx.send(Err(anyhow!(
            "TLA+ assumption failed: {}",
            res.message.unwrap_or_else(|| res.status.to_string())
        )));
        return;
    }

    let declared_actions: Vec<String> = model
        .actions
        .iter()
        .map(|a| a.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    let mapped_declared_actions: Vec<String> = declared_actions
        .iter()
        .filter(|a| mapped_actions.contains(*a))
        .cloned()
        .collect();

    if mapped_declared_actions.is_empty() {
        let _ = init_tx.send(Err(anyhow!(
            "action_map.actions has no overlap with TLA+ model '{}' declared actions [{}]",
            model.root_name,
            declared_actions.join(", ")
        )));
        return;
    }

    let raw_inits = match ck.enumerate_init() {
        Ok(states) => states,
        Err(e) => {
            let _ = init_tx.send(Err(anyhow!("{}", ck.describe_err(&e, true))));
            return;
        }
    };

    let nvars = model.vars.len();
    let mut init_states: Vec<(StateRef, u64)> = Vec::new();
    let mut seen_init_hashes: HashSet<u64> = HashSet::new();
    for st in raw_inits {
        if respect_constraints {
            match state_passes_constraints(&ck, model, None, &st) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    let _ = init_tx.send(Err(anyhow!("{}", ck.describe_err(&e, true))));
                    return;
                }
            }
        }
        let h = match hash_state(&st, nvars) {
            Ok(h) => h,
            Err(e) => {
                let _ = init_tx.send(Err(anyhow!("{}", ck.describe_err(&e, true))));
                return;
            }
        };
        if seen_init_hashes.insert(h) {
            init_states.push((st, h));
        }
    }

    if init_states.is_empty() {
        let _ = init_tx.send(Err(anyhow!(
            "TLA+ model '{}' produced 0 valid Init states",
            model.root_name
        )));
        return;
    }

    let info = ModelInitInfo {
        spec_path: loaded.spec_path.clone(),
        declared_actions,
    };

    if init_tx.send(Ok(info)).is_err() {
        return;
    }

    let mut state = WorkerExplorerState {
        rng: SplitMix64::new(seed),
        global_visited_states: HashSet::new(),
        global_action_hits: BTreeMap::new(),
        global_label_hits: BTreeMap::new(),
        init_hits: vec![0usize; init_states.len()],
    };

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            ModelCmd::GenerateTrace {
                max_depth,
                concurrency,
                confirmed_covered,
                reply,
            } => {
                let res = generate_guided_trace(
                    model,
                    &ck,
                    &loaded.spec_path,
                    loaded.cfg_path.as_deref(),
                    &init_states,
                    respect_constraints,
                    &mapped_actions,
                    &http_groupable_actions,
                    &same_action_groups,
                    max_depth,
                    concurrency,
                    &confirmed_covered,
                    &mut state,
                );
                let _ = reply.send(res);
            }
            ModelCmd::RegroundTrace {
                init_index,
                plan,
                reply,
            } => {
                let res = reground_plan(
                    model,
                    &ck,
                    &loaded.spec_path,
                    loaded.cfg_path.as_deref(),
                    &init_states,
                    respect_constraints,
                    init_index,
                    &plan,
                );
                let _ = reply.send(res);
            }
        }
    }
}

struct WorkerExplorerState {
    rng: SplitMix64,
    global_visited_states: HashSet<u64>,
    global_action_hits: BTreeMap<String, usize>,
    global_label_hits: BTreeMap<String, usize>,
    init_hits: Vec<usize>,
}

struct EnabledTransition {
    act_idx: usize,
    action_name: String,
    action_label: String,
    succ_state: StateRef,
    succ_hash: u64,
}

#[allow(clippy::too_many_arguments)]
fn generate_guided_trace(
    model: &Model,
    ck: &Checker<'_>,
    spec_path: &Path,
    cfg_path: Option<&Path>,
    init_states: &[(StateRef, u64)],
    respect_constraints: bool,
    mapped_actions: &BTreeSet<String>,
    http_groupable_actions: &BTreeSet<String>,
    same_action_groups: &[String],
    max_depth: usize,
    concurrency: f64,
    confirmed_covered: &BTreeSet<String>,
    st: &mut WorkerExplorerState,
) -> Result<CandidateTrace> {
    let nvars = model.vars.len();

    // Pick Init state favoring least-visited initial states.
    let init_weights: Vec<f64> = st
        .init_hits
        .iter()
        .map(|&hits| 1.0 / (1.0 + hits as f64))
        .collect();
    let init_index = st.rng.pick_weighted(&init_weights);
    st.init_hits[init_index] += 1;

    let (mut cur_state, cur_hash) = init_states[init_index].clone();
    let initial_state = state_to_json_map(model, &cur_state);
    let mut cur_json = initial_state.clone();

    let mut visited_state_hashes = vec![cur_hash];
    let mut trace_visited: HashSet<u64> = HashSet::new();
    trace_visited.insert(cur_hash);
    st.global_visited_states.insert(cur_hash);

    let mut walk_actions: BTreeSet<String> = BTreeSet::new();
    let mut events: Vec<CandidateEvent> = Vec::new();

    for _depth in 0..max_depth {
        let enabled = enumerate_mapped_enabled(
            model,
            ck,
            &cur_state,
            nvars,
            respect_constraints,
            mapped_actions,
        )?;
        if enabled.is_empty() {
            break;
        }

        // Compute coverage-guided weight for every enabled transition.
        let weights: Vec<f64> = enabled
            .iter()
            .map(|e| transition_weight(e, confirmed_covered, &walk_actions, &trace_visited, st))
            .collect();

        // Check whether to inject a concurrent burst at this step.
        let want_concurrent = concurrency > 0.0 && st.rng.next_f64() < concurrency;
        if want_concurrent {
            let http_eligible: Vec<usize> = enabled
                .iter()
                .enumerate()
                .filter(|(_, e)| http_groupable_actions.contains(&e.action_name))
                .map(|(idx, _)| idx)
                .collect();

            if !http_eligible.is_empty()
                && let Some(burst_choice) = choose_concurrent_burst(
                    model,
                    ck,
                    &cur_state,
                    &cur_json,
                    nvars,
                    respect_constraints,
                    &enabled,
                    &weights,
                    &http_eligible,
                    same_action_groups,
                    &mut st.rng,
                )?
            {
                match burst_choice {
                    ChosenBurst::Commuting {
                        act_indices,
                        transitions,
                        intermediate_hashes,
                        final_state,
                        final_json,
                        final_hash,
                    } => {
                        for h in intermediate_hashes {
                            visited_state_hashes.push(h);
                            trace_visited.insert(h);
                            st.global_visited_states.insert(h);
                        }
                        visited_state_hashes.push(final_hash);
                        trace_visited.insert(final_hash);
                        st.global_visited_states.insert(final_hash);

                        for tr in &transitions {
                            walk_actions.insert(tr.action.clone());
                            *st.global_action_hits.entry(tr.action.clone()).or_insert(0) += 1;
                            let lbl = tr.action_label.clone().unwrap_or_else(|| tr.action.clone());
                            *st.global_label_hits.entry(lbl).or_insert(0) += 1;
                        }

                        events.push(CandidateEvent::ConcurrentBurst {
                            act_indices,
                            transitions,
                            commuting: true,
                        });
                        cur_state = final_state;
                        cur_json = final_json;
                        continue;
                    }
                    ChosenBurst::Competing {
                        act_indices,
                        transitions,
                        candidate_hashes,
                    } => {
                        for h in candidate_hashes {
                            visited_state_hashes.push(h);
                            st.global_visited_states.insert(h);
                        }
                        for tr in &transitions {
                            walk_actions.insert(tr.action.clone());
                            *st.global_action_hits.entry(tr.action.clone()).or_insert(0) += 1;
                            let lbl = tr.action_label.clone().unwrap_or_else(|| tr.action.clone());
                            *st.global_label_hits.entry(lbl).or_insert(0) += 1;
                        }

                        events.push(CandidateEvent::ConcurrentBurst {
                            act_indices,
                            transitions,
                            commuting: false,
                        });
                        // Winner is nondeterministic on a clean API, so end the walk cleanly here.
                        break;
                    }
                }
            }
        }

        // Sequential coverage-guided step.
        let chosen_idx = st.rng.pick_weighted(&weights);
        let chosen = &enabled[chosen_idx];
        let next_json = state_to_json_map(model, &chosen.succ_state);
        let tr =
            transition_from_action(&model.actions[chosen.act_idx], cur_json, next_json.clone());

        walk_actions.insert(chosen.action_name.clone());
        *st.global_action_hits
            .entry(chosen.action_name.clone())
            .or_insert(0) += 1;
        *st.global_label_hits
            .entry(chosen.action_label.clone())
            .or_insert(0) += 1;
        visited_state_hashes.push(chosen.succ_hash);
        trace_visited.insert(chosen.succ_hash);
        st.global_visited_states.insert(chosen.succ_hash);

        events.push(CandidateEvent::Sequential {
            act_idx: chosen.act_idx,
            transition: tr,
        });

        cur_state = chosen.succ_state.clone();
        cur_json = next_json;
    }

    Ok(CandidateTrace {
        root_name: model.root_name.clone(),
        spec_path: spec_path.to_path_buf(),
        cfg_path: cfg_path.map(Path::to_path_buf),
        init_index,
        initial_state,
        events,
        visited_state_hashes,
    })
}

fn transition_weight(
    e: &EnabledTransition,
    confirmed_covered: &BTreeSet<String>,
    walk_actions: &BTreeSet<String>,
    trace_visited: &HashSet<u64>,
    st: &WorkerExplorerState,
) -> f64 {
    let mut w = if !confirmed_covered.contains(&e.action_name) {
        if !walk_actions.contains(&e.action_name) {
            1000.0
        } else {
            40.0
        }
    } else {
        let hits = st
            .global_action_hits
            .get(&e.action_name)
            .copied()
            .unwrap_or(0);
        10.0 / (1.0 + hits as f64)
    };

    if !st.global_visited_states.contains(&e.succ_hash) {
        w *= 6.0;
    }
    if trace_visited.contains(&e.succ_hash) {
        w *= 0.15;
    }
    if !st.global_label_hits.contains_key(&e.action_label) {
        w *= 2.0;
    }
    w
}

enum ChosenBurst {
    Commuting {
        act_indices: Vec<usize>,
        transitions: Vec<TraceTransition>,
        intermediate_hashes: Vec<u64>,
        final_state: StateRef,
        final_json: BTreeMap<String, Value>,
        final_hash: u64,
    },
    Competing {
        act_indices: Vec<usize>,
        transitions: Vec<TraceTransition>,
        candidate_hashes: Vec<u64>,
    },
}

#[derive(Debug, Clone)]
enum BurstOption {
    Commuting(Vec<usize>),   // indices into `enabled`
    Competing(Vec<usize>),   // indices into `enabled`
    Duplicate(usize, usize), // (index into `enabled`, count 2 or 3)
}

#[allow(clippy::too_many_arguments)]
fn choose_concurrent_burst(
    model: &Model,
    ck: &Checker<'_>,
    cur_state: &StateRef,
    cur_json: &BTreeMap<String, Value>,
    nvars: usize,
    respect_constraints: bool,
    enabled: &[EnabledTransition],
    weights: &[f64],
    http_eligible: &[usize],
    same_action_groups: &[String],
    rng: &mut SplitMix64,
) -> Result<Option<ChosenBurst>> {
    let mut options: Vec<BurstOption> = Vec::new();
    let mut opt_weights: Vec<f64> = Vec::new();

    let is_same_group = |idx: usize| -> bool {
        !same_action_groups.is_empty()
            && same_action_groups
                .iter()
                .any(|g| g == &enabled[idx].action_name)
    };

    // Cap pairwise inspection for models with very high branching factors.
    let pair_cap = http_eligible.len().min(12);
    let capped = &http_eligible[..pair_cap];

    for a_pos in 0..capped.len() {
        for b_pos in (a_pos + 1)..capped.len() {
            let i = capped[a_pos];
            let j = capped[b_pos];
            let group_bonus = if is_same_group(i) && is_same_group(j) {
                3.0
            } else {
                1.0
            };
            let base = (weights[i] + weights[j]) * group_bonus;
            if let Some(_joined) = check_commuting_pair(
                model,
                ck,
                nvars,
                respect_constraints,
                &enabled[i],
                &enabled[j],
            )? {
                options.push(BurstOption::Commuting(vec![i, j]));
                opt_weights.push(base * 2.0);
            } else {
                options.push(BurstOption::Competing(vec![i, j]));
                opt_weights.push(base * 1.5);
            }
        }
    }

    // Duplicate same-transition races (catches double-spend / double-refund / missing locks).
    for &i in capped {
        let group_bonus = if is_same_group(i) { 3.0 } else { 1.0 };
        let count = if rng.next_f64() < 0.15 { 3 } else { 2 };
        options.push(BurstOption::Duplicate(i, count));
        opt_weights.push(weights[i] * 1.5 * group_bonus);
    }

    if options.is_empty() {
        return Ok(None);
    }

    let picked = rng.pick_weighted(&opt_weights);
    match &options[picked] {
        BurstOption::Commuting(pair) => {
            let mut chosen_indices = pair.clone();
            // Occasionally extend to a 3-way commuting burst when a 3rd eligible transition commutes.
            if capped.len() >= 3 && rng.next_f64() < 0.25 {
                for &k in capped {
                    if chosen_indices.contains(&k) {
                        continue;
                    }
                    let mut trial = chosen_indices.clone();
                    trial.push(k);
                    let act_indices: Vec<usize> =
                        trial.iter().map(|&idx| enabled[idx].act_idx).collect();
                    if execute_commuting_sequence(
                        model,
                        ck,
                        cur_state,
                        cur_json,
                        nvars,
                        respect_constraints,
                        &act_indices,
                    )?
                    .is_some()
                    {
                        chosen_indices = trial;
                        break;
                    }
                }
            }
            let act_indices: Vec<usize> = chosen_indices
                .iter()
                .map(|&idx| enabled[idx].act_idx)
                .collect();
            if let Some((transitions, intermediate_hashes, final_state, final_json, final_hash)) =
                execute_commuting_sequence(
                    model,
                    ck,
                    cur_state,
                    cur_json,
                    nvars,
                    respect_constraints,
                    &act_indices,
                )?
            {
                Ok(Some(ChosenBurst::Commuting {
                    act_indices,
                    transitions,
                    intermediate_hashes,
                    final_state,
                    final_json,
                    final_hash,
                }))
            } else {
                Ok(None)
            }
        }
        BurstOption::Competing(pair) => {
            let mut chosen_indices = pair.clone();
            if capped.len() >= 3 && rng.next_f64() < 0.2 {
                for &k in capped {
                    if !chosen_indices.contains(&k) {
                        chosen_indices.push(k);
                        break;
                    }
                }
            }
            let mut act_indices = Vec::with_capacity(chosen_indices.len());
            let mut transitions = Vec::with_capacity(chosen_indices.len());
            let mut candidate_hashes = Vec::with_capacity(chosen_indices.len());
            for idx in chosen_indices {
                let e = &enabled[idx];
                let next_json = state_to_json_map(model, &e.succ_state);
                let tr =
                    transition_from_action(&model.actions[e.act_idx], cur_json.clone(), next_json);
                act_indices.push(e.act_idx);
                transitions.push(tr);
                candidate_hashes.push(e.succ_hash);
            }
            Ok(Some(ChosenBurst::Competing {
                act_indices,
                transitions,
                candidate_hashes,
            }))
        }
        BurstOption::Duplicate(idx, count) => {
            let e = &enabled[*idx];
            let next_json = state_to_json_map(model, &e.succ_state);
            let tr = transition_from_action(&model.actions[e.act_idx], cur_json.clone(), next_json);
            let n = (*count).clamp(2, MAX_CONCURRENT_REQUESTS);
            Ok(Some(ChosenBurst::Competing {
                act_indices: vec![e.act_idx; n],
                transitions: vec![tr; n],
                candidate_hashes: vec![e.succ_hash],
            }))
        }
    }
}

fn check_commuting_pair(
    model: &Model,
    ck: &Checker<'_>,
    nvars: usize,
    respect_constraints: bool,
    a: &EnabledTransition,
    b: &EnabledTransition,
) -> Result<Option<(StateRef, u64)>> {
    if a.act_idx == b.act_idx {
        return Ok(None);
    }
    let Some((ab_state, ab_hash)) = find_action_successor(
        model,
        ck,
        &a.succ_state,
        b.act_idx,
        nvars,
        respect_constraints,
    )?
    else {
        return Ok(None);
    };
    let Some((_, ba_hash)) = find_action_successor(
        model,
        ck,
        &b.succ_state,
        a.act_idx,
        nvars,
        respect_constraints,
    )?
    else {
        return Ok(None);
    };
    if ab_hash == ba_hash {
        Ok(Some((ab_state, ab_hash)))
    } else {
        Ok(None)
    }
}

#[allow(clippy::type_complexity)]
fn execute_commuting_sequence(
    model: &Model,
    ck: &Checker<'_>,
    start_state: &StateRef,
    start_json: &BTreeMap<String, Value>,
    nvars: usize,
    respect_constraints: bool,
    act_indices: &[usize],
) -> Result<
    Option<(
        Vec<TraceTransition>,
        Vec<u64>,
        StateRef,
        BTreeMap<String, Value>,
        u64,
    )>,
> {
    if act_indices.len() < 2 {
        return Ok(None);
    }
    // Forward execution.
    let mut cur = start_state.clone();
    let mut cur_json = start_json.clone();
    let mut transitions = Vec::with_capacity(act_indices.len());
    let mut intermediate_hashes = Vec::new();
    let mut last_hash = 0u64;

    for (pos, &act_idx) in act_indices.iter().enumerate() {
        let Some((next_state, next_hash)) =
            find_action_successor(model, ck, &cur, act_idx, nvars, respect_constraints)?
        else {
            return Ok(None);
        };
        let next_json = state_to_json_map(model, &next_state);
        transitions.push(transition_from_action(
            &model.actions[act_idx],
            cur_json,
            next_json.clone(),
        ));
        if pos + 1 < act_indices.len() {
            intermediate_hashes.push(next_hash);
        } else {
            last_hash = next_hash;
        }
        cur = next_state;
        cur_json = next_json;
    }

    // Reverse execution must also succeed and land on the exact same state hash.
    let mut rev_cur = start_state.clone();
    let mut rev_last_hash = 0u64;
    for &act_idx in act_indices.iter().rev() {
        let Some((next_state, next_hash)) =
            find_action_successor(model, ck, &rev_cur, act_idx, nvars, respect_constraints)?
        else {
            return Ok(None);
        };
        rev_cur = next_state;
        rev_last_hash = next_hash;
    }

    if rev_last_hash != last_hash {
        return Ok(None);
    }

    Ok(Some((
        transitions,
        intermediate_hashes,
        cur,
        cur_json,
        last_hash,
    )))
}

#[allow(clippy::too_many_arguments)]
fn reground_plan(
    model: &Model,
    ck: &Checker<'_>,
    spec_path: &Path,
    cfg_path: Option<&Path>,
    init_states: &[(StateRef, u64)],
    respect_constraints: bool,
    init_index: usize,
    plan: &[EventPlan],
) -> Result<Option<CandidateTrace>> {
    if plan.is_empty() || init_index >= init_states.len() {
        return Ok(None);
    }
    let nvars = model.vars.len();
    let (mut cur_state, init_hash) = init_states[init_index].clone();
    let initial_state = state_to_json_map(model, &cur_state);
    let mut cur_json = initial_state.clone();
    let mut visited_state_hashes = vec![init_hash];
    let mut events = Vec::with_capacity(plan.len());

    for (pos, step_plan) in plan.iter().enumerate() {
        match step_plan {
            EventPlan::Sequential { act_idx } => {
                let Some((next_state, next_hash)) = find_action_successor(
                    model,
                    ck,
                    &cur_state,
                    *act_idx,
                    nvars,
                    respect_constraints,
                )?
                else {
                    return Ok(None);
                };
                let next_json = state_to_json_map(model, &next_state);
                let tr =
                    transition_from_action(&model.actions[*act_idx], cur_json, next_json.clone());
                visited_state_hashes.push(next_hash);
                events.push(CandidateEvent::Sequential {
                    act_idx: *act_idx,
                    transition: tr,
                });
                cur_state = next_state;
                cur_json = next_json;
            }
            EventPlan::ConcurrentBurst { act_indices, .. } => {
                if act_indices.len() < 2 {
                    return Ok(None);
                }
                let unique_set: HashSet<usize> = act_indices.iter().copied().collect();
                let all_distinct = unique_set.len() == act_indices.len();

                if all_distinct
                    && let Some((
                        transitions,
                        intermediate_hashes,
                        final_state,
                        final_json,
                        final_hash,
                    )) = execute_commuting_sequence(
                        model,
                        ck,
                        &cur_state,
                        &cur_json,
                        nvars,
                        respect_constraints,
                        act_indices,
                    )?
                {
                    visited_state_hashes.extend(intermediate_hashes);
                    visited_state_hashes.push(final_hash);
                    events.push(CandidateEvent::ConcurrentBurst {
                        act_indices: act_indices.clone(),
                        transitions,
                        commuting: true,
                    });
                    cur_state = final_state;
                    cur_json = final_json;
                } else {
                    // Non-commuting burst must be the final event because winner is nondeterministic.
                    if pos + 1 != plan.len() {
                        return Ok(None);
                    }
                    let mut transitions = Vec::with_capacity(act_indices.len());
                    for &act_idx in act_indices {
                        let Some((next_state, next_hash)) = find_action_successor(
                            model,
                            ck,
                            &cur_state,
                            act_idx,
                            nvars,
                            respect_constraints,
                        )?
                        else {
                            return Ok(None);
                        };
                        let next_json = state_to_json_map(model, &next_state);
                        transitions.push(transition_from_action(
                            &model.actions[act_idx],
                            cur_json.clone(),
                            next_json,
                        ));
                        visited_state_hashes.push(next_hash);
                    }
                    events.push(CandidateEvent::ConcurrentBurst {
                        act_indices: act_indices.clone(),
                        transitions,
                        commuting: false,
                    });
                }
            }
        }
    }

    Ok(Some(CandidateTrace {
        root_name: model.root_name.clone(),
        spec_path: spec_path.to_path_buf(),
        cfg_path: cfg_path.map(Path::to_path_buf),
        init_index,
        initial_state,
        events,
        visited_state_hashes,
    }))
}

fn enumerate_mapped_enabled(
    model: &Model,
    ck: &Checker<'_>,
    cur_state: &StateRef,
    nvars: usize,
    respect_constraints: bool,
    mapped_actions: &BTreeSet<String>,
) -> Result<Vec<EnabledTransition>> {
    let mut succs = Vec::new();
    let mut acts = Vec::new();
    ck.successors(cur_state, &mut succs, &mut acts)
        .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

    let mut out = Vec::new();
    for (succ_state, &act_raw) in succs.into_iter().zip(acts.iter()) {
        let act_idx = act_raw as usize;
        let act = &model.actions[act_idx];
        if !mapped_actions.contains(&act.name) {
            continue;
        }
        if respect_constraints
            && !state_passes_constraints(ck, model, Some(cur_state), &succ_state)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
        {
            continue;
        }
        let succ_hash =
            hash_state(&succ_state, nvars).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
        let action_label = if act.params.is_empty() {
            act.name.clone()
        } else {
            format!("{}{}", act.name, act.params)
        };
        out.push(EnabledTransition {
            act_idx,
            action_name: act.name.clone(),
            action_label,
            succ_state,
            succ_hash,
        });
    }
    out.sort_by_key(|e| (e.act_idx, e.succ_hash));
    Ok(out)
}

fn find_action_successor(
    model: &Model,
    ck: &Checker<'_>,
    cur_state: &StateRef,
    target_act_idx: usize,
    nvars: usize,
    respect_constraints: bool,
) -> Result<Option<(StateRef, u64)>> {
    let mut succs = Vec::new();
    let mut acts = Vec::new();
    ck.successors(cur_state, &mut succs, &mut acts)
        .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;

    for (succ_state, &act_raw) in succs.into_iter().zip(acts.iter()) {
        if act_raw as usize != target_act_idx {
            continue;
        }
        if respect_constraints
            && !state_passes_constraints(ck, model, Some(cur_state), &succ_state)
                .map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?
        {
            continue;
        }
        let succ_hash =
            hash_state(&succ_state, nvars).map_err(|e| anyhow!("{}", ck.describe_err(&e, true)))?;
        return Ok(Some((succ_state, succ_hash)));
    }
    Ok(None)
}

fn detect_http_groupable_actions(action_map: &ActionMap) -> BTreeSet<String> {
    action_map
        .actions
        .iter()
        .filter(|(_, tpl)| template_is_http_concurrent_eligible(tpl))
        .map(|(name, _)| name.clone())
        .collect()
}

fn template_is_http_concurrent_eligible(tpl: &ActionTemplate) -> bool {
    if tpl.steps.len() != 1 {
        return false;
    }
    let Some(map) = tpl.steps[0].as_mapping() else {
        return false;
    };
    let is_http = map
        .get(serde_yaml::Value::String("type".to_string()))
        .and_then(serde_yaml::Value::as_str)
        == Some("http");
    if !is_http {
        return false;
    }
    let has_save = map
        .get(serde_yaml::Value::String("save".to_string()))
        .and_then(serde_yaml::Value::as_mapping)
        .is_some_and(|m| !m.is_empty());
    if has_save {
        return false;
    }
    if let Some(expect) = map
        .get(serde_yaml::Value::String("expect".to_string()))
        .and_then(serde_yaml::Value::as_mapping)
    {
        let has_headers = expect
            .get(serde_yaml::Value::String("headers".to_string()))
            .and_then(serde_yaml::Value::as_mapping)
            .is_some_and(|m| !m.is_empty());
        let has_raw = expect
            .get(serde_yaml::Value::String("raw".to_string()))
            .is_some_and(|v| !v.is_null());
        if has_headers || has_raw {
            return false;
        }
    }
    true
}

// -----------------------------------------------------------------------------
// CandidateTrace -> Validated ReproductionSpec Compiler
// -----------------------------------------------------------------------------

pub(crate) struct CompiledCandidate {
    pub(crate) spec: ReproductionSpec,
    pub(crate) yaml: String,
}

pub(crate) fn compile_candidate_trace(
    trace: &CandidateTrace,
    action_map: &ActionMap,
    spec_id: &str,
    title: &str,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
) -> Result<CompiledCandidate> {
    let mut steps: Vec<Step> = Vec::new();
    let mut step_counter = 0usize;
    let mut max_burst_len = 1usize;

    let fallback_initial_obs = action_map
        .formal
        .as_ref()
        .and_then(|f| f.initial.as_ref())
        .map(|obs| interpolate_initial_observe(obs, &trace.initial_state))
        .transpose()?;
    let fallback_concurrent_obs = fallback_initial_obs.clone().or_else(|| {
        action_map
            .formal
            .as_ref()
            .and_then(|f| f.observe_defaults.as_ref())
            .filter(|d| !d.state.is_empty())
            .map(|_| ObserveSpec::default())
    });

    for event in &trace.events {
        match event {
            CandidateEvent::Sequential { transition, .. } => {
                step_counter += 1;
                let tpl = action_map.actions.get(&transition.action).ok_or_else(|| {
                    anyhow!(
                        "action '{}' missing from action_map.actions",
                        transition.action
                    )
                })?;
                let expanded = expand_transition_steps(step_counter, transition, tpl)?;
                steps.extend(expanded);
            }
            CandidateEvent::ConcurrentBurst {
                transitions,
                commuting,
                ..
            } => {
                let burst_start = step_counter + 1;
                let mut http_steps: Vec<HttpStep> = Vec::with_capacity(transitions.len());
                for tr in transitions {
                    step_counter += 1;
                    let tpl = action_map.actions.get(&tr.action).ok_or_else(|| {
                        anyhow!("action '{}' missing from action_map.actions", tr.action)
                    })?;
                    let expanded = expand_transition_steps(step_counter, tr, tpl)?;
                    if expanded.len() == 1
                        && let Step::Http(h) = expanded.into_iter().next().unwrap()
                    {
                        http_steps.push(h);
                    } else {
                        bail!(
                            "concurrent burst action '{}' did not expand to a single HTTP step",
                            tr.action
                        );
                    }
                }
                max_burst_len = max_burst_len.max(http_steps.len());
                let concurrent_step = build_concurrent_step(
                    burst_start,
                    step_counter,
                    transitions,
                    &http_steps,
                    *commuting,
                    fallback_concurrent_obs.as_ref(),
                );
                steps.push(Step::HttpConcurrent(concurrent_step));
            }
        }
    }

    if steps.is_empty() {
        bail!("explored trace produced 0 concrete steps");
    }

    let mut formal =
        build_explore_formal_spec(action_map, trace, out_hint, search_roots, max_burst_len)?;
    if let Some(init_obs) = fallback_initial_obs {
        formal.initial = Some(init_obs);
    }

    let source = action_map
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let model_name = trace
                .spec_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&trace.root_name);
            format!("{model_name} / explore")
        });

    let mut spec = ReproductionSpec {
        id: spec_id.to_string(),
        title: title.to_string(),
        source,
        tags: vec!["explore".to_string()],
        requires: action_map.requires.clone(),
        formal: Some(formal),
        steps,
    };
    compact_spec_observations(&mut spec);

    let yaml = render_and_validate_spec(&spec)?;
    let validated = ReproductionSpec::parse_str(&yaml)
        .context("internal error: compiled explore YAML failed ReproductionSpec::parse_str")?;

    Ok(CompiledCandidate {
        spec: validated,
        yaml,
    })
}

fn build_concurrent_step(
    burst_start: usize,
    burst_end: usize,
    transitions: &[TraceTransition],
    http_steps: &[HttpStep],
    commuting: bool,
    fallback_initial_obs: Option<&ObserveSpec>,
) -> HttpConcurrentStep {
    let distinct_actions: Vec<String> = transitions
        .iter()
        .map(|t| slugify(&t.action))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let label = distinct_actions.join("-");
    let name = format!("concurrent-{label}-{burst_start}-to-{burst_end}");

    let role = if http_steps.iter().any(|h| h.role == Role::Proof) {
        Role::Proof
    } else {
        Role::Setup
    };

    let requests = http_steps.iter().map(HttpStep::as_request).collect();

    let mut all_statuses: BTreeSet<u16> = BTreeSet::new();
    let mut all_single = true;
    let mut counts: BTreeMap<u16, usize> = BTreeMap::new();
    for h in http_steps {
        match &h.expect.status {
            StatusExpect::Single(code) => {
                all_statuses.insert(*code);
                *counts.entry(*code).or_insert(0) += 1;
            }
            StatusExpect::OneOf(list) => {
                all_single = false;
                for &code in &list.one_of {
                    all_statuses.insert(code);
                }
            }
        }
    }

    let (status, counts) = if commuting {
        let status = if all_statuses.len() == 1 {
            StatusExpect::Single(*all_statuses.iter().next().expect("non-empty statuses"))
        } else {
            StatusExpect::OneOf(StatusOneOf {
                one_of: all_statuses.into_iter().collect(),
            })
        };
        if !all_single {
            counts.clear();
        }
        (status, counts)
    } else {
        // Competing burst: winners return template status(es), losers return 4xx conflict/rejection.
        for &code in COMPETING_BURST_CLIENT_STATUSES {
            all_statuses.insert(code);
        }
        let status = StatusExpect::OneOf(StatusOneOf {
            one_of: all_statuses.into_iter().collect(),
        });
        (status, BTreeMap::new())
    };

    // Merge post-burst observations and clear action/params so `everystate::conform`
    // accepts any valid linearization order or legitimate race winner.
    let mut observe = merge_observations(http_steps.iter().filter_map(|h| h.observe.as_ref()))
        .or_else(|| fallback_initial_obs.cloned());
    if let Some(obs) = &mut observe {
        obs.action = None;
        obs.params = None;
    }

    HttpConcurrentStep {
        name,
        role,
        requests,
        expect: HttpConcurrentExpect {
            status,
            counts,
            // Intermediate response snapshots depend on thread scheduling order;
            // settled post-burst state is verified via `observe:` + `formal:`.
            body: Vec::new(),
            responses: Vec::new(),
        },
        observe,
    }
}

fn build_explore_formal_spec(
    action_map: &ActionMap,
    trace: &CandidateTrace,
    out_hint: Option<&Path>,
    search_roots: &[PathBuf],
    max_burst_len: usize,
) -> Result<FormalSpec> {
    let tpl = action_map.formal.clone().unwrap_or_default();

    let spec = format_output_formal_path(&trace.spec_path, out_hint, search_roots);
    let cfg = trace
        .cfg_path
        .as_deref()
        .map(|p| format_output_formal_path(p, out_hint, search_roots));

    // Ensure `formal.hidden` can linearize every concurrent burst (size k needs >= k - 1 hidden steps).
    let needed_hidden = max_burst_len.saturating_sub(1) as u32;
    let hidden = if needed_hidden > 0 {
        let base = tpl.hidden.unwrap_or(0);
        Some(base.max(needed_hidden).min(MAX_FORMAL_HIDDEN))
    } else {
        tpl.hidden
    };

    Ok(FormalSpec {
        spec,
        cfg,
        specification: tpl.specification,
        init: tpl.init,
        next: tpl.next,
        constants: tpl.constants,
        invariants: tpl.invariants,
        hidden,
        stutter: tpl.stutter,
        limit: tpl.limit,
        constraints: tpl.constraints,
        // Explore always enforces strict formal conformance!
        mode: FormalMode::Strict,
        probes: tpl.probes,
        observe_defaults: tpl.observe_defaults,
        initial: tpl.initial,
    })
}

// -----------------------------------------------------------------------------
// Live Execution Session & Automatic Shrinking
// -----------------------------------------------------------------------------

/// RAII session state holding optional `scope: suite` containers and Level 2
/// slot reservation across exploration iterations and shrinking runs.
///
/// Field declaration order guarantees `suite_containers` drops (removing Docker
/// containers) BEFORE `reservation` drops (releasing the slot lock).
struct ExploreSession {
    suite_containers: Option<RunningContainers>,
    reservation: Option<Arc<SlotReservation>>,
    startup_err: Option<String>,
}

impl ExploreSession {
    fn start(workbench: &Workbench, sha_ref: Option<&str>) -> Self {
        let use_suite_containers = containers::has_suite_scoped_containers(&workbench.config);
        let is_level2 = workbench.config.is_level2() || sha_ref.is_some();

        let mut reservation: Option<Arc<SlotReservation>> = None;
        let mut suite_containers: Option<RunningContainers> = None;
        let mut startup_err: Option<String> = None;

        if is_level2 {
            let sha = sha_ref.unwrap_or("");
            match workbench.reserve_slots(&[sha]) {
                Ok(mut reserved) => {
                    if let Some(res) = reserved.pop() {
                        if use_suite_containers {
                            match RunningContainers::start_suite_containers(
                                &workbench.config,
                                &res.context,
                            ) {
                                Ok(running) => {
                                    suite_containers = Some(running);
                                    reservation = Some(res);
                                }
                                Err(err) => {
                                    startup_err =
                                        Some(format!("suite containers startup: {err:#}"));
                                }
                            }
                        } else {
                            reservation = Some(res);
                        }
                    } else {
                        startup_err =
                            Some("failed to reserve slot for explore session".to_string());
                    }
                }
                Err(err) => {
                    startup_err = Some(format!("slot reservation failed: {err:#}"));
                }
            }
        } else if use_suite_containers {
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
                    suite_containers = Some(running);
                }
                Err(err) => {
                    startup_err = Some(format!("suite containers startup: {err:#}"));
                }
            }
        }

        Self {
            suite_containers,
            reservation,
            startup_err,
        }
    }
}

struct ShrinkOutcome {
    trace: CandidateTrace,
    result: RunResult,
    failure_kind: FailureKind,
}

#[allow(clippy::too_many_arguments)]
fn shrink_failing_trace(
    workbench: &Workbench,
    session: &ExploreSession,
    driver: &ModelDriver,
    action_map: &ActionMap,
    sha_ref: Option<&str>,
    out_dir: &Path,
    search_roots: &[PathBuf],
    initial_trace: CandidateTrace,
    initial_result: RunResult,
    target_kind: FailureKind,
    shrink_budget: usize,
    bug_idx: usize,
) -> Result<ShrinkOutcome> {
    let mut best_trace = initial_trace;
    let mut best_result = initial_result;
    let mut best_kind = target_kind.clone();
    let mut remaining = shrink_budget;
    let mut trial_seq = 0usize;
    let mut tested_plans: HashSet<Vec<EventPlan>> = HashSet::new();
    tested_plans.insert(best_trace.event_plans());

    // Helper closure to test a candidate plan via model re-grounding + live execution.
    let mut try_plan = |init_index: usize,
                        plan: Vec<EventPlan>,
                        remaining: &mut usize|
     -> Result<Option<(CandidateTrace, RunResult, FailureKind)>> {
        if *remaining == 0 || plan.is_empty() || !tested_plans.insert(plan.clone()) {
            return Ok(None);
        }
        let Some(regrounded) = driver.reground_trace(init_index, plan)? else {
            // Invalid in the TLA+ model: skip without consuming shrink budget!
            return Ok(None);
        };
        if regrounded.events.is_empty() {
            return Ok(None);
        }
        trial_seq += 1;
        let trial_id = format!(
            "{}-shrink-{bug_idx}-{trial_seq}",
            slugify(&action_map.id_prefix)
        );
        let compiled = compile_candidate_trace(
            &regrounded,
            action_map,
            &trial_id,
            &format!("Explore shrink trial {bug_idx}.{trial_seq}"),
            Some(out_dir),
            search_roots,
        )?;
        *remaining -= 1;

        let run_dir = create_unique_dir(
            &workbench.evidence_root(),
            &format!("explore-shrink-{}-{bug_idx}-{trial_seq}", utc_timestamp()),
        )?;
        let res = match execute_candidate(
            workbench,
            session,
            &compiled.spec,
            sha_ref,
            &run_dir,
            out_dir,
        ) {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };
        if let Some(kind) = FailureKind::classify(&res)
            && target_kind.matches_for_shrink(&kind)
        {
            return Ok(Some((regrounded, res, kind)));
        }
        Ok(None)
    };

    // Phase 1: Prefix binary search (tail shortening) — finds short failing prefixes in O(log n).
    if best_trace.events.len() > 1 && remaining > 0 {
        let mut lo = 1usize;
        let mut hi = best_trace.events.len();
        while lo < hi && remaining > 0 {
            let mid = lo + (hi - lo) / 2;
            let prefix_plan = best_trace.event_plans()[..mid].to_vec();
            if let Some((t, r, k)) = try_plan(best_trace.init_index, prefix_plan, &mut remaining)? {
                best_trace = t;
                best_result = r;
                best_kind = k;
                hi = mid;
            } else {
                lo = mid + 1;
            }
        }
    }

    // Fixed-point loop combining Phase 2 (chunk & single-step deletion) and
    // Phase 3 (concurrent burst reduction), since reducing a commuting burst
    // like `[Approve(t1), Approve(t2)] -> Approve(t1)` can unlock deletion of
    // earlier setup steps like `OpenAndDebit(t2)`.
    while remaining > 0 {
        let mut outer_progress = false;

        // Phase 2: Chunk & single-step deletion (preserving model validity via re-grounding).
        while remaining > 0 && best_trace.events.len() > 1 {
            let mut made_progress = false;

            // Try removing first half / second half when trace has >= 4 events.
            if best_trace.events.len() >= 4 {
                let plans = best_trace.event_plans();
                let mid = plans.len() / 2;
                for chunk_plan in [plans[mid..].to_vec(), plans[..mid].to_vec()] {
                    if remaining == 0 {
                        break;
                    }
                    if let Some((t, r, k)) =
                        try_plan(best_trace.init_index, chunk_plan, &mut remaining)?
                    {
                        best_trace = t;
                        best_result = r;
                        best_kind = k;
                        made_progress = true;
                        outer_progress = true;
                        break;
                    }
                }
                if made_progress {
                    continue;
                }
            }

            // Try removing each individual event.
            let len = best_trace.events.len();
            let plans = best_trace.event_plans();
            for remove_idx in 0..len {
                if remaining == 0 {
                    break;
                }
                let mut candidate_plan = Vec::with_capacity(len - 1);
                for (i, ev) in plans.iter().enumerate() {
                    if i != remove_idx {
                        candidate_plan.push(ev.clone());
                    }
                }
                if let Some((t, r, k)) =
                    try_plan(best_trace.init_index, candidate_plan, &mut remaining)?
                {
                    best_trace = t;
                    best_result = r;
                    best_kind = k;
                    made_progress = true;
                    outer_progress = true;
                    break;
                }
            }

            if !made_progress {
                break;
            }
        }

        // Phase 3: Shrink concurrent burst sizes (size >= 3 -> size - 1, then size 2 -> sequential).
        while remaining > 0 {
            let mut made_progress = false;
            let plans = best_trace.event_plans();

            for (ev_idx, ev_plan) in plans.iter().enumerate() {
                if remaining == 0 {
                    break;
                }
                let EventPlan::ConcurrentBurst {
                    act_indices,
                    commuting,
                } = ev_plan
                else {
                    continue;
                };

                if act_indices.len() >= 3 {
                    // Sub-phase 3a: drop one request from a burst of size >= 3.
                    for drop_pos in 0..act_indices.len() {
                        if remaining == 0 {
                            break;
                        }
                        let mut smaller = act_indices.clone();
                        smaller.remove(drop_pos);
                        let mut candidate_plan = plans.clone();
                        candidate_plan[ev_idx] = EventPlan::ConcurrentBurst {
                            act_indices: smaller,
                            commuting: *commuting,
                        };
                        if let Some((t, r, k)) =
                            try_plan(best_trace.init_index, candidate_plan, &mut remaining)?
                        {
                            best_trace = t;
                            best_result = r;
                            best_kind = k;
                            made_progress = true;
                            outer_progress = true;
                            break;
                        }
                    }
                } else if act_indices.len() == 2 {
                    // Sub-phase 3b: try replacing a 2-way burst with a single sequential step.
                    // Genuine race bugs will pass sequentially and keep the minimal 2-way pair!
                    let mut tried_acts: BTreeSet<usize> = BTreeSet::new();
                    for &single_act in act_indices {
                        if !tried_acts.insert(single_act) || remaining == 0 {
                            continue;
                        }
                        let mut candidate_plan = plans.clone();
                        candidate_plan[ev_idx] = EventPlan::Sequential {
                            act_idx: single_act,
                        };
                        if let Some((t, r, k)) =
                            try_plan(best_trace.init_index, candidate_plan, &mut remaining)?
                        {
                            best_trace = t;
                            best_result = r;
                            best_kind = k;
                            made_progress = true;
                            outer_progress = true;
                            break;
                        }
                    }
                }

                if made_progress {
                    break;
                }
            }

            if !made_progress {
                break;
            }
        }

        if !outer_progress {
            break;
        }
    }

    Ok(ShrinkOutcome {
        trace: best_trace,
        result: best_result,
        failure_kind: best_kind,
    })
}

fn execute_candidate(
    workbench: &Workbench,
    session: &ExploreSession,
    spec: &ReproductionSpec,
    sha_ref: Option<&str>,
    evidence_dir: &Path,
    spec_dir: &Path,
) -> Result<RunResult> {
    workbench.run_once(
        spec,
        RunOnceOptions {
            sha: sha_ref,
            reservation: session.reservation.as_deref(),
            reused_containers: session.suite_containers.as_ref(),
            out_dir: Some(evidence_dir),
            spec_dir: Some(spec_dir),
            skip_formal: false,
            generate_replay: false,
            ..RunOnceOptions::default()
        },
    )
}

// -----------------------------------------------------------------------------
// Public Entrypoint (`run_explore`)
// -----------------------------------------------------------------------------

/// Validates inputs, compiles the TLA+ model, runs model-guided exploration
/// against the live API, automatically shrinks discovered bugs, and writes
/// `repro-<n>.yaml`, `repro-<n>-replay.{html,md}`, `explore.json`, and `explore.md`.
pub fn run_explore(workbench: &Workbench, opts: ExploreOptions<'_>) -> Result<ExploreReport> {
    validate_explore_options(workbench, &opts)?;

    let action_map = ActionMap::load(opts.map)?;
    validate_action_map_against_config(&action_map, workbench)?;

    let probe_formal = build_probe_formal_spec(opts.spec, opts.cfg, &action_map)?;
    let model_search_roots = build_search_roots(workbench, opts.spec, opts.map);
    let output_search_roots = build_output_search_roots(workbench);

    // Pre-validate and compile the TLA+ model (returns Err -> exit 3 on any invalid TLA+/cfg).
    let driver = ModelDriver::spawn(
        probe_formal,
        workbench.config.formal.clone(),
        model_search_roots,
        &action_map,
        opts.seed,
    )?;

    let resolved_sha: Option<String> = match opts.sha {
        Some(sha_ref) => Some(workbench.resolve_sha(sha_ref)?),
        None if workbench.repo.is_some() => Some(workbench.resolve_sha("HEAD")?),
        None => None,
    };
    let sha_ref = resolved_sha.as_deref();

    let out_dir = match opts.out_dir {
        Some(custom) => {
            std::fs::create_dir_all(custom).with_context(|| {
                format!(
                    "failed to create explore output directory '{}'",
                    custom.display()
                )
            })?;
            custom.to_path_buf()
        }
        None => {
            let suffix = resolved_sha.as_deref().map(short_sha).unwrap_or("local");
            create_unique_dir(
                &workbench.workdir.join("explore"),
                &format!("{}-{suffix}-seed{}", utc_timestamp(), opts.seed),
            )?
        }
    };

    let started = Instant::now();
    let session = ExploreSession::start(workbench, sha_ref);

    let declared_actions = driver.info.declared_actions.clone();
    let total_actions = declared_actions.len();
    let spec_display = display_path(&driver.info.spec_path);

    if session.startup_err.is_some() {
        let report = build_explore_report(
            spec_display,
            opts.seed,
            0,
            0,
            &declared_actions,
            &BTreeSet::new(),
            0,
            1,
            started.elapsed(),
            Vec::new(),
            out_dir.clone(),
        );
        write_explore_outputs(&out_dir, &report)?;
        return Ok(report);
    }

    let mut confirmed_covered: BTreeSet<String> = BTreeSet::new();
    let mut confirmed_unique_states: HashSet<u64> = HashSet::new();
    let mut seen_fingerprints: BTreeSet<BugFingerprint> = BTreeSet::new();
    let mut shrunk_repros: Vec<ShrunkRepro> = Vec::new();
    let mut executed_iterations = 0usize;
    let mut passed_runs = 0usize;
    let mut inconclusive_runs = 0usize;

    for iter_idx in 1..=opts.iterations {
        let trace = driver.generate_trace(opts.max_depth, opts.concurrency, &confirmed_covered)?;
        if trace.events.is_empty() {
            inconclusive_runs += 1;
            executed_iterations += 1;
            continue;
        }

        let iter_id = format!("{}-iter-{iter_idx}", slugify(&action_map.id_prefix));
        let compiled = compile_candidate_trace(
            &trace,
            &action_map,
            &iter_id,
            &format!("Explore iteration {iter_idx} ({})", trace.root_name),
            Some(&out_dir),
            &output_search_roots,
        )?;
        compiled.spec.validate_against_config(&workbench.config)?;

        let run_dir = create_unique_dir(
            &workbench.evidence_root(),
            &format!("explore-iter-{}-{iter_idx}", utc_timestamp()),
        )?;

        executed_iterations += 1;

        let result = match execute_candidate(
            workbench,
            &session,
            &compiled.spec,
            sha_ref,
            &run_dir,
            &out_dir,
        ) {
            Ok(r) => r,
            Err(_) => {
                inconclusive_runs += 1;
                continue;
            }
        };

        // Update coverage & unique states from executed runs.
        match result.outcome {
            Outcome::Pass => {
                passed_runs += 1;
                confirmed_unique_states.extend(&trace.visited_state_hashes);
                record_action_coverage(&result, &trace, &declared_actions, &mut confirmed_covered);
            }
            Outcome::Inconclusive => {
                inconclusive_runs += 1;
            }
            Outcome::Fail => {
                confirmed_unique_states.extend(&trace.visited_state_hashes);
                record_action_coverage(&result, &trace, &declared_actions, &mut confirmed_covered);

                let Some(initial_kind) = FailureKind::classify(&result) else {
                    continue;
                };
                let original_steps = compiled.spec.steps.len();
                let next_bug_idx = shrunk_repros.len() + 1;

                let shrunk = shrink_failing_trace(
                    workbench,
                    &session,
                    &driver,
                    &action_map,
                    sha_ref,
                    &out_dir,
                    &output_search_roots,
                    trace,
                    result,
                    initial_kind,
                    opts.shrink_budget,
                    next_bug_idx,
                )?;

                let fingerprint = BugFingerprint::from_bug(&shrunk.failure_kind, &shrunk.trace);
                if !seen_fingerprints.insert(fingerprint) {
                    continue;
                }

                let bug_id = format!("bug-{next_bug_idx}");
                let final_spec_id = format!("{}-{bug_id}", slugify(&action_map.id_prefix));
                let final_title =
                    build_bug_title(&shrunk.trace.root_name, &shrunk.failure_kind, next_bug_idx);
                let final_compiled = compile_candidate_trace(
                    &shrunk.trace,
                    &action_map,
                    &final_spec_id,
                    &final_title,
                    Some(&out_dir),
                    &output_search_roots,
                )?;

                let yaml_filename = format!("repro-{next_bug_idx}.yaml");
                let yaml_dest = out_dir.join(&yaml_filename);
                ensure_destination_not_symlink(&yaml_dest)?;
                write_atomic(&yaml_dest, &final_compiled.yaml)?;

                // Generate dual-track replay for the final shrunk bug evidence and copy it to `<out>`.
                let mut final_result = shrunk.result;
                attach_run_replay(&final_compiled.spec, &mut final_result, sha_ref);
                let replay_filename = copy_bug_replay(&out_dir, &final_result, next_bug_idx);

                let formal_status = final_result
                    .formal_report
                    .as_ref()
                    .map(|r| formal_status_label(r.status).to_string());
                let invariant_name = shrunk.failure_kind.invariant_name();
                let summary = build_bug_summary(&final_result);

                shrunk_repros.push(ShrunkRepro {
                    id: bug_id,
                    original_steps,
                    shrunk_steps: final_compiled.spec.steps.len(),
                    kind: shrunk.failure_kind.kind_str().to_string(),
                    summary,
                    yaml_path: yaml_filename,
                    replay_path: replay_filename,
                    formal_status,
                    invariant_name,
                });

                if shrunk_repros.len() >= opts.max_bugs {
                    break;
                }
            }
        }
    }

    let report = build_explore_report(
        spec_display,
        opts.seed,
        executed_iterations,
        confirmed_unique_states.len(),
        &declared_actions,
        &confirmed_covered,
        passed_runs,
        inconclusive_runs,
        started.elapsed(),
        shrunk_repros,
        out_dir.clone(),
    );

    debug_assert_eq!(report.total_actions, total_actions);
    write_explore_outputs(&out_dir, &report)?;
    Ok(report)
}

fn validate_explore_options(workbench: &Workbench, opts: &ExploreOptions<'_>) -> Result<()> {
    if opts.iterations == 0 {
        bail!("--iterations must be at least 1");
    }
    if opts.max_depth == 0 {
        bail!("--max-depth must be at least 1");
    }
    if !opts.concurrency.is_finite() || !(0.0..=1.0).contains(&opts.concurrency) {
        bail!(
            "--concurrency must be a finite number in 0.0..=1.0, got {}",
            opts.concurrency
        );
    }
    if opts.max_bugs == 0 {
        bail!("--max-bugs must be at least 1");
    }
    if let Some(sha_ref) = opts.sha
        && workbench.repo.is_none()
    {
        bail!(
            "'anabasis explore --sha {sha_ref}' requires Level 2 configuration with 'repo' (or --repo)"
        );
    }
    if let Some(out) = opts.out_dir
        && out.exists()
        && !out.is_dir()
    {
        bail!("--out '{}' exists and is not a directory", out.display());
    }
    Ok(())
}

fn validate_action_map_against_config(action_map: &ActionMap, workbench: &Workbench) -> Result<()> {
    for svc in &action_map.requires.services {
        if !workbench.config.services.contains_key(svc) {
            bail!(
                "action map requires service '{svc}', which is not declared in anabasis.yaml services"
            );
        }
    }
    Ok(())
}

fn build_output_search_roots(workbench: &Workbench) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(repo) = &workbench.repo
        && repo.is_dir()
    {
        roots.push(repo.clone());
    }
    if !roots.iter().any(|r| r == &workbench.config_dir) {
        roots.push(workbench.config_dir.clone());
    }
    roots
}

fn build_search_roots(workbench: &Workbench, spec_path: &Path, map_path: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !roots.iter().any(|existing| existing == &p) {
            roots.push(p);
        }
    };
    if let Some(repo) = &workbench.repo
        && repo.is_dir()
    {
        push_unique(repo.clone());
    }
    push_unique(workbench.config_dir.clone());
    if let Some(parent) = spec_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_unique(parent.to_path_buf());
    }
    if let Some(map_dir) = map_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        push_unique(map_dir.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        push_unique(cwd);
    }
    roots
}

fn record_action_coverage(
    result: &RunResult,
    trace: &CandidateTrace,
    declared_actions: &[String],
    covered: &mut BTreeSet<String>,
) {
    if let Some(report) = &result.formal_report
        && report.observations > 0
    {
        for action in &report.covered_actions {
            if declared_actions.iter().any(|d| d == action) {
                covered.insert(action.clone());
            }
        }
        return;
    }

    // Fallback for action maps without `observe:` projections: only count actions on Pass.
    if result.outcome == Outcome::Pass {
        for action in trace.executed_action_names() {
            if declared_actions.iter().any(|d| d == &action) {
                covered.insert(action);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_explore_report(
    spec: String,
    seed: u64,
    iterations: usize,
    unique_states: usize,
    declared_actions: &[String],
    covered_set: &BTreeSet<String>,
    passed_runs: usize,
    inconclusive_runs: usize,
    duration: Duration,
    shrunk_repros: Vec<ShrunkRepro>,
    out_dir: PathBuf,
) -> ExploreReport {
    let covered_actions: Vec<String> = declared_actions
        .iter()
        .filter(|a| covered_set.contains(*a))
        .cloned()
        .collect();
    let uncovered_actions: Vec<String> = declared_actions
        .iter()
        .filter(|a| !covered_set.contains(*a))
        .cloned()
        .collect();
    let total_actions = declared_actions.len();
    let coverage_pct = if total_actions == 0 {
        100.0
    } else {
        (((covered_actions.len() as f64) * 100.0 / (total_actions as f64)) * 10.0).round() / 10.0
    };

    ExploreReport {
        spec,
        seed,
        iterations,
        unique_states,
        total_actions,
        covered_actions,
        uncovered_actions,
        coverage_pct,
        bugs_found: shrunk_repros.len(),
        inconclusive_runs,
        duration_ms: u64::try_from(duration.as_millis()).unwrap_or(u64::MAX),
        shrunk_repros,
        passed_runs,
        out_dir,
    }
    .redacted()
}

fn build_bug_title(root_name: &str, kind: &FailureKind, bug_idx: usize) -> String {
    match kind {
        FailureKind::FormalInvariant(Some(inv)) => {
            format!("Explore bug #{bug_idx}: invariant {inv} violated ({root_name})")
        }
        FailureKind::FormalInvariant(None) => {
            format!("Explore bug #{bug_idx}: formal invariant violated ({root_name})")
        }
        FailureKind::FormalMismatch => {
            format!("Explore bug #{bug_idx}: TLA+ conformance mismatch ({root_name})")
        }
        FailureKind::ConcreteProof => {
            format!("Explore bug #{bug_idx}: concrete proof step failed ({root_name})")
        }
    }
}

fn build_bug_summary(result: &RunResult) -> String {
    let raw = if let Some(report) = &result.formal_report
        && matches!(
            report.status,
            FormalStatus::Invariant | FormalStatus::Mismatch
        )
        && !report.message.trim().is_empty()
    {
        report.message.as_str()
    } else {
        result.summary.as_str()
    };
    redact::text(&redact::marked(raw, redact::MAX_ONE_LINE), &[])
}

fn copy_bug_replay(out_dir: &Path, result: &RunResult, bug_idx: usize) -> Option<String> {
    let src_html = result.replay.as_deref()?;
    let html_name = format!("repro-{bug_idx}-replay.html");
    let md_name = format!("repro-{bug_idx}-replay.md");

    let dest_html = out_dir.join(&html_name);
    if copy_regular_file_bounded(src_html, &dest_html, MAX_COPIED_REPLAY_BYTES).is_err() {
        return None;
    }

    let src_md = result.evidence_dir.join(crate::replay::MARKDOWN_FILE);
    if src_md.is_file() {
        let dest_md = out_dir.join(&md_name);
        let _ = copy_regular_file_bounded(&src_md, &dest_md, MAX_COPIED_REPLAY_BYTES);
    }

    Some(html_name)
}

fn write_explore_outputs(out_dir: &Path, report: &ExploreReport) -> Result<()> {
    let redacted = report.redacted();
    let json = serialize_redacted_json(&redacted)?;
    let md = redacted.render_markdown();

    let json_path = out_dir.join("explore.json");
    let md_path = out_dir.join("explore.md");
    ensure_destination_not_symlink(&json_path)?;
    ensure_destination_not_symlink(&md_path)?;

    write_atomic(&json_path, &format!("{json}\n"))?;
    write_atomic(&md_path, &md)?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Filesystem & Formatting Helpers
// -----------------------------------------------------------------------------

fn copy_regular_file_bounded(src: &Path, dst: &Path, max_bytes: u64) -> Result<()> {
    let meta = std::fs::symlink_metadata(src)
        .with_context(|| format!("failed to stat '{}'", src.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        bail!("refusing to copy non-regular file '{}'", src.display());
    }
    if meta.len() > max_bytes {
        bail!(
            "refusing to copy oversized file '{}' ({} bytes > {} max)",
            src.display(),
            meta.len(),
            max_bytes
        );
    }
    ensure_destination_not_symlink(dst)?;
    let bytes =
        std::fs::read(src).with_context(|| format!("failed to read '{}'", src.display()))?;
    write_atomic_bytes(dst, &bytes)
}

fn ensure_destination_not_symlink(path: &Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        bail!(
            "refusing to write through symlink destination '{}'",
            path.display()
        );
    }
    Ok(())
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    write_atomic_bytes(path, content.as_bytes())
}

fn write_atomic_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);
    let mut tmp = File::create(&tmp_path)
        .with_context(|| format!("failed to create temp file '{}'", tmp_path.display()))?;
    tmp.write_all(bytes)
        .with_context(|| format!("failed to write temp file '{}'", tmp_path.display()))?;
    tmp.sync_all()
        .with_context(|| format!("failed to sync temp file '{}'", tmp_path.display()))?;
    drop(tmp);
    std::fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to replace '{}' from '{}'",
            path.display(),
            tmp_path.display()
        )
    })?;
    Ok(())
}

fn create_unique_dir(parent: &Path, base_name: &str) -> Result<PathBuf> {
    std::fs::create_dir_all(parent)
        .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    let mut candidate = parent.join(base_name);
    if !candidate.exists() && std::fs::create_dir(&candidate).is_ok() {
        return Ok(candidate);
    }
    for n in 2..10_000u32 {
        candidate = parent.join(format!("{base_name}-{n}"));
        if !candidate.exists() && std::fs::create_dir(&candidate).is_ok() {
            return Ok(candidate);
        }
    }
    bail!(
        "failed to create unique directory under '{}' with prefix '{base_name}'",
        parent.display()
    )
}

fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!("{secs}")
}

fn short_sha(sha: &str) -> &str {
    let end = sha.len().min(7);
    if sha.is_char_boundary(end) {
        &sha[..end]
    } else {
        sha
    }
}

fn formal_status_label(status: FormalStatus) -> &'static str {
    match status {
        FormalStatus::Conforms => "conforms",
        FormalStatus::Mismatch => "mismatch",
        FormalStatus::Invariant => "invariant",
        FormalStatus::Limit => "limit",
        FormalStatus::TraceError => "trace-error",
        FormalStatus::Assumption => "assumption",
        FormalStatus::Error => "error",
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{}.{}s", ms / 1_000, (ms % 1_000) / 100)
    } else {
        let total_s = ms / 1_000;
        let mins = total_s / 60;
        let secs = total_s % 60;
        format!("{mins}m {secs}s")
    }
}

fn format_md_link(rel: &str) -> String {
    let clean = redact::text(rel, &[]).replace(['\r', '\n', ')', '(', ']', '[', '`', '|'], "");
    format!("[`{clean}`]({clean})")
}

fn md_cell(text: &str) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    redact::text(&single_line, &[]).replace('|', "\\|")
}

// -----------------------------------------------------------------------------
// Unit Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProjectConfig;
    use crate::synthesize::ActionMap;

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("crates/")
            .parent()
            .expect("repo root")
            .to_path_buf()
    }

    fn wallet_action_map() -> ActionMap {
        ActionMap::parse_str(
            r#"id_prefix: wallet-explore
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  initial:
    probes: [wallet_state]
    state:
      available:
        from: probe.wallet_state.available
        as: int
      status:
        t1:
          from: probe.wallet_state.status.t1
        t2:
          from: probe.wallet_state.status.t2
      debits:
        t1:
          from: probe.wallet_state.debits.t1
          as: int
        t2:
          from: probe.wallet_state.debits.t2
          as: int
      refunds:
        t1:
          from: probe.wallet_state.refunds.t1
          as: int
        t2:
          from: probe.wallet_state.refunds.t2
          as: int
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/open
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
            debits:
              "{{param.0}}":
                from: "probe.wallet_state.debits.{{param.0}}"
                as: int
              "...": 0
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/approve
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
  FailAndReverse:
    steps:
      - type: http
        name: "fail-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/fail
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
  Refund:
    steps:
      - type: http
        name: "refund-{{param.0}}-step-{{step_index}}"
        service: wallet
        method: POST
        path: /tx/refund
        body:
          tx: "{{param.0}}"
        expect:
          status: 200
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available:
              from: probe.wallet_state.available
              as: int
            status:
              "{{param.0}}":
                from: "probe.wallet_state.status.{{param.0}}"
              "...": 0
            refunds:
              "{{param.0}}":
                from: "probe.wallet_state.refunds.{{param.0}}"
                as: int
              "...": 0
"#,
        )
        .unwrap()
    }

    #[test]
    fn splitmix64_is_deterministic_per_seed_and_distinct_across_seeds() {
        let mut a = SplitMix64::new(42);
        let mut b = SplitMix64::new(42);
        let mut c = SplitMix64::new(43);

        let seq_a: Vec<u64> = (0..32).map(|_| a.next_u64()).collect();
        let seq_b: Vec<u64> = (0..32).map(|_| b.next_u64()).collect();
        let seq_c: Vec<u64> = (0..32).map(|_| c.next_u64()).collect();

        assert_eq!(seq_a, seq_b);
        assert_ne!(seq_a, seq_c);

        for _ in 0..100 {
            let f = a.next_f64();
            assert!((0.0..1.0).contains(&f));
            let r = a.gen_range(7);
            assert!(r < 7);
        }
    }

    #[test]
    fn coverage_guided_selection_reaches_all_wallet_ledger_actions() {
        let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
        let action_map = wallet_action_map();
        let probe_formal = build_probe_formal_spec(&wallet_tla, None, &action_map).unwrap();
        let search_roots = vec![wallet_tla.parent().unwrap().to_path_buf()];

        let driver = ModelDriver::spawn(
            probe_formal,
            FormalDefaults::default(),
            search_roots.clone(),
            &action_map,
            7,
        )
        .unwrap();

        assert_eq!(
            driver.info.declared_actions,
            vec!["Approve", "FailAndReverse", "OpenAndDebit", "Refund"]
        );

        let mut covered: BTreeSet<String> = BTreeSet::new();
        let mut unique_states: HashSet<u64> = HashSet::new();
        let mut saw_concurrent = false;

        for iter in 1..=12 {
            let trace = driver.generate_trace(8, 0.35, &covered).unwrap();
            assert!(!trace.events.is_empty());
            unique_states.extend(&trace.visited_state_hashes);
            for ev in &trace.events {
                if matches!(ev, CandidateEvent::ConcurrentBurst { .. }) {
                    saw_concurrent = true;
                }
            }
            for act in trace.executed_action_names() {
                covered.insert(act);
            }

            // Every generated trace must compile to a valid ReproductionSpec YAML!
            let compiled = compile_candidate_trace(
                &trace,
                &action_map,
                &format!("test-iter-{iter}"),
                "test",
                None,
                &search_roots,
            )
            .unwrap();
            assert_eq!(
                compiled.spec.formal.as_ref().unwrap().mode,
                FormalMode::Strict
            );
            assert!(ReproductionSpec::parse_str(&compiled.yaml).is_ok());
        }

        assert_eq!(covered.len(), 4, "covered: {covered:?}");
        assert!(
            unique_states.len() >= 5,
            "unique_states={}",
            unique_states.len()
        );
        assert!(saw_concurrent, "expected at least one concurrent burst");
    }

    #[test]
    fn explore_report_json_markdown_and_exit_codes() {
        let tmp = tempfile::tempdir().unwrap();
        let declared = vec![
            "Approve".to_string(),
            "FailAndReverse".to_string(),
            "OpenAndDebit".to_string(),
            "Refund".to_string(),
        ];
        let covered: BTreeSet<String> = declared.iter().cloned().collect();

        // Clean pass -> exit 0
        let pass_report = build_explore_report(
            "WalletLedger.tla".to_string(),
            42,
            12,
            19,
            &declared,
            &covered,
            12,
            0,
            Duration::from_millis(840),
            Vec::new(),
            tmp.path().to_path_buf(),
        );
        assert_eq!(pass_report.exit_code(), crate::cli::EXIT_OK);
        assert_eq!(pass_report.coverage_pct, 100.0);
        assert!(pass_report.uncovered_actions.is_empty());

        // Bug found -> exit 1
        let bug_report = build_explore_report(
            "WalletLedger.tla".to_string(),
            7,
            4,
            11,
            &declared,
            &covered,
            3,
            0,
            Duration::from_millis(1200),
            vec![ShrunkRepro {
                id: "bug-1".to_string(),
                original_steps: 6,
                shrunk_steps: 2,
                kind: "formal_invariant".to_string(),
                summary: "Invariant AvailableNeverNegative violated (jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig)"
                    .to_string(),
                yaml_path: "repro-1.yaml".to_string(),
                replay_path: Some("repro-1-replay.html".to_string()),
                formal_status: Some("invariant".to_string()),
                invariant_name: Some("AvailableNeverNegative".to_string()),
            }],
            tmp.path().to_path_buf(),
        );
        assert_eq!(bug_report.exit_code(), crate::cli::EXIT_FAIL);

        let json_str = serialize_redacted_json(&bug_report).unwrap();
        assert!(!json_str.contains("eyJhbGci"));
        assert!(json_str.contains("<redacted-jwt>"));
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["spec"], "WalletLedger.tla");
        assert_eq!(parsed["seed"], 7);
        assert_eq!(parsed["iterations"], 4);
        assert_eq!(parsed["unique_states"], 11);
        assert_eq!(parsed["total_actions"], 4);
        assert_eq!(parsed["coverage_pct"], 100.0);
        assert_eq!(parsed["bugs_found"], 1);
        assert_eq!(parsed["inconclusive_runs"], 0);
        assert_eq!(parsed["shrunk_repros"][0]["id"], "bug-1");
        assert_eq!(parsed["shrunk_repros"][0]["original_steps"], 6);
        assert_eq!(parsed["shrunk_repros"][0]["shrunk_steps"], 2);
        assert_eq!(parsed["shrunk_repros"][0]["kind"], "formal_invariant");
        assert_eq!(parsed["shrunk_repros"][0]["yaml_path"], "repro-1.yaml");
        assert_eq!(
            parsed["shrunk_repros"][0]["replay_path"],
            "repro-1-replay.html"
        );
        assert_eq!(parsed["shrunk_repros"][0]["formal_status"], "invariant");
        assert_eq!(
            parsed["shrunk_repros"][0]["invariant_name"],
            "AvailableNeverNegative"
        );

        let md = bug_report.render_markdown();
        assert!(md.contains("Anabasis Explore Report"));
        assert!(md.contains("6 → 2"));
        assert!(md.contains("AvailableNeverNegative"));
        assert!(md.contains("repro-1.yaml"));
        assert!(md.contains("repro-1-replay.html"));
        assert!(!md.contains("eyJhbGci"));

        // All inconclusive -> exit 2
        let inc_report = build_explore_report(
            "WalletLedger.tla".to_string(),
            42,
            3,
            0,
            &declared,
            &BTreeSet::new(),
            0,
            3,
            Duration::from_millis(50),
            Vec::new(),
            tmp.path().to_path_buf(),
        );
        assert_eq!(inc_report.exit_code(), crate::cli::EXIT_INCONCLUSIVE);
    }

    #[test]
    fn validate_explore_options_rejects_invalid_flags() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = ProjectConfig::parse_str(
            r#"version: 2
services:
  wallet:
    url: http://127.0.0.1:18090
"#,
        )
        .unwrap();
        let wb = Workbench::from_config(cfg, tmp.path().to_path_buf(), None, None, None).unwrap();
        let dummy = tmp.path().join("dummy");

        let base = ExploreOptions {
            spec: &dummy,
            cfg: None,
            map: &dummy,
            sha: None,
            iterations: 5,
            max_depth: 4,
            seed: 42,
            concurrency: 0.35,
            max_bugs: 1,
            shrink_budget: 10,
            out_dir: None,
        };
        assert!(validate_explore_options(&wb, &base).is_ok());

        let mut bad = base.clone();
        bad.iterations = 0;
        assert!(validate_explore_options(&wb, &bad).is_err());

        let mut bad = base.clone();
        bad.max_depth = 0;
        assert!(validate_explore_options(&wb, &bad).is_err());

        let mut bad = base.clone();
        bad.concurrency = -0.1;
        assert!(validate_explore_options(&wb, &bad).is_err());

        let mut bad = base.clone();
        bad.concurrency = 1.1;
        assert!(validate_explore_options(&wb, &bad).is_err());

        let mut bad = base.clone();
        bad.concurrency = f64::NAN;
        assert!(validate_explore_options(&wb, &bad).is_err());

        let mut bad = base.clone();
        bad.max_bugs = 0;
        assert!(validate_explore_options(&wb, &bad).is_err());

        let mut bad = base;
        bad.sha = Some("HEAD");
        assert!(validate_explore_options(&wb, &bad).is_err());
    }

    #[test]
    fn reground_trace_recalculates_states_and_rejects_invalid_deletions() {
        let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
        let action_map = wallet_action_map();
        let probe_formal = build_probe_formal_spec(&wallet_tla, None, &action_map).unwrap();
        let search_roots = vec![wallet_tla.parent().unwrap().to_path_buf()];

        let driver = ModelDriver::spawn(
            probe_formal,
            FormalDefaults::default(),
            search_roots,
            &action_map,
            99,
        )
        .unwrap();

        // Find a trace with at least 3 sequential steps where we can test prefix + invalid deletion.
        let mut covered = BTreeSet::new();
        let mut chosen = None;
        for _ in 0..10 {
            let tr = driver.generate_trace(6, 0.0, &covered).unwrap();
            for act in tr.executed_action_names() {
                covered.insert(act);
            }
            if tr.events.len() >= 3 {
                chosen = Some(tr);
                break;
            }
        }
        let tr = chosen.expect("expected sequential trace of length >= 3");
        let plans = tr.event_plans();

        // Prefix of length 1 must re-ground cleanly.
        let p1 = driver
            .reground_trace(tr.init_index, plans[..1].to_vec())
            .unwrap()
            .expect("prefix 1 must be valid");
        assert_eq!(p1.events.len(), 1);

        // Full plan must re-ground cleanly.
        let full = driver
            .reground_trace(tr.init_index, plans.clone())
            .unwrap()
            .expect("full plan must be valid");
        assert_eq!(full.events.len(), tr.events.len());

        // FailureKind shrink preservation rules.
        let inv_a = FailureKind::FormalInvariant(Some("AvailableNeverNegative".to_string()));
        let inv_b = FailureKind::FormalInvariant(Some("RefundAtMostOnce".to_string()));
        assert!(inv_a.matches_for_shrink(&inv_a));
        assert!(!inv_a.matches_for_shrink(&inv_b));
        assert!(!inv_a.matches_for_shrink(&FailureKind::ConcreteProof));
        assert!(FailureKind::FormalMismatch.matches_for_shrink(&FailureKind::FormalMismatch));
        assert!(FailureKind::FormalMismatch.matches_for_shrink(&inv_a));
        assert!(!FailureKind::FormalMismatch.matches_for_shrink(&FailureKind::ConcreteProof));
        assert!(FailureKind::ConcreteProof.matches_for_shrink(&FailureKind::ConcreteProof));
    }

    #[test]
    fn compile_candidate_trace_preserves_observe_defaults_without_duplicating_state() {
        let wallet_tla = repo_root().join("examples/python-wallet/WalletLedger.tla");
        let action_map = ActionMap::parse_str(
            r#"
id_prefix: wallet-dry-explore
source: examples/python-wallet/WalletLedger.tla
requires:
  services: [wallet]
formal:
  probes:
    wallet_state:
      type: http
      service: wallet
      method: GET
      path: /state
  observe_defaults:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
      status:
        t1: { from: probe.wallet_state.status.t1 }
        t2: { from: probe.wallet_state.status.t2 }
  initial:
    probes: [wallet_state]
    state:
      available: { from: probe.wallet_state.available, as: int }
actions:
  OpenAndDebit:
    steps:
      - type: http
        name: "open-{{param.0}}"
        service: wallet
        method: POST
        path: /tx/open
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
          probes: [wallet_state]
          state:
            available: { from: probe.wallet_state.available, as: int }
  Approve:
    steps:
      - type: http
        name: "approve-{{param.0}}"
        service: wallet
        method: POST
        path: /tx/approve
        body: { tx: "{{param.0}}" }
        expect: { status: 200 }
        observe:
          action: "{{action}}"
          params: ["{{param.0}}"]
"#,
        )
        .unwrap();

        let probe_formal = build_probe_formal_spec(&wallet_tla, None, &action_map).unwrap();
        let search_roots = vec![wallet_tla.parent().unwrap().to_path_buf()];
        let driver = ModelDriver::spawn(
            probe_formal,
            FormalDefaults::default(),
            search_roots.clone(),
            &action_map,
            13,
        )
        .unwrap();

        let covered = BTreeSet::new();
        let mut saw_concurrent = false;
        for _ in 0..8 {
            let tr = driver.generate_trace(4, 1.0, &covered).unwrap();
            let compiled = compile_candidate_trace(
                &tr,
                &action_map,
                "explore-dry-test",
                "DRY explore candidate",
                None,
                &search_roots,
            )
            .unwrap();
            assert!(
                compiled.yaml.contains("observe_defaults:"),
                "missing observe_defaults:\n{}",
                compiled.yaml
            );
            assert_eq!(
                compiled
                    .yaml
                    .matches("probe.wallet_state.available")
                    .count(),
                1,
                "available projection duplicated in explore YAML:\n{}",
                compiled.yaml
            );
            let formal = compiled.spec.formal.as_ref().unwrap();
            assert!(formal.initial.as_ref().unwrap().probes.is_empty());
            assert!(formal.initial.as_ref().unwrap().state.is_empty());
            for step in &compiled.spec.steps {
                if matches!(step, Step::HttpConcurrent(_)) {
                    saw_concurrent = true;
                }
                let obs = step.observe().expect("step observe");
                assert!(
                    obs.probes.is_empty(),
                    "step '{}' duplicated probes",
                    step.name()
                );
                assert!(
                    obs.state.is_empty(),
                    "step '{}' duplicated state",
                    step.name()
                );
            }
            if saw_concurrent {
                break;
            }
        }
        assert!(
            saw_concurrent,
            "expected at least one concurrent burst trace"
        );
    }
}
