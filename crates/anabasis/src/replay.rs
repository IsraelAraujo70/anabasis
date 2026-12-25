//! Self-contained offline replay generator (`replay.html`, `replay.md`, `replay.json`)
//! with synchronized dual-track concrete + TLA+ formal visualization.
//!
//! All data rendered into `replay.html` and `replay.md` comes exclusively from
//! already-redacted evidence on disk (`steps.jsonl` and optional `formal.json`)
//! and passes through the single-exit [`crate::redact`] pipeline again on read
//! and generation so no JWT or secret field can ever leak.
//!
//! Security invariants enforced here:
//! - Strict relative-path & canonicalization containment for both `steps.jsonl`
//!   and `formal.json` (rejects `..`, absolute paths, non-regular files, and
//!   symlinks escaping the evidence directory).
//! - Strict JSONL validation (rejects malformed JSON and unknown step types).
//! - CSP-locked offline HTML (`default-src 'none'`, zero external assets, zero
//!   `innerHTML`, embedded JSON escaped against `</script>`, `<!--`, `<`, `>`,
//!   `&`, `\u2028`, `\u2029`).
//! - Hard 60,000-character ceiling on `replay.md` even after escaping, with
//!   neutralization of `@mentions`, `#123` refs, raw URLs, HTML, table pipes
//!   (`|` -> `│`), and backtick fences inside payloads.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::formal::{FormalBehaviorStep, FormalDiagnostics, FormalReport, FormalStatus};
use crate::redact;
use crate::runner::FORGED_IP_NOTICE;
use crate::spec::{ReproductionSpec, Role, Step};

/// Schema format version written to `replay.json`.
pub const FORMAT_VERSION: u32 = 2;

/// Default filename for the replay index inside an evidence directory.
pub const INDEX_FILE: &str = "replay.json";

/// Default filename for the self-contained offline HTML replay.
pub const HTML_FILE: &str = "replay.html";

/// Default filename for the PR/issue-safe Markdown replay summary.
pub const MARKDOWN_FILE: &str = "replay.md";

/// Hard character ceiling for `replay.md` (below GitHub's 65,536-char comment limit).
pub const MAX_MARKDOWN_CHARS: usize = 60_000;

/// Maximum `steps.jsonl` file size accepted by the replay reader (64 MiB).
const MAX_STEPS_FILE_BYTES: u64 = 64 << 20;

/// Maximum `formal.json` file size accepted by the replay reader (16 MiB).
const MAX_FORMAL_FILE_BYTES: u64 = 16 << 20;

const MAX_TABLE_ROWS: usize = 40;
const MAX_DETAIL_CHARS: usize = 20_000;
const MAX_BLOCK_CHARS: usize = 2_500;
const COLLAPSE_SETUP_RUN: usize = 4;

const HTML_TEMPLATE: &str = include_str!("replay.html");
const TITLE_PLACEHOLDER: &str = "__TITLE__";
const DATA_PLACEHOLDER: &str = "__DATA__";

/// Zero-width space inserted to neutralize GitHub auto-links (`@user`, `#123`, `://`, `www.`).
const ZERO_WIDTH_SPACE: char = '\u{200B}';

static WWW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(www)\.").expect("static regex"));

/// All step `type` values emitted by `runner.rs` in `steps.jsonl`.
/// Any line carrying an unrecognized `type` is rejected by the replay reader.
pub const KNOWN_STEP_TYPES: &[&str] = &[
    "lifecycle",
    "environment",
    "redis_seed",
    "fixture",
    "formal_observe",
    "http",
    "http_concurrent",
    "sql",
    "sql_write",
    "redis",
    "redis_write",
    "compute",
    "log",
    "sleep",
    "wait_until",
    "exec",
    "dynamodb",
    "sqs",
    "chaos",
    "clock",
    "look",
    "send",
    "provider",
];

// -----------------------------------------------------------------------------
// Public index schema (`replay.json`) and output paths
// -----------------------------------------------------------------------------

/// Execution mode represented by a replay bundle.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplayCommand {
    Run,
    Pair,
    Mutant,
}

impl ReplayCommand {
    pub fn as_str(self) -> &'static str {
        match self {
            ReplayCommand::Run => "run",
            ReplayCommand::Pair => "pair",
            ReplayCommand::Mutant => "mutant",
        }
    }
}

/// One planned step from the reproduction YAML spec (steps not reached by a run
/// render as "not run" in both `replay.html` and `replay.md`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PlannedStep {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub role: Role,
}

/// One execution recorded in `replay.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReplayExecution {
    /// Human-readable run label (e.g. `"run"`, `"before 1"`, `"after 2"`, `"clean 1"`, `"mutant 1"`).
    pub label: String,
    /// Comparison side (e.g. `"run"`, `"before"`, `"after"`, `"clean"`, `"mutant"`).
    pub side: String,
    /// Optional git commit SHA associated with this execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// Execution outcome (e.g. `"Pass"`, `"Fail"`, `"Inconclusive"`).
    pub outcome: String,
    /// Redacted summary or failure reason (also shown when `steps` is `None`).
    pub summary: String,
    /// Total execution wall-clock duration in milliseconds.
    pub duration_ms: u64,
    /// Path to `steps.jsonl`, relative to the evidence directory.
    /// `None` when the environment failed to start before step 0.
    #[serde(default)]
    pub steps: Option<String>,
    /// Optional path to `formal.json` (`FormalReport`), relative to the evidence directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal: Option<String>,
    /// Why a non-passing execution did not pass (`product`, `environment`, `spec`, `limit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<String>,
}

/// Top-level replay index serialized to `replay.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReplayIndex {
    pub format: u32,
    pub command: ReplayCommand,
    pub id: String,
    pub title: String,
    pub source: String,
    pub verdict: String,
    /// Important notices shown above the timeline (e.g. forged origin IP, startup/patch failure).
    #[serde(default)]
    pub notices: Vec<String>,
    /// Ordered planned steps from the reproduction spec.
    #[serde(default)]
    pub planned_steps: Vec<PlannedStep>,
    pub executions: Vec<ReplayExecution>,
}

impl ReplayIndex {
    /// Builds a sanitized [`ReplayIndex`] from a [`ReproductionSpec`] and its executions.
    pub fn from_spec(
        command: ReplayCommand,
        spec: &ReproductionSpec,
        verdict: impl Into<String>,
        extra_notices: Vec<String>,
        executions: Vec<ReplayExecution>,
    ) -> Self {
        let mut notices = Vec::new();
        if spec.requires.forge_origin_ip {
            notices.push(FORGED_IP_NOTICE.to_string());
        }
        for note in extra_notices {
            let cleaned = redact::text(&note, &[]);
            if !cleaned.is_empty() && !notices.contains(&cleaned) {
                notices.push(cleaned);
            }
        }
        let planned_steps = spec
            .steps
            .iter()
            .map(|step| PlannedStep {
                name: redact::text(step.name(), &[]),
                kind: step_kind(step).to_string(),
                role: step.role(),
            })
            .collect();

        Self {
            format: FORMAT_VERSION,
            command,
            id: redact::text(&spec.id, &[]),
            title: redact::text(&spec.title, &[]),
            source: redact::text(&spec.source, &[]),
            verdict: redact::text(&verdict.into(), &[]),
            notices,
            planned_steps,
            executions,
        }
        .redacted()
    }

    /// Returns a copy of this index with every user-visible string scrubbed via [`crate::redact`].
    pub fn redacted(&self) -> Self {
        Self {
            format: self.format,
            command: self.command,
            id: redact::text(&self.id, &[]),
            title: redact::text(&self.title, &[]),
            source: redact::text(&self.source, &[]),
            verdict: redact::text(&self.verdict, &[]),
            notices: self.notices.iter().map(|n| redact::text(n, &[])).collect(),
            planned_steps: self
                .planned_steps
                .iter()
                .map(|s| PlannedStep {
                    name: redact::text(&s.name, &[]),
                    kind: redact::text(&s.kind, &[]),
                    role: s.role,
                })
                .collect(),
            executions: self
                .executions
                .iter()
                .map(|e| ReplayExecution {
                    label: redact::text(&e.label, &[]),
                    side: redact::text(&e.side, &[]),
                    sha: e.sha.as_deref().map(|s| redact::text(s, &[])),
                    outcome: redact::text(&e.outcome, &[]),
                    summary: redact::text(&e.summary, &[]),
                    duration_ms: e.duration_ms,
                    steps: e.steps.clone(),
                    formal: e.formal.clone(),
                    cause: e.cause.clone(),
                })
                .collect(),
        }
    }
}

/// Paths of the replay files generated inside an evidence directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayOutputs {
    pub index_path: PathBuf,
    pub html_path: PathBuf,
    pub markdown_path: PathBuf,
}

/// Returns the canonical `steps.jsonl` type identifier for a [`Step`].
pub fn step_kind(step: &Step) -> &'static str {
    match step {
        Step::Http(_) => "http",
        Step::HttpConcurrent(_) => "http_concurrent",
        Step::Sql(_) => "sql",
        Step::SqlWrite(_) => "sql_write",
        Step::Redis(_) => "redis",
        Step::RedisWrite(_) => "redis_write",
        Step::Compute(_) => "compute",
        Step::Log(_) => "log",
        Step::Sleep(_) => "sleep",
        Step::WaitUntil(_) => "wait_until",
        Step::Exec(_) => "exec",
        Step::Dynamodb(_) => "dynamodb",
        Step::Sqs(_) => "sqs",
        Step::Chaos(_) => "chaos",
        Step::Clock(_) => "clock",
        Step::Look(_) => "look",
        Step::Send(_) => "send",
        Step::Provider(_) => "provider",
    }
}

/// Computes a portable forward-slash relative path for an evidence file inside
/// `evidence_dir` when its filename matches `expected_file_name`.
pub fn relative_evidence_path(
    file: &Path,
    evidence_dir: &Path,
    expected_file_name: &str,
) -> Option<String> {
    if file.file_name()?.to_str()? != expected_file_name {
        return None;
    }
    let rel = file.strip_prefix(evidence_dir).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_str()?),
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

// -----------------------------------------------------------------------------
// Dual-track synchronization structures (embedded in `replay.html`)
// -----------------------------------------------------------------------------

/// Classification of an entry on the synchronized formal (TLA+) track.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FormalEntryKind {
    Init,
    Action,
    Hidden,
    Stutter,
    Failure,
}

/// One transition/state entry on the formal track, synchronized with concrete
/// `steps.jsonl` steps via `step_index` and `linked_step_index`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalTrackEntry {
    /// 0-based position in [`FormalTrack::entries`].
    pub track_index: usize,
    pub kind: FormalEntryKind,
    /// 1-based index inside [`FormalReport::behavior`] (`None` for synthetic failure entry).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior_index: Option<usize>,
    /// 1-based observation index in `trace_jsonl` (`None` for inferred hidden steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_index: Option<usize>,
    /// Direct concrete step index (`0` for `formal.initial`, `1..=N` for steps, `None` for hidden steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<usize>,
    /// Concrete step index synchronized with this entry in the UI: equals
    /// `step_index` when directly observed, or the upcoming concrete step index
    /// that an inferred `hidden` transition bridges into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub linked_step_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_label: Option<String>,
    pub stutter: bool,
    pub hidden: bool,
    /// Projected observation JSON corresponding to `observation_index` (or `failed_observation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Value>,
    /// Full TLA+ state projected to JSON via `everystate::conform::to_json`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub state: BTreeMap<String, Value>,
    /// TLA+ state variable names whose value changed relative to the previous behavior state.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_vars: Vec<String>,
    /// `true` when this entry represents the formal failure point (`mismatch`, `invariant`, etc.).
    pub is_failure: bool,
}

/// Synchronized formal timeline embedded alongside the raw [`FormalReport`] in `replay.html`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalTrack {
    pub entries: Vec<FormalTrackEntry>,
    /// Maps concrete `step_index` -> indices into `entries` (including preceding hidden steps).
    pub step_links: BTreeMap<usize, Vec<usize>>,
}

struct LoadedExecution {
    steps: Vec<Value>,
    formal: Option<FormalReport>,
    formal_track: Option<FormalTrack>,
}

// -----------------------------------------------------------------------------
// Public entry points: `write_replay_files`, `try_write_replay_files`, `regenerate_replay`
// -----------------------------------------------------------------------------

/// Writes `replay.json`, `replay.html`, and `replay.md` inside `evidence_dir`.
///
/// Validates the index and all referenced `steps.jsonl` / `formal.json` files
/// **before** writing any output file, so invalid paths or malformed evidence
/// never leave partial or stale replay artifacts behind.
pub fn write_replay_files(evidence_dir: &Path, index: &ReplayIndex) -> Result<ReplayOutputs> {
    let clean_index = index.redacted();
    validate_index_version(&clean_index, &evidence_dir.join(INDEX_FILE))?;
    let loaded = load_all_executions(evidence_dir, &clean_index)?;

    let html_content = render_html(&clean_index, &loaded)?;
    let markdown_content = render_markdown(&clean_index, &loaded);
    let index_json = serde_json::to_string_pretty(&clean_index)
        .context("failed to serialize replay index to JSON")?;

    let index_path = evidence_dir.join(INDEX_FILE);
    let html_path = evidence_dir.join(HTML_FILE);
    let markdown_path = evidence_dir.join(MARKDOWN_FILE);

    write_atomic(&index_path, &format!("{index_json}\n"))?;
    write_atomic(&html_path, &html_content)?;
    write_atomic(&markdown_path, &markdown_content)?;

    Ok(ReplayOutputs {
        index_path,
        html_path,
        markdown_path,
    })
}

/// Best-effort wrapper around [`write_replay_files`] for command runners whose
/// verdict should not be lost if replay generation fails.
pub fn try_write_replay_files(evidence_dir: &Path, index: &ReplayIndex) -> Option<ReplayOutputs> {
    match write_replay_files(evidence_dir, index) {
        Ok(outputs) => Some(outputs),
        Err(err) => {
            eprintln!(
                "anabasis: replay not generated: {}",
                redact::text(&format!("{err:#}"), &[])
            );
            None
        }
    }
}

/// Reads an existing `replay.json` from `evidence_dir` and regenerates
/// `replay.html` and `replay.md` without executing any services.
pub fn regenerate_replay(evidence_dir: &Path) -> Result<ReplayOutputs> {
    let index_path = evidence_dir.join(INDEX_FILE);
    let raw = std::fs::read_to_string(&index_path)
        .with_context(|| format!("failed to read {}", index_path.display()))?;
    let parsed: ReplayIndex = serde_json::from_str(&raw)
        .with_context(|| format!("invalid replay index at {}", index_path.display()))?;
    validate_index_version(&parsed, &index_path)?;

    let clean_index = parsed.redacted();
    let loaded = load_all_executions(evidence_dir, &clean_index)?;

    let html_content = render_html(&clean_index, &loaded)?;
    let markdown_content = render_markdown(&clean_index, &loaded);

    let html_path = evidence_dir.join(HTML_FILE);
    let markdown_path = evidence_dir.join(MARKDOWN_FILE);
    write_atomic(&html_path, &html_content)?;
    write_atomic(&markdown_path, &markdown_content)?;

    Ok(ReplayOutputs {
        index_path,
        html_path,
        markdown_path,
    })
}

fn validate_index_version(index: &ReplayIndex, index_path: &Path) -> Result<()> {
    if index.format != FORMAT_VERSION {
        bail!(
            "{}: unsupported replay format version {} (expected {FORMAT_VERSION})",
            index_path.display(),
            index.format
        );
    }
    Ok(())
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);
    let mut tmp = File::create(&tmp_path)
        .with_context(|| format!("failed to create temp file {}", tmp_path.display()))?;
    tmp.write_all(content.as_bytes())
        .with_context(|| format!("failed to write temp file {}", tmp_path.display()))?;
    tmp.sync_all()
        .with_context(|| format!("failed to sync temp file {}", tmp_path.display()))?;
    drop(tmp);
    std::fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to replace {} from {}",
            path.display(),
            tmp_path.display()
        )
    })?;
    Ok(())
}

// -----------------------------------------------------------------------------
// Safe evidence reading (`steps.jsonl` and `formal.json`)
// -----------------------------------------------------------------------------

fn load_all_executions(evidence_dir: &Path, index: &ReplayIndex) -> Result<Vec<LoadedExecution>> {
    let mut out = Vec::with_capacity(index.executions.len());
    for exec in &index.executions {
        let steps = match &exec.steps {
            Some(rel) => read_steps_jsonl(evidence_dir, rel)?,
            None => Vec::new(),
        };
        let formal = match &exec.formal {
            Some(rel) => Some(read_formal_report(evidence_dir, rel)?),
            None => None,
        };
        let formal_track = formal.as_ref().map(|rep| build_formal_track(rep, &steps));
        out.push(LoadedExecution {
            steps,
            formal,
            formal_track,
        });
    }
    Ok(out)
}

/// Validates that `relative` is a strict relative normal path inside
/// `evidence_dir`, resolves symlinks via `canonicalize`, confirms containment
/// inside canonical `evidence_dir`, confirms it is a regular file, and enforces
/// `max_bytes`.
fn resolve_safe_evidence_file(
    evidence_dir: &Path,
    relative: &str,
    label: &str,
    max_bytes: u64,
) -> Result<PathBuf> {
    if relative.is_empty() || relative.contains('\0') || relative.contains('\\') {
        bail!(
            "{label} '{relative}': only relative paths inside the evidence directory are allowed"
        );
    }
    let rel_path = Path::new(relative);
    if rel_path.is_absolute()
        || !rel_path
            .components()
            .all(|comp| matches!(comp, Component::Normal(_)))
    {
        bail!(
            "{label} '{relative}': only relative paths inside the evidence directory are allowed"
        );
    }

    let base_canon = evidence_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize evidence directory {}",
            evidence_dir.display()
        )
    })?;
    let joined = evidence_dir.join(rel_path);
    let real = joined
        .canonicalize()
        .with_context(|| format!("failed to resolve {label} path {}", joined.display()))?;
    if !real.starts_with(&base_canon) {
        bail!(
            "{label} '{relative}': path resolves outside the evidence directory (symlink escape rejected)"
        );
    }
    let meta = std::fs::metadata(&real)
        .with_context(|| format!("failed to inspect {label} file {}", joined.display()))?;
    if !meta.is_file() {
        bail!("{label} '{relative}': target is not a regular file");
    }
    if meta.len() > max_bytes {
        bail!(
            "{label} '{relative}': {} bytes exceeds limit of {max_bytes} bytes",
            meta.len()
        );
    }
    Ok(real)
}

fn is_known_step_type(kind: &str) -> bool {
    KNOWN_STEP_TYPES.contains(&kind)
}

fn read_steps_jsonl(evidence_dir: &Path, relative: &str) -> Result<Vec<Value>> {
    let real = resolve_safe_evidence_file(evidence_dir, relative, "steps", MAX_STEPS_FILE_BYTES)?;
    let raw = std::fs::read_to_string(&real)
        .with_context(|| format!("failed to read steps file {}", real.display()))?;

    let mut lines = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let loc = || format!("{relative} line {}", idx + 1);
        let parsed: Value = serde_json::from_str(line).with_context(loc)?;
        if !parsed.is_object() {
            bail!("{}: expected a JSON object step entry", loc());
        }
        let field_str = |k: &str| parsed.get(k).and_then(Value::as_str);
        let step_ok = parsed.get("step").is_some_and(Value::is_u64);
        let name_ok = field_str("name").is_some();
        let kind_str = field_str("type");
        let role_ok = matches!(field_str("role"), Some("setup" | "proof"));
        let verdict_ok = matches!(field_str("verdict"), Some("match" | "mismatch" | "error"));

        match kind_str {
            Some(k) if !is_known_step_type(k) => {
                bail!("{}: unknown step type '{k}'", loc());
            }
            None => {
                bail!("{}: missing string field 'type'", loc());
            }
            Some(_) => {}
        }
        if !(step_ok && name_ok && role_ok && verdict_ok) {
            bail!("{}: unrecognized step evidence line shape", loc());
        }
        lines.push(redact::value(&parsed, &[]));
    }
    Ok(lines)
}

fn read_formal_report(evidence_dir: &Path, relative: &str) -> Result<FormalReport> {
    let real = resolve_safe_evidence_file(evidence_dir, relative, "formal", MAX_FORMAL_FILE_BYTES)?;
    let raw = std::fs::read_to_string(&real)
        .with_context(|| format!("failed to read formal report {}", real.display()))?;
    let report: FormalReport =
        serde_json::from_str(&raw).with_context(|| format!("invalid formal.json at {relative}"))?;
    Ok(report.redacted(&[]))
}

// -----------------------------------------------------------------------------
// Dual-track formal timeline builder
// -----------------------------------------------------------------------------

/// Synchronizes a [`FormalReport`] with concrete `steps.jsonl` entries so every
/// TLA+ state, named action, inferred `hidden` transition, `stutter` step, and
/// failure diagnostic is linked to its corresponding concrete `step_index`.
pub fn build_formal_track(report: &FormalReport, steps: &[Value]) -> FormalTrack {
    let has_step_zero = steps
        .iter()
        .any(|s| s.get("step").and_then(Value::as_u64) == Some(0));

    let parsed_trace: Vec<Option<Value>> = report
        .trace_jsonl
        .iter()
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .map(|v| redact::value(&v, &[]))
        })
        .collect();

    let mut entries: Vec<FormalTrackEntry> = Vec::with_capacity(report.behavior.len() + 1);
    let mut prev_state: Option<&BTreeMap<String, Value>> = None;

    for (idx, bstep) in report.behavior.iter().enumerate() {
        let is_init = idx == 0 && bstep.action.is_none() && !bstep.stutter;
        let is_hidden = bstep.inferred || bstep.observation_index.is_none();
        let kind = if is_init {
            FormalEntryKind::Init
        } else if bstep.stutter {
            FormalEntryKind::Stutter
        } else if is_hidden {
            FormalEntryKind::Hidden
        } else {
            FormalEntryKind::Action
        };

        let observed = bstep
            .observation_index
            .and_then(|obs_idx| obs_idx.checked_sub(1))
            .and_then(|i| parsed_trace.get(i))
            .and_then(|opt| opt.clone());

        let changed_vars = match prev_state {
            Some(prev) => compute_changed_vars(prev, &bstep.state),
            None => Vec::new(),
        };
        prev_state = Some(&bstep.state);

        let direct_step_index = bstep.step_index.or_else(|| {
            if is_init && bstep.observation_index.is_some() && has_step_zero {
                Some(0)
            } else {
                None
            }
        });

        entries.push(FormalTrackEntry {
            track_index: idx,
            kind,
            behavior_index: Some(bstep.index),
            observation_index: bstep.observation_index,
            step_index: direct_step_index,
            linked_step_index: direct_step_index,
            step_name: bstep.step_name.clone(),
            action: bstep.action.clone(),
            action_label: bstep.action_label.clone(),
            stutter: bstep.stutter,
            hidden: is_hidden,
            observed,
            state: bstep.state.clone(),
            changed_vars,
            is_failure: false,
        });
    }

    // Link failure diagnostics onto the matching behavior step (e.g. invariant counterexample)
    // or append a synthetic Failure entry (e.g. mismatch where `behavior` is empty).
    if report.status != FormalStatus::Conforms {
        attach_failure_entry(&mut entries, report, &parsed_trace, has_step_zero);
    }

    // Backfill `linked_step_index` for inferred hidden steps so they highlight together
    // with the next concrete step (or failure) they bridge into.
    let mut next_linked: Option<usize> = report.diagnostics.as_ref().and_then(|d| d.step_index);
    for entry in entries.iter_mut().rev() {
        if entry.linked_step_index.is_some() {
            next_linked = entry.linked_step_index;
        } else if entry.hidden {
            entry.linked_step_index = next_linked;
        } else if entry.kind == FormalEntryKind::Init && has_step_zero {
            entry.linked_step_index = Some(0);
        }
    }

    let mut step_links: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for entry in &entries {
        if let Some(step_idx) = entry.linked_step_index {
            step_links
                .entry(step_idx)
                .or_default()
                .push(entry.track_index);
        }
    }

    FormalTrack {
        entries,
        step_links,
    }
}

fn attach_failure_entry(
    entries: &mut Vec<FormalTrackEntry>,
    report: &FormalReport,
    parsed_trace: &[Option<Value>],
    has_step_zero: bool,
) {
    let diag = report.diagnostics.as_ref();

    // For invariant violations with a reconstructed witness behavior, mark the violating
    // behavior step directly instead of duplicating it.
    if report.status == FormalStatus::Invariant && !entries.is_empty() {
        let target_idx = diag
            .and_then(|d| d.failed_observation_index)
            .and_then(|obs_idx| {
                entries
                    .iter()
                    .rposition(|e| e.observation_index == Some(obs_idx))
            })
            .unwrap_or(entries.len() - 1);
        let entry = &mut entries[target_idx];
        entry.is_failure = true;
        if entry.step_index.is_none()
            && let Some(step_idx) = diag.and_then(|d| d.step_index)
        {
            entry.step_index = Some(step_idx);
            entry.linked_step_index = Some(step_idx);
        }
        if entry.step_name.is_none()
            && let Some(step_name) = diag.and_then(|d| d.step_name.clone())
        {
            entry.step_name = Some(step_name);
        }
        return;
    }

    let obs_idx = diag.and_then(|d| d.failed_observation_index);
    let observed = diag.and_then(|d| d.failed_observation.clone()).or_else(|| {
        obs_idx
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| parsed_trace.get(i))
            .and_then(|opt| opt.clone())
    });
    let action = observed
        .as_ref()
        .and_then(|v| v.get("action"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let step_name = diag.and_then(|d| d.step_name.clone());
    let step_index = diag.and_then(|d| d.step_index);
    let linked_step_index = step_index.or_else(|| {
        if obs_idx == Some(1)
            && has_step_zero
            && step_name.as_deref().is_none_or(|n| n == "initial")
        {
            Some(0)
        } else {
            None
        }
    });

    let track_index = entries.len();
    entries.push(FormalTrackEntry {
        track_index,
        kind: FormalEntryKind::Failure,
        behavior_index: None,
        observation_index: obs_idx,
        step_index,
        linked_step_index,
        step_name,
        action: action.clone(),
        action_label: action,
        stutter: false,
        hidden: false,
        observed,
        state: BTreeMap::new(),
        changed_vars: Vec::new(),
        is_failure: true,
    });
}

fn compute_changed_vars(
    prev: &BTreeMap<String, Value>,
    curr: &BTreeMap<String, Value>,
) -> Vec<String> {
    let mut keys: BTreeSet<&str> = BTreeSet::new();
    for k in prev.keys() {
        keys.insert(k.as_str());
    }
    for k in curr.keys() {
        keys.insert(k.as_str());
    }
    keys.into_iter()
        .filter(|k| prev.get(*k) != curr.get(*k))
        .map(str::to_string)
        .collect()
}

// -----------------------------------------------------------------------------
// Offline HTML generator (`replay.html`)
// -----------------------------------------------------------------------------

fn render_html(index: &ReplayIndex, loaded: &[LoadedExecution]) -> Result<String> {
    let mut payload = serde_json::to_value(index)?;
    let execs = payload["executions"]
        .as_array_mut()
        .context("replay index executions must serialize as an array")?;
    for (exec_val, item) in execs.iter_mut().zip(loaded) {
        let obj = exec_val
            .as_object_mut()
            .context("replay execution must serialize as an object")?;
        obj.insert("steps".to_string(), Value::Array(item.steps.clone()));
        match &item.formal {
            Some(rep) => {
                obj.insert("formal".to_string(), serde_json::to_value(rep)?);
            }
            None => {
                obj.insert("formal".to_string(), Value::Null);
            }
        }
        match &item.formal_track {
            Some(track) => {
                obj.insert("formal_track".to_string(), serde_json::to_value(track)?);
            }
            None => {
                obj.insert("formal_track".to_string(), Value::Null);
            }
        }
    }

    let escaped_json = escape_embedded_json(&serde_json::to_string(&payload)?);
    let (before_title, after_title) = HTML_TEMPLATE
        .split_once(TITLE_PLACEHOLDER)
        .context("replay.html template missing __TITLE__ placeholder")?;
    let (between, after_data) = after_title
        .split_once(DATA_PLACEHOLDER)
        .context("replay.html template missing __DATA__ placeholder")?;

    let title = format!("Replay · {} · {}", index.id, index.title);
    Ok([
        before_title,
        &escape_html_text(&title),
        between,
        &escaped_json,
        after_data,
    ]
    .concat())
}

/// Escapes JSON embedded inside `<script type="application/json">` so no payload
/// can close `</script>`, start `<!--`, emit raw HTML tags, or break JS/HTML line rules.
fn escape_embedded_json(raw_json: &str) -> String {
    raw_json
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

fn escape_html_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// -----------------------------------------------------------------------------
// Markdown generator (`replay.md`, strictly <= 60,000 chars)
// -----------------------------------------------------------------------------

/// Sanitizes free text for GitHub-Flavored Markdown:
/// - Collapses whitespace to a single line and bounds length via `redact::marked`
///   + `redact::text` (single-exit redaction + truncation).
/// - Neutralizes `@mentions`, `#123` references, `://` URLs, and `www.` links.
/// - Escapes HTML tags (`<`, `>`, `&`) and Markdown formatting characters.
/// - Replaces `|` with `│` (U+2502) so table cells can never break.
fn md_prose(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = redact::text(&redact::marked(&single_line, max), &[]);
    let no_scheme = bounded.replace("://", ":\u{200B}//");
    let no_www = WWW_RE.replace_all(&no_scheme, "$1\u{200B}.");

    let mut out = String::with_capacity(no_www.len());
    for c in no_www.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '@' | '#' => {
                out.push(c);
                out.push(ZERO_WIDTH_SPACE);
            }
            '|' => out.push('│'),
            '\\' | '`' | '*' | '_' | '[' | ']' | '~' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

/// Sanitizes inline code text (routes, IDs, SHAs, spec paths):
/// replaces backticks with `'` and pipes `|` with `│`, so the span stays
/// inside a single backtick pair and cannot split a Markdown table row.
fn md_inline_code(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = redact::text(&redact::marked(&single_line, max), &[]);
    format!("`{}`", bounded.replace('`', "'").replace('|', "│"))
}

/// Renders a JSON value inside a fenced code block whose fence is guaranteed to
/// have one more backtick than the longest backtick run inside the payload.
fn md_json_block(value: &Value) -> String {
    let pretty = serde_json::to_string_pretty(value).unwrap_or_default();
    let bounded = redact::text(&redact::marked(&pretty, MAX_BLOCK_CHARS), &[]);
    let mut longest_run = 0usize;
    let mut current_run = 0usize;
    for c in bounded.chars() {
        if c == '`' {
            current_run += 1;
            longest_run = longest_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let fence = "`".repeat(longest_run.max(2) + 1);
    format!("{fence}json\n{bounded}\n{fence}\n")
}

fn short_sha(sha: &str) -> &str {
    if sha.len() > 9 && sha.is_char_boundary(9) && sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        &sha[..9]
    } else {
        sha
    }
}

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else {
        format!("{}.{} s", ms / 1_000, (ms % 1_000) / 100)
    }
}

fn verdict_mark(verdict: &str) -> &'static str {
    match verdict {
        "match" => "✓",
        "mismatch" => "✗",
        _ => "!",
    }
}

fn step_summary_cell(line: &Value) -> String {
    let sent = &line["sent"];
    let received = &line["received"];
    match line["type"].as_str().unwrap_or_default() {
        "http" => {
            let req = format!(
                "{} {}",
                sent["method"].as_str().unwrap_or("?"),
                sent["path"].as_str().unwrap_or("?")
            );
            let who = sent["persona"]
                .as_str()
                .map(|p| format!(" ({})", md_prose(p, 40)))
                .unwrap_or_default();
            let status = received["status"]
                .as_u64()
                .map(|s| format!(" → {s}"))
                .unwrap_or_default();
            format!("{}{who}{status}", md_inline_code(&req, 90))
        }
        "http_concurrent" => {
            let count = sent.as_array().map_or(0, Vec::len);
            format!("{count} concurrent requests")
        }
        "sql" => match received["rows"].as_array().map(Vec::len) {
            Some(1) => "query → 1 row".to_string(),
            Some(n) => format!("query → {n} rows"),
            None => "query".to_string(),
        },
        "sql_write" => match received["rows"].as_u64() {
            Some(1) => "write → 1 row".to_string(),
            Some(n) => format!("write → {n} rows"),
            None => "sql write".to_string(),
        },
        "redis" => {
            if let Some(k) = sent["key"].as_str() {
                format!("key {}", md_inline_code(k, 60))
            } else if let Some(p) = sent["keys"].as_str() {
                format!("keys {}", md_inline_code(p, 60))
            } else if let Some(q) = sent["queue"].as_str() {
                format!("queue {}", md_inline_code(q, 60))
            } else {
                "redis".to_string()
            }
        }
        "wait_until" => {
            let attempts = sent["attempts"].as_u64().unwrap_or(0);
            format!("wait_until ({attempts} attempts)")
        }
        "sleep" => match sent["seconds"].as_u64() {
            Some(s) => format!("sleep {s}s"),
            None => "sleep".to_string(),
        },
        "chaos" => {
            let provider = sent["provider"].as_str().unwrap_or("?");
            let action = sent["action"].as_str().unwrap_or("?");
            let label = format!("{provider}.{action}");
            md_inline_code(&label, 60)
        }
        "clock" => {
            let kind = sent["kind"].as_str().unwrap_or("clock");
            let act = if let Some(s) = sent["action"]["advance"]["seconds"].as_i64() {
                format!("advance {s}s")
            } else if let Some(ms) = sent["action"]["set"]["epoch_ms"].as_i64() {
                format!("set {ms}")
            } else if sent["action"].as_str() == Some("reset") {
                "reset".to_string()
            } else {
                "clock".to_string()
            };
            md_inline_code(&format!("clock ({kind}): {act}"), 60)
        }
        "send" => match sent.as_array().map(Vec::as_slice) {
            Some([one]) if one["sql"].is_string() => "sql".to_string(),
            Some([one]) if one["command"].is_array() => "command".to_string(),
            Some([one]) => {
                let method = one["method"].as_str().unwrap_or("?");
                let path = one["path"].as_str().unwrap_or("?");
                md_inline_code(&format!("{method} {path}"), 90)
            }
            all => format!("{} at the same moment", all.map_or(0, <[Value]>::len)),
        },
        "provider" => {
            let name = sent["provider"].as_str().unwrap_or("?");
            let text = match sent["answer"].as_str() {
                Some(answer) => format!("{name} answers {answer}"),
                None => format!("{name} is called"),
            };
            md_inline_code(&text, 60)
        }
        "look" => {
            let reads = received["seen"]["reads"].as_array().map_or(0, Vec::len);
            format!("looked at the service: {reads} fields")
        }
        other => md_prose(&other.replace('_', " "), 40),
    }
}

fn format_step_range(from: Option<u64>, to: Option<u64>) -> String {
    match (from, to) {
        (Some(a), Some(b)) if a != b => format!("{a}–{b}"),
        (Some(n), _) | (_, Some(n)) => n.to_string(),
        (None, None) => String::new(),
    }
}

fn md_table_row(num: &str, mark: &str, name: &str, action: &str, check: &str) -> String {
    format!("| {num} | {mark} | {name} | {action} | {check} |\n")
}

fn render_steps_table(index: &ReplayIndex, lines: &[Value]) -> String {
    let mut rows: Vec<String> = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let is_ok_setup = |l: &Value| l["role"] == "setup" && l["verdict"] == "match";
        let end = i + lines[i..].iter().take_while(|l| is_ok_setup(l)).count();
        if end - i >= COLLAPSE_SETUP_RUN {
            rows.push(md_table_row(
                &format_step_range(lines[i]["step"].as_u64(), lines[end - 1]["step"].as_u64()),
                "✓",
                &format!("{} setup steps matched", end - i),
                "",
                "",
            ));
            i = end;
            continue;
        }
        let line = &lines[i];
        let name = md_prose(line["name"].as_str().unwrap_or_default(), 90);
        let is_proof = line["role"] == "proof";
        rows.push(md_table_row(
            &line["step"].to_string(),
            verdict_mark(line["verdict"].as_str().unwrap_or_default()),
            &if is_proof {
                format!("**{name}**")
            } else {
                name
            },
            &step_summary_cell(line),
            &md_prose(line["detail"].as_str().unwrap_or_default(), 140),
        ));
        i += 1;
    }

    let last_step = lines
        .iter()
        .filter_map(|l| l["step"].as_u64())
        .max()
        .unwrap_or(0) as usize;
    let remaining = index.planned_steps.len().saturating_sub(last_step);
    if remaining > 0 {
        let range = format_step_range(
            Some(last_step as u64 + 1),
            Some(index.planned_steps.len() as u64),
        );
        let label = if remaining == 1 {
            "1 step not run".to_string()
        } else {
            format!("{remaining} steps not run")
        };
        rows.push(md_table_row(&range, "·", &label, "", ""));
    }

    if rows.len() > MAX_TABLE_ROWS {
        let head = MAX_TABLE_ROWS / 2;
        let tail = MAX_TABLE_ROWS - head - 1;
        let omitted = rows.len() - head - tail;
        let ellipsis = md_table_row(
            "…",
            "",
            &format!("{omitted} rows omitted; see `{HTML_FILE}`"),
            "",
            "",
        );
        let tail_rows = rows.split_off(rows.len() - tail);
        rows.truncate(head);
        rows.push(ellipsis);
        rows.extend(tail_rows);
    }

    format!(
        "| # | | Step | Action | Check |\n|--:|:-:|---|---|---|\n{}",
        rows.concat()
    )
}

fn render_step_detail(label: &str, line: &Value) -> String {
    let verdict = match line["verdict"].as_str().unwrap_or_default() {
        "match" => "match",
        "mismatch" => "mismatch",
        _ => "error",
    };
    format!(
        "<details><summary>{} · step {} ({verdict}): {}</summary>\n\n{}\n\nSent\n\n{}\nReceived\n\n{}\n</details>\n",
        md_prose(label, 40),
        line["step"],
        md_prose(line["name"].as_str().unwrap_or_default(), 90),
        md_prose(line["detail"].as_str().unwrap_or_default(), 400),
        md_json_block(&line["sent"]),
        md_json_block(&line["received"]),
    )
}

fn formal_status_str(status: FormalStatus) -> &'static str {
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

fn render_formal_section(label: &str, report: &FormalReport) -> String {
    let mut out = String::new();
    let status = formal_status_str(report.status);
    let mode = match report.mode {
        crate::spec::FormalMode::Strict => "strict",
        crate::spec::FormalMode::Advisory => "advisory",
    };

    out.push_str(&format!(
        "\n### Formal Trace (TLA+) — {}\n\n",
        md_prose(label, 40)
    ));
    out.push_str(&format!(
        "- Status: {} ({}) · Spec: {} · Matched: {}/{}\n",
        md_inline_code(status, 30),
        md_prose(mode, 20),
        md_inline_code(&report.spec_path, 120),
        report.matched,
        report.observations,
    ));

    let list = |actions: &[String]| {
        if actions.is_empty() {
            return "none".to_string();
        }
        actions
            .iter()
            .take(20)
            .map(|a| md_inline_code(a, 50))
            .collect::<Vec<_>>()
            .join(", ")
    };
    out.push_str(&format!(
        "- Covered actions ({}/{}): {}\n",
        report.covered_actions.len(),
        report.declared_actions.len(),
        list(&report.covered_actions)
    ));
    for (actions, what) in [
        (&report.inferred_actions, "Inferred actions, never observed"),
        (&report.simulated_actions, "Actions simulated by the test"),
    ] {
        if !actions.is_empty() {
            out.push_str(&format!(
                "- {what} ({}): {}\n",
                actions.len(),
                list(actions)
            ));
        }
    }

    if !report.message.is_empty() {
        out.push_str(&format!("- Summary: {}\n", md_prose(&report.message, 260)));
    }

    if !report.behavior.is_empty() {
        let trace_summary = format_behavior_chain(&report.behavior);
        out.push_str(&format!("- Trace: {}\n", md_prose(&trace_summary, 280)));
    }

    if let Some(diag) = &report.diagnostics {
        append_formal_diagnostics_md(&mut out, diag);
    }

    out
}

fn format_behavior_chain(behavior: &[FormalBehaviorStep]) -> String {
    behavior
        .iter()
        .map(|b| {
            if b.index == 1 && b.action.is_none() && !b.stutter {
                "Init".to_string()
            } else if b.stutter {
                "stutter".to_string()
            } else {
                let name = b
                    .action_label
                    .as_deref()
                    .or(b.action.as_deref())
                    .unwrap_or("step");
                if b.inferred || b.observation_index.is_none() {
                    format!("{name} [hidden]")
                } else if b.simulated {
                    format!("{name} [simulated]")
                } else {
                    name.to_string()
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

fn append_formal_diagnostics_md(out: &mut String, diag: &FormalDiagnostics) {
    if let Some(inv) = &diag.invariant_name {
        out.push_str(&format!(
            "- Violated invariant: {}\n",
            md_inline_code(inv, 80)
        ));
    }
    if diag.failed_observation_index.is_some() || diag.step_index.is_some() {
        let mut parts = Vec::new();
        if let Some(obs) = diag.failed_observation_index {
            parts.push(format!("observation #{obs}"));
        }
        if let Some(step) = diag.step_index {
            let name = diag
                .step_name
                .as_deref()
                .map(|n| format!(" ({})", md_prose(n, 60)))
                .unwrap_or_default();
            parts.push(format!("step {step}{name}"));
        }
        out.push_str(&format!("- Failure point: {}\n", parts.join(" · ")));
    }
    if !diag.nearest.is_empty() {
        out.push_str("- Nearest transitions:\n");
        for near in diag.nearest.iter().take(5) {
            let action = near
                .action
                .as_deref()
                .map(|a| md_inline_code(a, 60))
                .unwrap_or_else(|| "`(state)`".to_string());
            let diffs = near
                .differs
                .iter()
                .take(5)
                .map(|d| {
                    format!(
                        "{}: observed {}, expected {}",
                        md_inline_code(&d.var, 40),
                        md_inline_code(&d.observed.to_string(), 60),
                        md_inline_code(&d.expected.to_string(), 60),
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            out.push_str(&format!("  - {action}: {diffs}\n"));
        }
    }
    if !diag.enabled.is_empty() {
        let enabled_list = diag
            .enabled
            .iter()
            .take(8)
            .map(|e| md_inline_code(&e.action, 60))
            .collect::<Vec<_>>()
            .join(", ");
        let more = if diag.enabled_more > 0 {
            format!(" (+{} more)", diag.enabled_more)
        } else {
            String::new()
        };
        out.push_str(&format!("- Enabled actions: {enabled_list}{more}\n"));
    }
    for hint in diag.hints.iter().take(3) {
        out.push_str(&format!("- Hint: {}\n", md_prose(hint, 200)));
    }
}

fn render_markdown(index: &ReplayIndex, loaded: &[LoadedExecution]) -> String {
    let char_len = |s: &str| s.chars().count();
    let title = format!(
        "**Replay · {}** ({}) → {}\n",
        md_prose(&index.title, 200),
        md_inline_code(&index.id, 120),
        md_inline_code(&index.verdict, 40),
    );
    let mut md = format!(
        "{title}\n{} · {}\n",
        md_inline_code(index.command.as_str(), 20),
        md_prose(&index.source, 200),
    );
    for notice in &index.notices {
        md.push_str(&format!("\n> {}\n", md_prose(notice, 400)));
    }
    md.push('\n');
    for (exec, item) in index.executions.iter().zip(loaded) {
        let sha_part = exec
            .sha
            .as_deref()
            .map(|s| format!(" {}", md_inline_code(short_sha(s), 40)))
            .unwrap_or_default();
        let formal_part = item
            .formal
            .as_ref()
            .map(|f| {
                format!(
                    " [TLA+: {}]",
                    md_inline_code(formal_status_str(f.status), 20)
                )
            })
            .unwrap_or_default();
        let cause_part = exec
            .cause
            .as_deref()
            .map(|c| format!(" (cause: {})", md_inline_code(c, 20)))
            .unwrap_or_default();
        md.push_str(&format!(
            "- {}{sha_part}: {}{cause_part} in {}{formal_part}. {}\n",
            md_prose(&exec.label, 40),
            md_prose(&exec.outcome, 40),
            format_duration_ms(exec.duration_ms),
            md_prose(&exec.summary, 240),
        ));
    }

    // First execution per `(side, normalized_outcome)` tells the full story
    // (including the anomalous run on a `Flaky` verdict).
    let mut seen = BTreeSet::new();
    let selected: Vec<usize> = (0..index.executions.len())
        .filter(|&i| {
            let e = &index.executions[i];
            seen.insert((e.side.to_ascii_lowercase(), e.outcome.to_ascii_lowercase()))
        })
        .collect();

    let is_non_match = |l: &Value| l["verdict"] != "match";
    let step_key = |l: &Value| (l["step"].as_u64(), l["name"].as_str().map(str::to_string));
    let decisive: BTreeSet<_> = selected
        .iter()
        .flat_map(|&i| &loaded[i].steps)
        .filter(|l| is_non_match(l))
        .map(step_key)
        .collect();

    let collect_details =
        |round: usize, remaining: &mut usize, detail_budget: &mut usize, omitted: &mut usize| {
            let mut buf = String::new();
            for &i in &selected {
                for line in &loaded[i].steps {
                    let bucket = match (is_non_match(line), decisive.contains(&step_key(line))) {
                        (true, _) => 0,
                        (false, true) => 1,
                        (false, false) if line["role"] == "proof" => 2,
                        (false, false) => continue,
                    };
                    if bucket != round {
                        continue;
                    }
                    let block = render_step_detail(&index.executions[i].label, line);
                    let n = char_len(&block);
                    if n > *remaining || n > *detail_budget {
                        *omitted += 1;
                    } else {
                        *remaining -= n;
                        *detail_budget -= n;
                        buf.push_str(&block);
                    }
                }
            }
            buf
        };

    // Reserve footer margin for truncation notices.
    let mut remaining = MAX_MARKDOWN_CHARS.saturating_sub(char_len(&md) + 600);
    let mut detail_budget = MAX_DETAIL_CHARS;
    let mut omitted_details = 0usize;
    let mut omitted_tables = 0usize;
    let mut omitted_formal = 0usize;

    // Prioritize formal sections for non-conforming runs first, then conforming runs.
    let mut formal_sections = String::new();
    for pass_non_conforming in [true, false] {
        for &i in &selected {
            let Some(rep) = &loaded[i].formal else {
                continue;
            };
            let is_fail = rep.status != FormalStatus::Conforms;
            if is_fail != pass_non_conforming {
                continue;
            }
            let section = render_formal_section(&index.executions[i].label, rep);
            let n = char_len(&section);
            if n > remaining {
                omitted_formal += 1;
            } else {
                remaining -= n;
                formal_sections.push_str(&section);
            }
        }
    }

    // Reserve space for decisive details (failing steps + counterpart on the other side)
    // before spending remaining budget on tables and secondary proof steps.
    let mut details = collect_details(0, &mut remaining, &mut detail_budget, &mut omitted_details);
    details.push_str(&collect_details(
        1,
        &mut remaining,
        &mut detail_budget,
        &mut omitted_details,
    ));

    md.push_str(&formal_sections);

    for &i in &selected {
        let exec = &index.executions[i];
        let body = if loaded[i].steps.is_empty() {
            format!(
                "No steps ran: {}\n",
                md_prose(
                    if exec.summary.is_empty() {
                        "no summary"
                    } else {
                        &exec.summary
                    },
                    240
                )
            )
        } else {
            render_steps_table(index, &loaded[i].steps)
        };
        let section = format!("\n**{}**\n\n{body}", md_prose(&exec.label, 40));
        let n = char_len(&section);
        if n > remaining {
            omitted_tables += 1;
        } else {
            remaining -= n;
            md.push_str(&section);
        }
    }

    details.push_str(&collect_details(
        2,
        &mut remaining,
        &mut detail_budget,
        &mut omitted_details,
    ));

    if !details.is_empty() {
        md.push('\n');
        md.push_str(&details);
    }
    if omitted_formal > 0 {
        md.push_str(&format!(
            "\n{omitted_formal} formal trace section(s) omitted for length; see `{HTML_FILE}`.\n"
        ));
    }
    if omitted_tables > 0 {
        md.push_str(&format!(
            "\n{omitted_tables} execution table(s) omitted for length; see `{HTML_FILE}`.\n"
        ));
    }
    if omitted_details > 0 {
        md.push_str(&format!(
            "\n{omitted_details} step detail(s) omitted for length; see `{HTML_FILE}`.\n"
        ));
    }

    // Hard safety net: if an index had hundreds of executions/notices in the header,
    // fall back to title + pointer so we never exceed `MAX_MARKDOWN_CHARS`.
    if char_len(&md) > MAX_MARKDOWN_CHARS {
        return format!(
            "{title}\nReplay summary exceeded the {MAX_MARKDOWN_CHARS}-character Markdown limit; see `{HTML_FILE}`.\n"
        );
    }
    md
}

// -----------------------------------------------------------------------------
// Unit tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn html_template_has_strict_csp_placeholders_and_no_forbidden_patterns() {
        assert_eq!(HTML_TEMPLATE.matches(TITLE_PLACEHOLDER).count(), 1);
        assert_eq!(HTML_TEMPLATE.matches(DATA_PLACEHOLDER).count(), 1);
        assert!(HTML_TEMPLATE.find(TITLE_PLACEHOLDER) < HTML_TEMPLATE.find(DATA_PLACEHOLDER));
        assert!(HTML_TEMPLATE.contains("Content-Security-Policy"));
        assert!(HTML_TEMPLATE.contains("default-src 'none'"));
        assert!(HTML_TEMPLATE.contains("style-src 'unsafe-inline'"));
        assert!(HTML_TEMPLATE.contains("script-src 'unsafe-inline'"));

        for forbidden in [
            "http://",
            "https://",
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
            "new Function(",
        ] {
            assert!(
                !HTML_TEMPLATE.contains(forbidden),
                "replay.html contains forbidden pattern '{forbidden}'"
            );
        }
    }

    #[test]
    fn github_artifacts_bootstrap_img_is_safe_and_runs_once() {
        assert_eq!(HTML_TEMPLATE.matches("<img").count(), 1);
        let img_start = HTML_TEMPLATE.find("<img").expect("bootstrap img");
        let img_tag =
            &HTML_TEMPLATE[img_start..img_start + HTML_TEMPLATE[img_start..].find('>').unwrap()];
        assert!(img_tag.contains("src=\"data:,\""));
        assert!(img_tag.contains("hidden"));
        assert!(img_tag.contains("onerror=\"if(!window.__anabasisReplay)"));
        assert!(img_tag.contains("script:not([type])"));
        assert!(
            HTML_TEMPLATE.rfind("</script>") < Some(img_start),
            "bootstrap img must come after the main script tag"
        );
    }

    #[test]
    fn relative_evidence_path_helper_filters_outside_and_wrong_names() {
        let dir = Path::new("/tmp/anabasis/ev-1");
        assert_eq!(
            relative_evidence_path(&dir.join("before-1/steps.jsonl"), dir, "steps.jsonl"),
            Some("before-1/steps.jsonl".to_string())
        );
        assert_eq!(
            relative_evidence_path(&dir.join("before-1/formal.json"), dir, "formal.json"),
            Some("before-1/formal.json".to_string())
        );
        assert_eq!(
            relative_evidence_path(&dir.join("before-1/env.txt"), dir, "steps.jsonl"),
            None
        );
        assert_eq!(
            relative_evidence_path(Path::new("/other/before-1/steps.jsonl"), dir, "steps.jsonl"),
            None
        );
    }

    #[test]
    fn duration_and_short_sha_formatting() {
        assert_eq!(format_duration_ms(0), "0 ms");
        assert_eq!(format_duration_ms(999), "999 ms");
        assert_eq!(format_duration_ms(12_345), "12.3 s");
        assert_eq!(short_sha("0123456789abcdef"), "012345678");
        assert_eq!(short_sha("short"), "short");
        assert_eq!(short_sha("not-hex-value-1234"), "not-hex-value-1234");
    }

    #[test]
    fn embedded_json_escaping_blocks_script_close_and_comments() {
        let raw = serde_json::to_string(&json!({
            "payload": "</script><!--<img onerror=1>&\u{2028}\u{2029}"
        }))
        .unwrap();
        let escaped = escape_embedded_json(&raw);
        assert!(!escaped.contains("</script>"));
        assert!(!escaped.contains("<!--"));
        assert!(!escaped.contains('<'));
        assert!(!escaped.contains('>'));
        assert!(!escaped.contains('&'));
        assert!(!escaped.contains('\u{2028}'));
        assert!(!escaped.contains('\u{2029}'));
        let parsed: Value = serde_json::from_str(&escaped).unwrap();
        assert_eq!(
            parsed["payload"],
            "</script><!--<img onerror=1>&\u{2028}\u{2029}"
        );
    }
}
