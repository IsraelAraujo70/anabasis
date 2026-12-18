//! Proof-Carrying PR Bundle (`anabasis pr-proof`): compiles, SHA-256 hashes
//! (tamper-evident), audits for leaked secrets, and verifies a portable PR
//! verification bundle (`pr-proof.json` + GitHub-safe `pr-proof.md`).
//!
//! Aggregates evidence from:
//! - `suite.json` (+ optional `baseline_suite.json` for per-model TLA+ formal
//!   coverage deltas, newly covered/lost actions, and `--no-formal-regression`
//!   enforcement),
//! - one or more `pair.json` bugfix pairs,
//! - one or more `mutant.json` single-mutant runs,
//! - one or more `mutant_suite.json` formal mutation score reports,
//! - an optional `explore.json` state-space exploration summary,
//! - and referenced `replay.html` / `replay.md` files (with strict
//!   anti-traversal and anti-symlink containment inside each evidence folder).
//!
//! Security & integrity invariants:
//! - Every collected input file and referenced replay file is SHA-256 hashed
//!   into `manifest` and scanned by `redaction_audit` for unredacted JWTs,
//!   PEM private keys, and unredacted `Authorization: Bearer` tokens.
//! - `bundle_sha256` covers the canonical JSON payload (all fields except
//!   `bundle_sha256`), so [`verify_pr_proof`] detects any modification to
//!   `pr-proof.json` or to any file listed in `manifest`.
//! - `pr-proof.md` passes all dynamic text through [`crate::redact`], sanitizes
//!   `@mentions`, `#refs`, HTML, table pipes (`|`), URLs, and code fences, and
//!   enforces a hard `<= 60_000`-character ceiling.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::formal::{WitnessStatus, WitnessStep};
use crate::mutant::MutantVerdict;
use crate::mutant_suite::{
    self, CleanStatus, MutantSuiteOutput, MutantSuiteScores, MutantSuiteVerdict,
};
use crate::pair::PairVerdict;
use crate::redact;
use crate::runner::{FormalSummary, Outcome};
use crate::suite::{FormalModelCoverage, SuiteOutput, SuiteStatus};

/// Schema format version written to `pr-proof.json`.
pub const FORMAT_VERSION: u32 = 1;

/// Default filename for the signed JSON proof bundle.
pub const JSON_FILE: &str = "pr-proof.json";

/// Default filename for the GitHub PR comment / Step Summary Markdown report.
pub const MARKDOWN_FILE: &str = "pr-proof.md";

/// Hard character ceiling for `pr-proof.md` (below GitHub's 65,536-char comment limit).
pub const MAX_PR_PROOF_MARKDOWN_CHARS: usize = 60_000;

/// Maximum evidence or replay file size accepted for hashing and auditing (64 MiB).
const MAX_EVIDENCE_FILE_BYTES: u64 = 64 << 20;

/// Maximum number of individual redaction findings retained in JSON output.
const MAX_STORED_AUDIT_FINDINGS: usize = 200;

/// Zero-width space inserted to neutralize GitHub auto-links (`@user`, `#123`, `://`, `www.`).
const ZERO_WIDTH_SPACE: char = '\u{200B}';

static WWW_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(www)\.").expect("static regex"));

/// Unredacted JWT pattern (header.payload.signature starting with `eyJ`).
static AUDIT_JWT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"eyJ[A-Za-z0-9_-]{5,}\.eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{6,}")
        .expect("static regex")
});

/// PEM private key header pattern.
static AUDIT_PEM_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----BEGIN [^\r\n]*PRIVATE KEY-----").expect("static regex"));

/// `Authorization: Bearer <token>` pattern (covers HTTP header, JSON, and escaped JSON forms).
static AUDIT_BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)\bauthorization\s*(?:\\?["'])?\s*:\s*(?:\\?["'])?\s*bearer\s+([^\s"'\\,;}\]]+)"#,
    )
    .expect("static regex")
});

// -----------------------------------------------------------------------------
// Public options, statuses, and output bundle schema
// -----------------------------------------------------------------------------

/// Inputs and policy flags controlling [`build_pr_proof`].
#[derive(Debug, Clone, Default)]
pub struct PrProofOptions {
    /// Path to `suite.json`.
    pub suite: Option<PathBuf>,
    /// Optional baseline `suite.json` used to compute per-model TLA+ coverage deltas.
    pub baseline_suite: Option<PathBuf>,
    /// Paths to one or more `pair.json` files.
    pub pairs: Vec<PathBuf>,
    /// Paths to one or more `mutant.json` files.
    pub mutants: Vec<PathBuf>,
    /// Paths to one or more `mutant_suite.json` files.
    pub mutant_suites: Vec<PathBuf>,
    /// Optional path to `explore.json`.
    pub explore: Option<PathBuf>,
    /// Explicit commit SHA; when omitted, attempts `git rev-parse HEAD`.
    pub sha: Option<String>,
    /// Optional human-readable PR or bundle title.
    pub title: Option<String>,
    /// Output directory where `pr-proof.json` and `pr-proof.md` are written.
    pub out_dir: PathBuf,
    /// When `true`, any formal TLA+ coverage regression against `baseline_suite`
    /// fails the bundle (`PrProofStatus::Failed`, exit `1`).
    pub no_formal_regression: bool,
}

/// Overall verdict of a Proof-Carrying PR Bundle.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrProofStatus {
    /// Every included verification layer passed and redaction audit is clean.
    Verified,
    /// At least one behavioral check failed or formal coverage regressed under
    /// `--no-formal-regression`.
    Failed,
    /// Unredacted secret material (JWT, PEM private key, Bearer token) was found
    /// in collected evidence artifacts.
    FailedAudit,
    /// At least one evidence layer was inconclusive or incomplete (`NotRun`),
    /// with no behavioral or audit failures.
    Inconclusive,
}

impl PrProofStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Failed => "failed",
            Self::FailedAudit => "failed_audit",
            Self::Inconclusive => "inconclusive",
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Verified => "VERIFIED",
            Self::Failed => "FAILED",
            Self::FailedAudit => "FAILED (AUDIT)",
            Self::Inconclusive => "INCONCLUSIVE",
        }
    }

    pub fn exit_code(self) -> u8 {
        match self {
            Self::Verified => EXIT_OK,
            Self::Failed | Self::FailedAudit => EXIT_FAIL,
            Self::Inconclusive => EXIT_INCONCLUSIVE,
        }
    }
}

/// Verdict of an individual verification layer inside [`PrProofBundle`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LayerStatus {
    Pass,
    FindingsReported,
    Fail,
    Inconclusive,
}

impl LayerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "Pass",
            Self::FindingsReported => "FindingsReported",
            Self::Fail => "Fail",
            Self::Inconclusive => "Inconclusive",
        }
    }
}

/// Kind of artifact recorded in [`PrProofBundle::manifest`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Suite,
    BaselineSuite,
    Pair,
    Mutant,
    MutantSuite,
    Explore,
    ReplayHtml,
    ReplayMd,
}

impl EvidenceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Suite => "suite",
            Self::BaselineSuite => "baseline_suite",
            Self::Pair => "pair",
            Self::Mutant => "mutant",
            Self::MutantSuite => "mutant_suite",
            Self::Explore => "explore",
            Self::ReplayHtml => "replay_html",
            Self::ReplayMd => "replay_md",
        }
    }
}

/// SHA-256 digest record for one collected input or replay artifact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EvidenceDigest {
    pub kind: EvidenceKind,
    /// Portable forward-slash path relative to the bundle directory when on the
    /// same root, or canonical path otherwise.
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

/// Secret leak category detected by [`RedactionAudit`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AuditRule {
    UnredactedJwt,
    PemPrivateKey,
    AuthorizationBearer,
}

impl AuditRule {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnredactedJwt => "unredacted_jwt",
            Self::PemPrivateKey => "pem_private_key",
            Self::AuthorizationBearer => "authorization_bearer",
        }
    }
}

/// Metadata for one unredacted secret finding (never echoes the secret value).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactionFinding {
    pub path: String,
    pub rule: AuditRule,
    pub line: usize,
}

/// Automatic secret-leak audit across all files in [`PrProofBundle::manifest`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RedactionAudit {
    pub clean: bool,
    pub files_scanned: usize,
    pub findings_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<RedactionFinding>,
}

/// Aggregated summary of `suite.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuiteSummary {
    pub status: LayerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub flaky: usize,
    pub inconclusive: usize,
    pub not_run: usize,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_specs: Vec<String>,
}

/// Compact summary of one uncovered TLA+ action and its optional minimal witness.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RemainingWitness {
    pub action: String,
    pub status: WitnessStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub witness_path: Option<String>,
}

/// Per-model TLA+ formal action coverage summary and baseline delta.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalModelDelta {
    pub spec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_covered: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_total: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_pct: Option<f64>,
    pub current_covered: usize,
    pub current_total: usize,
    pub current_pct: f64,
    /// Percentage-point delta (`current_pct - baseline_pct`), rounded to 0.1 pp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_pp: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub newly_covered_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost_actions: Vec<String>,
    pub remaining_uncovered: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remaining_witnesses: Vec<RemainingWitness>,
    pub regressed: bool,
}

/// Aggregated TLA+ formal coverage delta section across all models in `suite.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FormalCoverageSection {
    pub status: LayerStatus,
    pub has_baseline: bool,
    pub no_formal_regression: bool,
    pub any_regression: bool,
    pub models: Vec<FormalModelDelta>,
}

/// Compact summary of one `pair.json` evidence file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairSummary {
    pub spec_id: String,
    pub title: String,
    pub before_sha: String,
    pub after_sha: String,
    pub verdict: PairVerdict,
    pub status: LayerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<String>,
}

/// Compact summary of one `mutant.json` evidence file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MutantSummary {
    pub spec_id: String,
    pub title: String,
    pub sha: String,
    pub patch_hash: String,
    pub verdict: MutantVerdict,
    pub status: LayerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<String>,
}

/// Compact summary of one `mutant_suite.json` Formal Mutation Score report.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MutantSuiteSummary {
    pub spec_id: String,
    pub title: String,
    pub sha: String,
    pub has_formal: bool,
    pub clean_status: CleanStatus,
    pub verdict: MutantSuiteVerdict,
    pub status: LayerStatus,
    pub scores: MutantSuiteScores,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_formal_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gate_failures: Vec<String>,
}

/// Normalized shrunk reproduction entry from `explore.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExploreShrunkRepro {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invariant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steps: Option<usize>,
}

/// Aggregated summary of `explore.json` (compatible with Slice 12 contract).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ExploreSummary {
    pub spec: String,
    pub iterations: u64,
    pub unique_states: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_pct: Option<f64>,
    pub bugs_found: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shrunk_repros: Vec<ExploreShrunkRepro>,
    pub status: LayerStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<String>,
}

/// Relative link to a verified `replay.html` (and optional sibling `replay.md`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplayLink {
    pub label: String,
    pub source_kind: EvidenceKind,
    pub html_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub md_path: Option<String>,
}

/// Signed, tamper-evident Proof-Carrying PR Bundle written to `pr-proof.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PrProofBundle {
    pub format_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    pub overall_status: PrProofStatus,
    pub exit_code: u8,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failure_reasons: Vec<String>,
    pub redaction_audit: RedactionAudit,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suite: Option<SuiteSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal_coverage: Option<FormalCoverageSection>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pairs: Vec<PairSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mutants: Vec<MutantSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mutant_suites: Vec<MutantSuiteSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explore: Option<ExploreSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub replays: Vec<ReplayLink>,
    pub manifest: Vec<EvidenceDigest>,
    pub bundle_sha256: String,
    /// On-disk path to `pr-proof.json` (not serialized into the signed JSON).
    #[serde(skip)]
    pub json_path: PathBuf,
    /// On-disk path to `pr-proof.md` (not serialized into the signed JSON).
    #[serde(skip)]
    pub markdown_path: PathBuf,
}

impl PrProofBundle {
    pub fn exit_code(&self) -> u8 {
        self.overall_status.exit_code()
    }

    /// Renders `pr-proof.md` ready for a GitHub PR comment or `$GITHUB_STEP_SUMMARY`.
    ///
    /// Sanitizes all dynamic text against Markdown/HTML/mention/ref/pipe/fence
    /// injection through [`crate::redact`] and enforces a strict ceiling of
    /// [`MAX_PR_PROOF_MARKDOWN_CHARS`] characters.
    pub fn render_markdown(&self) -> String {
        render_bundle_markdown(self)
    }
}

/// Result of [`verify_pr_proof`] checking `bundle_sha256`, every file digest in
/// `manifest`, and the secret redaction audit.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrProofVerification {
    pub valid: bool,
    pub bundle_path: PathBuf,
    pub overall_status: PrProofStatus,
    pub bundle_hash_valid: bool,
    pub expected_bundle_sha256: String,
    pub actual_bundle_sha256: String,
    pub manifest_checked: usize,
    pub manifest_valid: bool,
    pub audit_clean: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub errors: Vec<String>,
}

impl PrProofVerification {
    pub fn exit_code(&self) -> u8 {
        if self.valid { EXIT_OK } else { EXIT_FAIL }
    }
}

// -----------------------------------------------------------------------------
// Tolerant deserialization schemas for evidence inputs
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
struct PairRunInput {
    #[allow(dead_code)]
    #[serde(default)]
    outcome: Option<Outcome>,
    #[allow(dead_code)]
    #[serde(default)]
    formal: Option<FormalSummary>,
}

#[derive(Debug, Clone, Deserialize)]
struct PairEvidenceInput {
    spec_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    before_sha: String,
    #[serde(default)]
    after_sha: String,
    verdict: PairVerdict,
    #[serde(default)]
    replay: Option<PathBuf>,
    #[allow(dead_code)]
    #[serde(default)]
    runs: Vec<PairRunInput>,
}

#[derive(Debug, Clone, Deserialize)]
struct MutantPatchInput {
    #[serde(default)]
    hash: String,
}

#[derive(Debug, Clone, Deserialize)]
struct MutantEvidenceInput {
    spec_id: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    sha: String,
    #[serde(default)]
    mutant: Option<MutantPatchInput>,
    verdict: MutantVerdict,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    replay: Option<PathBuf>,
    #[allow(dead_code)]
    #[serde(default)]
    runs: Vec<PairRunInput>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum ExploreReproInput {
    PathOnly(String),
    Structured {
        #[serde(default)]
        id: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        invariant: Option<String>,
        #[serde(default)]
        steps: Option<usize>,
    },
}

#[derive(Debug, Clone, Deserialize)]
struct ExploreEvidenceInput {
    spec: String,
    #[serde(default)]
    iterations: u64,
    #[serde(default)]
    unique_states: u64,
    #[serde(default)]
    coverage_pct: Option<f64>,
    #[serde(default)]
    bugs_found: usize,
    #[serde(default)]
    shrunk_repros: Vec<ExploreReproInput>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    replay: Option<PathBuf>,
}

// -----------------------------------------------------------------------------
// Public entry points: `build_pr_proof` & `verify_pr_proof`
// -----------------------------------------------------------------------------

/// Compiles, SHA-256 signs, audits for secret leaks, and writes `pr-proof.json`
/// and `pr-proof.md` into `opts.out_dir`.
pub fn build_pr_proof(opts: &PrProofOptions) -> Result<PrProofBundle> {
    validate_options(opts)?;

    std::fs::create_dir_all(&opts.out_dir).with_context(|| {
        format!(
            "failed to create pr-proof output directory '{}'",
            opts.out_dir.display()
        )
    })?;
    let out_sym = std::fs::symlink_metadata(&opts.out_dir).with_context(|| {
        format!(
            "failed to inspect pr-proof output directory '{}'",
            opts.out_dir.display()
        )
    })?;
    if out_sym.file_type().is_symlink() || !out_sym.is_dir() {
        bail!(
            "refusing pr-proof output directory '{}': must be a non-symlink directory",
            opts.out_dir.display()
        );
    }
    let out_canon = opts.out_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize pr-proof output directory '{}'",
            opts.out_dir.display()
        )
    })?;

    let mut collector = ArtifactCollector::new(out_canon.clone());
    let mut replays: Vec<ReplayLink> = Vec::new();
    let mut layer_statuses: Vec<LayerStatus> = Vec::new();
    let mut failure_reasons: Vec<String> = Vec::new();

    // 1. Suite (+ optional baseline suite & formal coverage delta)
    let mut suite_summary: Option<SuiteSummary> = None;
    let mut formal_coverage_section: Option<FormalCoverageSection> = None;

    if let Some(suite_path) = &opts.suite {
        let loaded = collector.read_input_file(EvidenceKind::Suite, suite_path)?;
        let parsed: SuiteOutput = serde_json::from_slice(&loaded.bytes).with_context(|| {
            format!(
                "invalid suite.json at '{}'",
                loaded.canonical_path.display()
            )
        })?;

        let suite_dir = loaded
            .canonical_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        for item in &parsed.items {
            if let Some(rel) = &item.replay
                && let Some(link) = collector.collect_referenced_replay(
                    suite_dir,
                    Path::new(rel),
                    EvidenceKind::Suite,
                    &item.id,
                )?
            {
                replays.push(link);
            }
        }

        let summary = summarize_suite(&parsed);
        match summary.status {
            LayerStatus::Fail => failure_reasons.push(format!(
                "suite failed: {} failed, {} flaky out of {} spec(s)",
                summary.failed, summary.flaky, summary.total
            )),
            LayerStatus::Inconclusive => failure_reasons.push(format!(
                "suite inconclusive: {} inconclusive, {} not run out of {} spec(s)",
                summary.inconclusive, summary.not_run, summary.total
            )),
            LayerStatus::Pass | LayerStatus::FindingsReported => {}
        }
        layer_statuses.push(summary.status);
        suite_summary = Some(summary);

        let baseline_parsed = match &opts.baseline_suite {
            Some(base_path) => {
                let base_loaded =
                    collector.read_input_file(EvidenceKind::BaselineSuite, base_path)?;
                let base_suite: SuiteOutput = serde_json::from_slice(&base_loaded.bytes)
                    .with_context(|| {
                        format!(
                            "invalid baseline suite.json at '{}'",
                            base_loaded.canonical_path.display()
                        )
                    })?;
                Some(base_suite)
            }
            None => None,
        };

        let models = compute_formal_coverage_deltas(
            &parsed.formal_coverage,
            baseline_parsed
                .as_ref()
                .map(|b| b.formal_coverage.as_slice()),
        );
        if !models.is_empty() || baseline_parsed.is_some() {
            let any_regression = models.iter().any(|m| m.regressed);
            let status = if opts.no_formal_regression && any_regression {
                for reg in models.iter().filter(|m| m.regressed) {
                    let delta_desc = reg
                        .delta_pp
                        .map(|d| format!(" ({d:+.1} pp)"))
                        .unwrap_or_default();
                    let lost_desc = if reg.lost_actions.is_empty() {
                        String::new()
                    } else {
                        format!("; lost actions: {}", reg.lost_actions.join(", "))
                    };
                    failure_reasons.push(format!(
                        "formal coverage regression in '{}'{delta_desc}{lost_desc}",
                        reg.spec
                    ));
                }
                LayerStatus::Fail
            } else {
                LayerStatus::Pass
            };
            layer_statuses.push(status);
            formal_coverage_section = Some(FormalCoverageSection {
                status,
                has_baseline: baseline_parsed.is_some(),
                no_formal_regression: opts.no_formal_regression,
                any_regression,
                models,
            });
        }
    }

    // 2. Pair evidence files
    let mut pairs = Vec::with_capacity(opts.pairs.len());
    for pair_path in &opts.pairs {
        let loaded = collector.read_input_file(EvidenceKind::Pair, pair_path)?;
        let parsed: PairEvidenceInput =
            serde_json::from_slice(&loaded.bytes).with_context(|| {
                format!("invalid pair.json at '{}'", loaded.canonical_path.display())
            })?;
        let ev_dir = loaded
            .canonical_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let replay_link = match &parsed.replay {
            Some(p) => collector.collect_referenced_replay(
                ev_dir,
                p,
                EvidenceKind::Pair,
                &parsed.spec_id,
            )?,
            None => None,
        };
        let replay_html = replay_link.as_ref().map(|l| l.html_path.clone());
        if let Some(link) = replay_link {
            replays.push(link);
        }

        let status = pair_verdict_status(parsed.verdict);
        match status {
            LayerStatus::Fail => failure_reasons.push(format!(
                "pair '{}' failed with verdict {}",
                parsed.spec_id,
                parsed.verdict.as_str()
            )),
            LayerStatus::Inconclusive => {
                failure_reasons.push(format!("pair '{}' is inconclusive", parsed.spec_id))
            }
            LayerStatus::Pass | LayerStatus::FindingsReported => {}
        }
        layer_statuses.push(status);
        pairs.push(PairSummary {
            spec_id: redact::text(&parsed.spec_id, &[]),
            title: redact::text(&parsed.title, &[]),
            before_sha: redact::text(&parsed.before_sha, &[]),
            after_sha: redact::text(&parsed.after_sha, &[]),
            verdict: parsed.verdict,
            status,
            replay: replay_html,
        });
    }

    // 3. Single mutant evidence files
    let mut mutants = Vec::with_capacity(opts.mutants.len());
    for mutant_path in &opts.mutants {
        let loaded = collector.read_input_file(EvidenceKind::Mutant, mutant_path)?;
        let parsed: MutantEvidenceInput =
            serde_json::from_slice(&loaded.bytes).with_context(|| {
                format!(
                    "invalid mutant.json at '{}'",
                    loaded.canonical_path.display()
                )
            })?;
        let ev_dir = loaded
            .canonical_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let replay_link = match &parsed.replay {
            Some(p) => collector.collect_referenced_replay(
                ev_dir,
                p,
                EvidenceKind::Mutant,
                &parsed.spec_id,
            )?,
            None => None,
        };
        let replay_html = replay_link.as_ref().map(|l| l.html_path.clone());
        if let Some(link) = replay_link {
            replays.push(link);
        }

        let status = mutant_verdict_status(parsed.verdict);
        match status {
            LayerStatus::Fail => failure_reasons.push(format!(
                "mutant '{}' failed with verdict {}",
                parsed.spec_id,
                parsed.verdict.as_str()
            )),
            LayerStatus::Inconclusive => {
                failure_reasons.push(format!("mutant '{}' is inconclusive", parsed.spec_id))
            }
            LayerStatus::Pass | LayerStatus::FindingsReported => {}
        }
        layer_statuses.push(status);
        mutants.push(MutantSummary {
            spec_id: redact::text(&parsed.spec_id, &[]),
            title: redact::text(&parsed.title, &[]),
            sha: redact::text(&parsed.sha, &[]),
            patch_hash: redact::text(
                parsed
                    .mutant
                    .as_ref()
                    .map(|m| m.hash.as_str())
                    .unwrap_or_default(),
                &[],
            ),
            verdict: parsed.verdict,
            status,
            reason: parsed.reason.as_deref().map(|r| redact::text(r, &[])),
            replay: replay_html,
        });
    }

    // 4. Mutant suite (Formal Mutation Score) files
    let mut mutant_suites = Vec::with_capacity(opts.mutant_suites.len());
    for ms_path in &opts.mutant_suites {
        let loaded = collector.read_input_file(EvidenceKind::MutantSuite, ms_path)?;
        let parsed: MutantSuiteOutput =
            serde_json::from_slice(&loaded.bytes).with_context(|| {
                format!(
                    "invalid mutant_suite.json at '{}'",
                    loaded.canonical_path.display()
                )
            })?;
        let (effective_verdict, status, combined_gates) = evaluate_mutant_suite_layer(&parsed);
        match status {
            LayerStatus::Fail => failure_reasons.push(format!(
                "mutant-suite '{}' failed ({}, combined {:.2}%, formal {:.2}%, survived {})",
                parsed.spec_id,
                effective_verdict.as_str(),
                parsed.scores.combined_score_pct,
                parsed.scores.formal_score_pct,
                parsed.scores.survived,
            )),
            LayerStatus::Inconclusive => failure_reasons.push(format!(
                "mutant-suite '{}' is inconclusive ({} inconclusive, {} not run)",
                parsed.spec_id, parsed.scores.inconclusive, parsed.scores.not_run
            )),
            LayerStatus::Pass | LayerStatus::FindingsReported => {}
        }
        layer_statuses.push(status);
        mutant_suites.push(MutantSuiteSummary {
            spec_id: redact::text(&parsed.spec_id, &[]),
            title: redact::text(&parsed.title, &[]),
            sha: redact::text(&parsed.sha, &[]),
            has_formal: parsed.has_formal,
            clean_status: parsed.clean_status,
            verdict: effective_verdict,
            status,
            scores: parsed.scores,
            min_score: parsed.min_score,
            min_formal_score: parsed.min_formal_score,
            gate_failures: combined_gates
                .iter()
                .map(|g| redact::text(g, &[]))
                .collect(),
        });
    }

    // 5. Explore summary
    let mut explore_summary: Option<ExploreSummary> = None;
    if let Some(explore_path) = &opts.explore {
        let loaded = collector.read_input_file(EvidenceKind::Explore, explore_path)?;
        let parsed: ExploreEvidenceInput =
            serde_json::from_slice(&loaded.bytes).with_context(|| {
                format!(
                    "invalid explore.json at '{}'",
                    loaded.canonical_path.display()
                )
            })?;
        let ev_dir = loaded
            .canonical_path
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let replay_link = match &parsed.replay {
            Some(p) => collector.collect_referenced_replay(
                ev_dir,
                p,
                EvidenceKind::Explore,
                &parsed.spec,
            )?,
            None => None,
        };
        let replay_html = replay_link.as_ref().map(|l| l.html_path.clone());
        if let Some(link) = replay_link {
            replays.push(link);
        }

        let summary = summarize_explore(parsed, replay_html);
        match summary.status {
            LayerStatus::Fail => failure_reasons.push(format!(
                "explore '{}' reported {} open bug(s)",
                summary.spec, summary.bugs_found
            )),
            LayerStatus::Inconclusive => failure_reasons.push(format!(
                "explore '{}' is inconclusive or incomplete",
                summary.spec
            )),
            LayerStatus::Pass | LayerStatus::FindingsReported => {}
        }
        layer_statuses.push(summary.status);
        explore_summary = Some(summary);
    }

    // 6. Redaction audit across every collected file in manifest
    let (manifest, redaction_audit) = collector.finish();
    if !redaction_audit.clean {
        failure_reasons.push(format!(
            "redaction audit failed: {} unredacted secret finding(s) across {} scanned file(s)",
            redaction_audit.findings_count, redaction_audit.files_scanned
        ));
    }

    // 7. Combine statuses into global PrProofStatus
    let overall_status = combine_overall_status(&layer_statuses, redaction_audit.clean);
    let sha = resolve_commit_sha(opts.sha.as_deref());
    let title = opts
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| redact::text(t, &[]));

    let json_path = opts.out_dir.join(JSON_FILE);
    let markdown_path = opts.out_dir.join(MARKDOWN_FILE);
    ensure_destination_not_symlink(&json_path)?;
    ensure_destination_not_symlink(&markdown_path)?;

    let bundle = PrProofBundle {
        format_version: FORMAT_VERSION,
        title,
        sha: sha.map(|s| redact::text(&s, &[])),
        overall_status,
        exit_code: overall_status.exit_code(),
        failure_reasons: failure_reasons
            .iter()
            .map(|r| redact::text(r, &[]))
            .collect(),
        redaction_audit,
        suite: suite_summary,
        formal_coverage: formal_coverage_section,
        pairs,
        mutants,
        mutant_suites,
        explore: explore_summary,
        replays,
        manifest,
        bundle_sha256: String::new(),
        json_path: json_path.clone(),
        markdown_path: markdown_path.clone(),
    };

    // Pass full bundle through single-exit redaction before signing so `pr-proof.json`
    // matches the exact canonical JSON that `verify_pr_proof` will hash on disk.
    let raw_val =
        serde_json::to_value(&bundle).context("failed to convert pr-proof bundle to JSON")?;
    let mut safe_val = redact::value(&raw_val, &[]);
    let bundle_sha256 = compute_bundle_sha256_from_value(&safe_val)?;
    if let Value::Object(ref mut map) = safe_val {
        map.insert(
            "bundle_sha256".to_string(),
            Value::String(bundle_sha256.clone()),
        );
    }

    let mut final_bundle: PrProofBundle = serde_json::from_value(safe_val.clone())
        .context("failed to reconstruct redacted pr-proof bundle")?;
    final_bundle.json_path = json_path.clone();
    final_bundle.markdown_path = markdown_path.clone();

    let rendered_json =
        serde_json::to_string_pretty(&safe_val).context("failed to format pr-proof.json")?;
    let rendered_md = final_bundle.render_markdown();

    write_atomic(&json_path, &format!("{rendered_json}\n"))?;
    write_atomic(&markdown_path, &rendered_md)?;

    Ok(final_bundle)
}

/// Verifies a signed `pr-proof.json` bundle (or a directory containing `pr-proof.json`):
/// 1. Validates JSON structure and `format_version`.
/// 2. Recomputes canonical `bundle_sha256` (all fields except `bundle_sha256`) to
///    detect any tampering in `pr-proof.json`.
/// 3. Re-hashes every artifact in `manifest` (size + SHA-256) to detect any
///    tampering, deletion, or symlink swap on disk.
/// 4. Re-audits all manifest files for unredacted secrets and checks
///    `redaction_audit.clean` + `overall_status != FailedAudit`.
pub fn verify_pr_proof(path: &Path) -> Result<PrProofVerification> {
    let bundle_path = if path.is_dir() {
        path.join(JSON_FILE)
    } else {
        path.to_path_buf()
    };

    let meta = std::fs::metadata(&bundle_path).with_context(|| {
        format!(
            "pr-proof bundle '{}' is not accessible",
            bundle_path.display()
        )
    })?;
    if !meta.is_file() {
        bail!(
            "pr-proof bundle '{}' is not a regular file",
            bundle_path.display()
        );
    }
    if meta.len() > MAX_EVIDENCE_FILE_BYTES {
        bail!(
            "pr-proof bundle '{}' ({} bytes) exceeds limit of {MAX_EVIDENCE_FILE_BYTES} bytes",
            bundle_path.display(),
            meta.len()
        );
    }

    let raw_text = std::fs::read_to_string(&bundle_path)
        .with_context(|| format!("failed to read '{}'", bundle_path.display()))?;
    let raw_val: Value = serde_json::from_str(&raw_text)
        .with_context(|| format!("invalid JSON in '{}'", bundle_path.display()))?;
    let Some(obj) = raw_val.as_object() else {
        bail!(
            "pr-proof bundle '{}' must be a JSON object",
            bundle_path.display()
        );
    };

    let expected_bundle_sha256 = obj
        .get("bundle_sha256")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let actual_bundle_sha256 = compute_bundle_sha256_from_value(&raw_val)?;

    let bundle: PrProofBundle = serde_json::from_value(raw_val)
        .with_context(|| format!("invalid pr-proof schema in '{}'", bundle_path.display()))?;

    let mut errors = Vec::new();

    if bundle.format_version != FORMAT_VERSION {
        errors.push(format!(
            "unsupported format_version {} (expected {FORMAT_VERSION})",
            bundle.format_version
        ));
    }

    let bundle_hash_valid = is_valid_sha256_hex(&expected_bundle_sha256)
        && expected_bundle_sha256 == actual_bundle_sha256;
    if !bundle_hash_valid {
        errors.push(format!(
            "bundle_sha256 mismatch: declared '{}', computed '{}'",
            expected_bundle_sha256, actual_bundle_sha256
        ));
    }

    let bundle_dir = bundle_path
        .canonicalize()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .or_else(|| bundle_path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));

    let mut manifest_valid = true;
    let mut manifest_checked = 0usize;
    let mut live_audit_findings = 0usize;

    if bundle.manifest.is_empty() {
        manifest_valid = false;
        errors.push("manifest is empty: bundle carries no evidence digests".to_string());
    }

    for entry in &bundle.manifest {
        manifest_checked += 1;
        if !is_valid_sha256_hex(&entry.sha256) {
            manifest_valid = false;
            errors.push(format!(
                "manifest entry '{}' has invalid sha256 '{}'",
                entry.path, entry.sha256
            ));
            continue;
        }
        let target = resolve_manifest_path(&bundle_dir, &entry.path);
        let sym_meta = match std::fs::symlink_metadata(&target) {
            Ok(m) => m,
            Err(err) => {
                manifest_valid = false;
                errors.push(format!(
                    "manifest file '{}' ({}) is missing or unreadable: {err}",
                    entry.path,
                    entry.kind.as_str()
                ));
                continue;
            }
        };
        if sym_meta.file_type().is_symlink() {
            manifest_valid = false;
            errors.push(format!(
                "manifest file '{}' is a symlink (refused)",
                entry.path
            ));
            continue;
        }
        if !sym_meta.is_file() {
            manifest_valid = false;
            errors.push(format!(
                "manifest file '{}' is not a regular file",
                entry.path
            ));
            continue;
        }
        if sym_meta.len() > MAX_EVIDENCE_FILE_BYTES {
            manifest_valid = false;
            errors.push(format!(
                "manifest file '{}' ({} bytes) exceeds maximum size",
                entry.path,
                sym_meta.len()
            ));
            continue;
        }
        let bytes = match std::fs::read(&target) {
            Ok(b) => b,
            Err(err) => {
                manifest_valid = false;
                errors.push(format!(
                    "failed to read manifest file '{}': {err}",
                    entry.path
                ));
                continue;
            }
        };
        let actual_len = bytes.len() as u64;
        let actual_sha = sha256_hex(&bytes);
        if actual_len != entry.bytes || actual_sha != entry.sha256 {
            manifest_valid = false;
            errors.push(format!(
                "manifest tamper detected for '{}' ({}): expected sha256={} ({} bytes), got sha256={} ({} bytes)",
                entry.path,
                entry.kind.as_str(),
                entry.sha256,
                entry.bytes,
                actual_sha,
                actual_len
            ));
        }

        let (count, _sample) = scan_bytes_for_secrets(&entry.path, &bytes, 1);
        live_audit_findings += count;
    }

    if bundle.exit_code != bundle.overall_status.exit_code() {
        errors.push(format!(
            "exit_code {} does not match overall_status '{}' (expected {})",
            bundle.exit_code,
            bundle.overall_status.as_str(),
            bundle.overall_status.exit_code()
        ));
    }

    let (bundle_self_findings, _) = scan_bytes_for_secrets(JSON_FILE, raw_text.as_bytes(), 1);
    live_audit_findings += bundle_self_findings;

    let audit_clean = bundle.redaction_audit.clean
        && bundle.overall_status != PrProofStatus::FailedAudit
        && live_audit_findings == 0;
    if !audit_clean {
        errors.push(format!(
            "redaction audit failed (declared clean={}, live findings={live_audit_findings})",
            bundle.redaction_audit.clean
        ));
    }

    let valid = bundle_hash_valid && manifest_valid && audit_clean && errors.is_empty();

    Ok(PrProofVerification {
        valid,
        bundle_path,
        overall_status: bundle.overall_status,
        bundle_hash_valid,
        expected_bundle_sha256,
        actual_bundle_sha256,
        manifest_checked,
        manifest_valid,
        audit_clean,
        errors,
    })
}

// -----------------------------------------------------------------------------
// Input validation, artifact collection, anti-traversal, and redaction audit
// -----------------------------------------------------------------------------

fn validate_options(opts: &PrProofOptions) -> Result<()> {
    let has_any = opts.suite.is_some()
        || !opts.pairs.is_empty()
        || !opts.mutants.is_empty()
        || !opts.mutant_suites.is_empty()
        || opts.explore.is_some();
    if !has_any {
        bail!(
            "pr-proof requires at least one evidence source (--suite, --pair, --mutant, --mutant-suite, or --explore)"
        );
    }
    if opts.baseline_suite.is_some() && opts.suite.is_none() {
        bail!("--baseline-suite requires --suite");
    }
    if opts.out_dir.as_os_str().is_empty() {
        bail!("--out directory must not be empty");
    }
    if let Some(sha) = &opts.sha {
        let trimmed = sha.trim();
        if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
            bail!("--sha must be a non-empty single-line commit SHA");
        }
    }
    Ok(())
}

struct LoadedArtifact {
    canonical_path: PathBuf,
    bytes: Vec<u8>,
}

struct ArtifactCollector {
    out_canon: PathBuf,
    manifest: Vec<EvidenceDigest>,
    seen_manifest: BTreeSet<(EvidenceKind, PathBuf)>,
    scanned_paths: BTreeSet<PathBuf>,
    findings_count: usize,
    findings: Vec<RedactionFinding>,
}

impl ArtifactCollector {
    fn new(out_canon: PathBuf) -> Self {
        Self {
            out_canon,
            manifest: Vec::new(),
            seen_manifest: BTreeSet::new(),
            scanned_paths: BTreeSet::new(),
            findings_count: 0,
            findings: Vec::new(),
        }
    }

    fn read_input_file(&mut self, kind: EvidenceKind, path: &Path) -> Result<LoadedArtifact> {
        let canonical = path.canonicalize().with_context(|| {
            format!(
                "evidence file '{}' ({}) does not exist or is inaccessible",
                path.display(),
                kind.as_str()
            )
        })?;
        let meta = std::fs::metadata(&canonical).with_context(|| {
            format!("failed to inspect evidence file '{}'", canonical.display())
        })?;
        if !meta.is_file() {
            bail!(
                "evidence path '{}' ({}) is not a regular file",
                path.display(),
                kind.as_str()
            );
        }
        if meta.len() > MAX_EVIDENCE_FILE_BYTES {
            bail!(
                "evidence file '{}' ({} bytes) exceeds limit of {MAX_EVIDENCE_FILE_BYTES} bytes",
                path.display(),
                meta.len()
            );
        }
        let bytes = std::fs::read(&canonical)
            .with_context(|| format!("failed to read evidence file '{}'", canonical.display()))?;

        self.record_artifact(kind, &canonical, &bytes);
        Ok(LoadedArtifact {
            canonical_path: canonical,
            bytes,
        })
    }

    /// Validates a replay path referenced inside an evidence JSON file against
    /// path traversal and symlink escapes, then hashes and audits both the
    /// `.html` replay and its optional sibling `.md` file.
    fn collect_referenced_replay(
        &mut self,
        evidence_dir: &Path,
        referenced: &Path,
        source_kind: EvidenceKind,
        label: &str,
    ) -> Result<Option<ReplayLink>> {
        let Some(html_canon) = resolve_safe_replay_path(evidence_dir, referenced, true)? else {
            return Ok(None);
        };
        let html_bytes = std::fs::read(&html_canon)
            .with_context(|| format!("failed to read replay file '{}'", html_canon.display()))?;
        let html_rel = self.record_artifact(EvidenceKind::ReplayHtml, &html_canon, &html_bytes);

        let md_candidate = html_canon.with_extension("md");
        let md_rel = if let Some(md_canon) =
            resolve_safe_replay_path(evidence_dir, &md_candidate, false)?
        {
            let md_bytes = std::fs::read(&md_canon)
                .with_context(|| format!("failed to read replay file '{}'", md_canon.display()))?;
            Some(self.record_artifact(EvidenceKind::ReplayMd, &md_canon, &md_bytes))
        } else {
            None
        };

        Ok(Some(ReplayLink {
            label: redact::text(label, &[]),
            source_kind,
            html_path: html_rel,
            md_path: md_rel,
        }))
    }

    fn record_artifact(&mut self, kind: EvidenceKind, canonical: &Path, bytes: &[u8]) -> String {
        let portable_path = portable_relative_path(&self.out_canon, canonical);
        if self.seen_manifest.insert((kind, canonical.to_path_buf())) {
            self.manifest.push(EvidenceDigest {
                kind,
                path: portable_path.clone(),
                sha256: sha256_hex(bytes),
                bytes: bytes.len() as u64,
            });
        }
        if self.scanned_paths.insert(canonical.to_path_buf()) {
            let remaining = MAX_STORED_AUDIT_FINDINGS.saturating_sub(self.findings.len());
            let (count, found) = scan_bytes_for_secrets(&portable_path, bytes, remaining);
            self.findings_count += count;
            self.findings.extend(found);
        }
        portable_path
    }

    fn finish(self) -> (Vec<EvidenceDigest>, RedactionAudit) {
        let audit = RedactionAudit {
            clean: self.findings_count == 0,
            files_scanned: self.scanned_paths.len(),
            findings_count: self.findings_count,
            findings: self.findings,
        };
        (self.manifest, audit)
    }
}

/// Resolves a replay path referenced by an evidence JSON file while strictly
/// preventing path traversal (`..`, backslashes, escaping absolute paths) and
/// symlinks (both on intermediate directories and on the target file itself).
///
/// Returns `Ok(None)` only when the validated path is strictly inside
/// `evidence_dir` and simply does not exist on disk.
fn resolve_safe_replay_path(
    evidence_dir: &Path,
    referenced: &Path,
    require_html_ext: bool,
) -> Result<Option<PathBuf>> {
    let raw = referenced.to_string_lossy();
    if raw.is_empty() || raw.contains('\0') {
        bail!("invalid replay path '{raw}': empty or contains NUL byte");
    }

    let base_canon = evidence_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize evidence directory '{}'",
            evidence_dir.display()
        )
    })?;

    // Determine relative components strictly within `evidence_dir`.
    let rel_components: Vec<std::ffi::OsString> = if referenced.is_absolute() {
        // Reject lexical `..` before checking prefix.
        if referenced
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            bail!(
                "refusing replay path '{}': parent traversal ('..') is forbidden",
                referenced.display()
            );
        }
        // Strip either canonical (handling Windows `\\?\` verbatim prefix) or raw evidence_dir prefix.
        let stripped = strip_prefix_ignoring_verbatim(referenced, &base_canon)
            .or_else(|| strip_prefix_ignoring_verbatim(referenced, evidence_dir))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "refusing replay path '{}': escapes evidence directory '{}'",
                    referenced.display(),
                    evidence_dir.display()
                )
            })?;
        let mut parts = Vec::new();
        for comp in stripped.components() {
            match comp {
                Component::Normal(seg) => parts.push(seg.to_os_string()),
                Component::CurDir => {}
                _ => {
                    bail!(
                        "refusing replay path '{}': non-normal component inside evidence directory",
                        referenced.display()
                    );
                }
            }
        }
        parts
    } else {
        if raw.contains('\\') {
            bail!(
                "refusing replay path '{}': backslashes are not permitted in relative replay paths",
                referenced.display()
            );
        }
        let mut parts = Vec::new();
        for comp in referenced.components() {
            match comp {
                Component::Normal(seg) => parts.push(seg.to_os_string()),
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    bail!(
                        "refusing replay path '{}': path traversal outside evidence directory is forbidden",
                        referenced.display()
                    );
                }
            }
        }
        parts
    };

    if rel_components.is_empty() {
        bail!(
            "refusing replay path '{}': points to evidence directory itself",
            referenced.display()
        );
    }

    let allowed_ext = if require_html_ext {
        matches!(
            referenced.extension().and_then(|e| e.to_str()),
            Some("html" | "md")
        )
    } else {
        referenced.extension().and_then(|e| e.to_str()) == Some("md")
    };
    if !allowed_ext {
        bail!(
            "refusing replay path '{}': only .html and .md replay artifacts are permitted",
            referenced.display()
        );
    }

    // Walk every segment from `base_canon` checking `symlink_metadata` so neither
    // an intermediate directory nor the target file can be a symlink.
    let mut cursor = base_canon.clone();
    for (idx, seg) in rel_components.iter().enumerate() {
        cursor.push(seg);
        let is_last = idx + 1 == rel_components.len();
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    bail!(
                        "refusing replay path '{}': symlink '{}' rejected",
                        referenced.display(),
                        cursor.display()
                    );
                }
                if is_last {
                    if !meta.is_file() {
                        bail!(
                            "refusing replay path '{}': target is not a regular file",
                            referenced.display()
                        );
                    }
                    if meta.len() > MAX_EVIDENCE_FILE_BYTES {
                        bail!(
                            "refusing replay path '{}': {} bytes exceeds limit of {MAX_EVIDENCE_FILE_BYTES} bytes",
                            referenced.display(),
                            meta.len()
                        );
                    }
                } else if !meta.is_dir() {
                    bail!(
                        "refusing replay path '{}': intermediate segment '{}' is not a directory",
                        referenced.display(),
                        cursor.display()
                    );
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("failed to inspect replay path '{}'", cursor.display())
                });
            }
        }
    }

    let real = cursor
        .canonicalize()
        .with_context(|| format!("failed to canonicalize replay '{}'", cursor.display()))?;
    if !real.starts_with(&base_canon) {
        bail!(
            "refusing replay path '{}': resolves outside evidence directory '{}'",
            referenced.display(),
            base_canon.display()
        );
    }

    Ok(Some(real))
}

fn strip_prefix_ignoring_verbatim<'a>(path: &'a Path, base: &Path) -> Option<&'a Path> {
    if let Ok(rel) = path.strip_prefix(base) {
        return Some(rel);
    }
    if let Some(unprefixed) = base.to_str().and_then(|s| s.strip_prefix(r"\\?\"))
        && let Ok(rel) = path.strip_prefix(Path::new(unprefixed))
    {
        return Some(rel);
    }
    None
}

fn scan_bytes_for_secrets(
    display_path: &str,
    bytes: &[u8],
    max_store: usize,
) -> (usize, Vec<RedactionFinding>) {
    let text = String::from_utf8_lossy(bytes);
    let mut total = 0usize;
    let mut stored = Vec::new();

    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;

        for _ in AUDIT_JWT_RE.find_iter(line) {
            total += 1;
            if stored.len() < max_store {
                stored.push(RedactionFinding {
                    path: display_path.to_string(),
                    rule: AuditRule::UnredactedJwt,
                    line: line_no,
                });
            }
        }

        for _ in AUDIT_PEM_KEY_RE.find_iter(line) {
            total += 1;
            if stored.len() < max_store {
                stored.push(RedactionFinding {
                    path: display_path.to_string(),
                    rule: AuditRule::PemPrivateKey,
                    line: line_no,
                });
            }
        }

        for caps in AUDIT_BEARER_RE.captures_iter(line) {
            let token = caps.get(1).map(|m| m.as_str()).unwrap_or_default();
            if is_redacted_bearer_placeholder(token) {
                continue;
            }
            total += 1;
            if stored.len() < max_store {
                stored.push(RedactionFinding {
                    path: display_path.to_string(),
                    rule: AuditRule::AuthorizationBearer,
                    line: line_no,
                });
            }
        }
    }

    (total, stored)
}

fn is_redacted_bearer_placeholder(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "<redacted>" | "<redacted-jwt>" | "[redacted]" | "redacted" | "***" | "…"
    ) || lower.starts_with("{{")
        || lower.starts_with("<redacted")
}

// -----------------------------------------------------------------------------
// Layer summarization & Formal TLA+ coverage delta
// -----------------------------------------------------------------------------

fn summarize_suite(suite: &SuiteOutput) -> SuiteSummary {
    let item_failed = suite
        .items
        .iter()
        .filter(|i| matches!(i.status, SuiteStatus::Fail))
        .count();
    let item_flaky = suite
        .items
        .iter()
        .filter(|i| matches!(i.status, SuiteStatus::Flaky))
        .count();
    let item_inconclusive = suite
        .items
        .iter()
        .filter(|i| matches!(i.status, SuiteStatus::Inconclusive))
        .count();
    let item_not_run = suite
        .items
        .iter()
        .filter(|i| matches!(i.status, SuiteStatus::NotRun))
        .count();

    let failed = suite.failed.max(item_failed);
    let flaky = suite.flaky.max(item_flaky);
    let inconclusive = suite.inconclusive.max(item_inconclusive);
    let not_run = suite.not_run.max(item_not_run);
    let total = suite.total.max(suite.items.len());

    let status = if failed > 0 || flaky > 0 {
        LayerStatus::Fail
    } else if inconclusive > 0 || not_run > 0 || total == 0 {
        LayerStatus::Inconclusive
    } else {
        LayerStatus::Pass
    };

    let failed_specs: Vec<String> = suite
        .items
        .iter()
        .filter(|i| i.status != SuiteStatus::Pass)
        .map(|i| redact::text(&i.id, &[]))
        .collect();

    SuiteSummary {
        status,
        sha: suite.sha.as_deref().map(|s| redact::text(s, &[])),
        total,
        passed: suite.passed,
        failed,
        flaky,
        inconclusive,
        not_run,
        duration_ms: suite.duration_ms,
        failed_specs,
    }
}

struct NormalizedModelCoverage {
    total_actions: usize,
    covered_actions: BTreeSet<String>,
    uncovered_witnesses: Vec<RemainingWitness>,
}

fn index_formal_coverage(
    entries: &[FormalModelCoverage],
) -> BTreeMap<String, NormalizedModelCoverage> {
    let mut map: BTreeMap<String, NormalizedModelCoverage> = BTreeMap::new();
    for cov in entries {
        let key = cov.spec.trim().to_string();
        let covered_set: BTreeSet<String> = cov
            .report
            .covered_actions
            .iter()
            .map(|c| c.action.clone())
            .collect();
        let witnesses: Vec<RemainingWitness> = cov
            .report
            .uncovered_actions
            .iter()
            .map(|u| RemainingWitness {
                action: redact::text(&u.action, &[]),
                status: u.status,
                witness_path: u
                    .witness
                    .as_deref()
                    .map(|steps| redact::text(&format_witness_path(steps), &[])),
            })
            .collect();

        let entry = map.entry(key).or_insert_with(|| NormalizedModelCoverage {
            total_actions: cov.report.total_actions,
            covered_actions: BTreeSet::new(),
            uncovered_witnesses: Vec::new(),
        });
        entry.total_actions = entry.total_actions.max(cov.report.total_actions);
        entry.covered_actions.extend(covered_set);
        if entry.uncovered_witnesses.is_empty() {
            entry.uncovered_witnesses = witnesses;
        }
    }
    map
}

fn coverage_pct(covered: usize, total: usize) -> f64 {
    if total == 0 {
        100.0
    } else {
        (covered as f64 / total as f64) * 100.0
    }
}

fn round_one_decimal(v: f64) -> f64 {
    let r = (v * 10.0).round() / 10.0;
    if r.abs() < 1e-9 { 0.0 } else { r }
}

/// Computes per-model TLA+ formal coverage deltas between `current` and an
/// optional `baseline`.
pub fn compute_formal_coverage_deltas(
    current: &[FormalModelCoverage],
    baseline: Option<&[FormalModelCoverage]>,
) -> Vec<FormalModelDelta> {
    let current_map = index_formal_coverage(current);
    let baseline_map = baseline.map(index_formal_coverage);

    let mut all_models: BTreeSet<String> = current_map.keys().cloned().collect();
    if let Some(base) = &baseline_map {
        all_models.extend(base.keys().cloned());
    }

    let mut deltas = Vec::with_capacity(all_models.len());

    for model_name in all_models {
        let cur = current_map.get(&model_name);
        let base = baseline_map.as_ref().and_then(|m| m.get(&model_name));

        match (cur, base) {
            (Some(c), Some(b)) => {
                let c_cov = c.covered_actions.len();
                let b_cov = b.covered_actions.len();
                let c_pct_raw = coverage_pct(c_cov, c.total_actions);
                let b_pct_raw = coverage_pct(b_cov, b.total_actions);
                let c_pct = round_one_decimal(c_pct_raw);
                let b_pct = round_one_decimal(b_pct_raw);
                let delta_pp = round_one_decimal(c_pct_raw - b_pct_raw);

                let newly_covered: Vec<String> = c
                    .covered_actions
                    .difference(&b.covered_actions)
                    .map(|a| redact::text(a, &[]))
                    .collect();
                let lost: Vec<String> = b
                    .covered_actions
                    .difference(&c.covered_actions)
                    .map(|a| redact::text(a, &[]))
                    .collect();

                let regressed = !lost.is_empty() || (c_pct_raw + 1e-9 < b_pct_raw);
                let remaining_uncovered = c
                    .uncovered_witnesses
                    .len()
                    .max(c.total_actions.saturating_sub(c_cov));

                deltas.push(FormalModelDelta {
                    spec: redact::text(&model_name, &[]),
                    baseline_covered: Some(b_cov),
                    baseline_total: Some(b.total_actions),
                    baseline_pct: Some(b_pct),
                    current_covered: c_cov,
                    current_total: c.total_actions,
                    current_pct: c_pct,
                    delta_pp: Some(delta_pp),
                    newly_covered_actions: newly_covered,
                    lost_actions: lost,
                    remaining_uncovered,
                    remaining_witnesses: c.uncovered_witnesses.clone(),
                    regressed,
                });
            }
            (Some(c), None) => {
                let c_cov = c.covered_actions.len();
                let c_pct = round_one_decimal(coverage_pct(c_cov, c.total_actions));
                let newly_covered: Vec<String> = if baseline_map.is_some() {
                    c.covered_actions
                        .iter()
                        .map(|a| redact::text(a, &[]))
                        .collect()
                } else {
                    Vec::new()
                };
                let remaining_uncovered = c
                    .uncovered_witnesses
                    .len()
                    .max(c.total_actions.saturating_sub(c_cov));

                deltas.push(FormalModelDelta {
                    spec: redact::text(&model_name, &[]),
                    baseline_covered: None,
                    baseline_total: None,
                    baseline_pct: None,
                    current_covered: c_cov,
                    current_total: c.total_actions,
                    current_pct: c_pct,
                    delta_pp: None,
                    newly_covered_actions: newly_covered,
                    lost_actions: Vec::new(),
                    remaining_uncovered,
                    remaining_witnesses: c.uncovered_witnesses.clone(),
                    regressed: false,
                });
            }
            (None, Some(b)) => {
                // Model was covered in baseline and completely disappeared from current suite.
                let b_cov = b.covered_actions.len();
                let b_pct_raw = coverage_pct(b_cov, b.total_actions);
                let b_pct = round_one_decimal(b_pct_raw);
                let lost: Vec<String> = b
                    .covered_actions
                    .iter()
                    .map(|a| redact::text(a, &[]))
                    .collect();
                let regressed = b_cov > 0;
                deltas.push(FormalModelDelta {
                    spec: redact::text(&model_name, &[]),
                    baseline_covered: Some(b_cov),
                    baseline_total: Some(b.total_actions),
                    baseline_pct: Some(b_pct),
                    current_covered: 0,
                    current_total: b.total_actions,
                    current_pct: 0.0,
                    delta_pp: Some(round_one_decimal(-b_pct_raw)),
                    newly_covered_actions: Vec::new(),
                    lost_actions: lost,
                    remaining_uncovered: b.total_actions,
                    remaining_witnesses: Vec::new(),
                    regressed,
                });
            }
            (None, None) => {}
        }
    }

    deltas
}

fn pair_verdict_status(verdict: PairVerdict) -> LayerStatus {
    match verdict {
        PairVerdict::Valid => LayerStatus::Pass,
        PairVerdict::DoesNotFailBefore | PairVerdict::DoesNotPassAfter | PairVerdict::Flaky => {
            LayerStatus::Fail
        }
        PairVerdict::Inconclusive => LayerStatus::Inconclusive,
    }
}

fn mutant_verdict_status(verdict: MutantVerdict) -> LayerStatus {
    match verdict {
        MutantVerdict::Kills => LayerStatus::Pass,
        MutantVerdict::Survives | MutantVerdict::DoesNotPassClean | MutantVerdict::Flaky => {
            LayerStatus::Fail
        }
        MutantVerdict::Inconclusive => LayerStatus::Inconclusive,
    }
}

fn evaluate_mutant_suite_layer(
    output: &MutantSuiteOutput,
) -> (MutantSuiteVerdict, LayerStatus, Vec<String>) {
    let (recomputed_verdict, recomputed_gates) = mutant_suite::evaluate_verdict(
        output.clean_status,
        &output.scores,
        output.min_score,
        output.min_formal_score,
    );

    let mut gates = output.gate_failures.clone();
    for g in recomputed_gates {
        if !gates.contains(&g) {
            gates.push(g);
        }
    }

    let rank = |v: MutantSuiteVerdict| -> u8 {
        match v {
            MutantSuiteVerdict::Pass => 0,
            MutantSuiteVerdict::Inconclusive => 1,
            MutantSuiteVerdict::Flaky
            | MutantSuiteVerdict::Fail
            | MutantSuiteVerdict::DoesNotPassClean => 2,
        }
    };

    let effective = if rank(recomputed_verdict) > rank(output.verdict) {
        recomputed_verdict
    } else if !gates.is_empty() && rank(output.verdict) < 2 {
        MutantSuiteVerdict::Fail
    } else {
        output.verdict
    };

    let status = match effective {
        MutantSuiteVerdict::Pass => LayerStatus::Pass,
        MutantSuiteVerdict::Fail
        | MutantSuiteVerdict::DoesNotPassClean
        | MutantSuiteVerdict::Flaky => LayerStatus::Fail,
        MutantSuiteVerdict::Inconclusive => LayerStatus::Inconclusive,
    };

    (effective, status, gates)
}

fn summarize_explore(input: ExploreEvidenceInput, replay: Option<String>) -> ExploreSummary {
    let shrunk_repros: Vec<ExploreShrunkRepro> = input
        .shrunk_repros
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| match entry {
            ExploreReproInput::PathOnly(p) => ExploreShrunkRepro {
                label: redact::text(&p, &[]),
                path: Some(redact::text(&p, &[])),
                invariant: None,
                steps: None,
            },
            ExploreReproInput::Structured {
                id,
                title,
                path,
                invariant,
                steps,
            } => {
                let label = id
                    .or(title)
                    .or_else(|| path.clone())
                    .unwrap_or_else(|| format!("repro-{}", idx + 1));
                ExploreShrunkRepro {
                    label: redact::text(&label, &[]),
                    path: path.as_deref().map(|p| redact::text(p, &[])),
                    invariant: invariant.as_deref().map(|i| redact::text(i, &[])),
                    steps,
                }
            }
        })
        .collect();

    let bugs_found = input.bugs_found.max(shrunk_repros.len());
    let norm_status = input
        .status
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase().replace('-', "_"));

    let status = match norm_status.as_deref() {
        Some("inconclusive" | "not_run" | "error") => LayerStatus::Inconclusive,
        Some("findings_reported" | "findingsreported") => LayerStatus::FindingsReported,
        Some("fail" | "failed") => LayerStatus::Fail,
        Some("pass" | "clean" | "ok") if bugs_found == 0 => LayerStatus::Pass,
        _ if bugs_found > 0 => LayerStatus::Fail,
        _ if input.iterations == 0 && input.unique_states == 0 && norm_status.is_none() => {
            LayerStatus::Inconclusive
        }
        _ => LayerStatus::Pass,
    };

    ExploreSummary {
        spec: redact::text(&input.spec, &[]),
        iterations: input.iterations,
        unique_states: input.unique_states,
        coverage_pct: input.coverage_pct.filter(|v| v.is_finite()),
        bugs_found,
        shrunk_repros,
        status,
        replay,
    }
}

fn combine_overall_status(layer_statuses: &[LayerStatus], audit_clean: bool) -> PrProofStatus {
    if !audit_clean {
        return PrProofStatus::FailedAudit;
    }
    if layer_statuses.contains(&LayerStatus::Fail) {
        return PrProofStatus::Failed;
    }
    if layer_statuses.contains(&LayerStatus::Inconclusive) {
        return PrProofStatus::Inconclusive;
    }
    PrProofStatus::Verified
}

// -----------------------------------------------------------------------------
// Canonical JSON hashing & path helpers
// -----------------------------------------------------------------------------

/// Computes deterministic SHA-256 hex digest over the canonical JSON
/// representation of `bundle_val` with the top-level `"bundle_sha256"` key
/// removed.
pub fn compute_bundle_sha256_from_value(bundle_val: &Value) -> Result<String> {
    let Some(map) = bundle_val.as_object() else {
        bail!("pr-proof bundle payload must be a JSON object");
    };
    let mut stripped = Map::with_capacity(map.len());
    for (k, v) in map {
        if k != "bundle_sha256" {
            stripped.insert(k.clone(), v.clone());
        }
    }
    let mut buf = Vec::new();
    write_canonical_json(&Value::Object(stripped), &mut buf)?;
    Ok(sha256_hex(&buf))
}

fn write_canonical_json(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Object(map) => {
            out.push(b'{');
            let sorted: BTreeMap<&str, &Value> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
            for (idx, (k, v)) in sorted.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                serde_json::to_writer(&mut *out, k)?;
                out.push(b':');
                write_canonical_json(v, out)?;
            }
            out.push(b'}');
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out)?;
            }
            out.push(b']');
        }
        scalar => {
            serde_json::to_writer(&mut *out, scalar)?;
        }
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn resolve_commit_sha(explicit: Option<&str>) -> Option<String> {
    if let Some(sha) = explicit {
        return Some(sha.trim().to_string());
    }
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if sha.is_empty() { None } else { Some(sha) }
}

/// Computes a portable forward-slash relative path from `base` directory to
/// `target` file when they share a filesystem root/prefix, falling back to a
/// clean forward-slash canonical path across Windows drive boundaries.
fn portable_relative_path(base: &Path, target: &Path) -> String {
    let base_comps: Vec<Component<'_>> = base.components().collect();
    let target_comps: Vec<Component<'_>> = target.components().collect();

    let mut common = 0usize;
    while common < base_comps.len()
        && common < target_comps.len()
        && base_comps[common] == target_comps[common]
    {
        common += 1;
    }

    // If neither prefix nor root matched (e.g. different Windows drives), keep full path.
    if common == 0 && (base.is_absolute() || target.is_absolute()) {
        return target.to_string_lossy().replace('\\', "/");
    }

    let mut parts: Vec<String> = Vec::new();
    for comp in &base_comps[common..] {
        if matches!(comp, Component::Normal(_)) {
            parts.push("..".to_string());
        }
    }
    for comp in &target_comps[common..] {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::ParentDir => parts.push("..".to_string()),
            _ => {}
        }
    }

    if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    }
}

fn resolve_manifest_path(bundle_dir: &Path, manifest_path: &str) -> PathBuf {
    let candidate = Path::new(manifest_path);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        bundle_dir.join(candidate)
    }
}

fn ensure_destination_not_symlink(dest: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "refusing to overwrite symlink destination '{}'",
                dest.display()
            );
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

fn write_atomic(path: &Path, content: &str) -> Result<()> {
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);
    let mut tmp = File::create(&tmp_path)
        .with_context(|| format!("failed to create temp file '{}'", tmp_path.display()))?;
    tmp.write_all(content.as_bytes())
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

fn format_witness_path(steps: &[WitnessStep]) -> String {
    steps
        .iter()
        .enumerate()
        .map(|(idx, step)| match (&step.action_label, &step.action) {
            (Some(label), _) => label.clone(),
            (None, Some(name)) => name.clone(),
            (None, None) if idx == 0 => "Init".to_string(),
            (None, None) => "Stutter".to_string(),
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

// -----------------------------------------------------------------------------
// GitHub-safe Markdown rendering (`pr-proof.md`, <= 60_000 chars)
// -----------------------------------------------------------------------------

fn render_bundle_markdown(bundle: &PrProofBundle) -> String {
    let commit_short = bundle
        .sha
        .as_deref()
        .map(|s| short_prefix(s, 9))
        .unwrap_or("unknown");
    let hash_short = short_prefix(&bundle.bundle_sha256, 12);
    let audit_badge = if bundle.redaction_audit.clean {
        format!(
            "`CLEAN` ({} file(s) scanned)",
            bundle.redaction_audit.files_scanned
        )
    } else {
        format!(
            "`FAILED` ({} finding(s) in {} file(s))",
            bundle.redaction_audit.findings_count, bundle.redaction_audit.files_scanned
        )
    };

    let mut md = format!(
        "# Anabasis PR Proof — **{}**\n\n",
        bundle.overall_status.badge()
    );

    if let Some(title) = &bundle.title {
        md.push_str(&format!("> {}\n\n", md_prose(title, 200)));
    }

    md.push_str(&format!(
        "- **Verdict:** `{}` (exit `{}`)\n",
        bundle.overall_status.badge(),
        bundle.exit_code
    ));
    md.push_str(&format!(
        "- **Commit:** {}\n",
        md_inline_code(commit_short, 40)
    ));
    md.push_str(&format!(
        "- **Bundle SHA-256:** {}\n",
        md_inline_code(hash_short, 64)
    ));
    md.push_str(&format!("- **Redaction Audit:** {audit_badge}\n"));

    if !bundle.failure_reasons.is_empty() {
        md.push_str("\n## Failure Reasons\n\n");
        for reason in &bundle.failure_reasons {
            md.push_str(&format!("- {}\n", md_prose(reason, 240)));
        }
    }

    // Layer summary table (scannable in 10 seconds)
    md.push_str("\n## Verification Summary\n\n");
    md.push_str("| Layer | Status | Summary |\n");
    md.push_str("| --- | --- | --- |\n");

    if !bundle.pairs.is_empty() {
        let valid_count = bundle
            .pairs
            .iter()
            .filter(|p| p.verdict == PairVerdict::Valid)
            .count();
        let status = aggregate_layer_statuses(bundle.pairs.iter().map(|p| p.status));
        let labels = join_limited_codes(bundle.pairs.iter().map(|p| p.spec_id.as_str()), 5, 48);
        md.push_str(&format!(
            "| Pair | `{}` | {}/{} Valid ({labels}) |\n",
            status.as_str(),
            valid_count,
            bundle.pairs.len()
        ));
    }

    if !bundle.mutants.is_empty() {
        let kills = bundle
            .mutants
            .iter()
            .filter(|m| m.verdict == MutantVerdict::Kills)
            .count();
        let status = aggregate_layer_statuses(bundle.mutants.iter().map(|m| m.status));
        let labels = join_limited_codes(bundle.mutants.iter().map(|m| m.spec_id.as_str()), 5, 48);
        md.push_str(&format!(
            "| Mutant | `{}` | {}/{} Kills ({labels}) |\n",
            status.as_str(),
            kills,
            bundle.mutants.len()
        ));
    }

    if !bundle.mutant_suites.is_empty() {
        let status = aggregate_layer_statuses(bundle.mutant_suites.iter().map(|m| m.status));
        let detail = if bundle.mutant_suites.len() == 1 {
            let ms = &bundle.mutant_suites[0];
            format!(
                "Combined **{:.2}%** · Formal **{:.2}%** · Concrete **{:.2}%** ({}/{} evaluated, {} survived)",
                ms.scores.combined_score_pct,
                ms.scores.formal_score_pct,
                ms.scores.concrete_score_pct,
                ms.scores.evaluated_mutants,
                ms.scores.total_mutants,
                ms.scores.survived,
            )
        } else {
            let total_eval: usize = bundle
                .mutant_suites
                .iter()
                .map(|m| m.scores.evaluated_mutants)
                .sum();
            let total_survived: usize =
                bundle.mutant_suites.iter().map(|m| m.scores.survived).sum();
            let combined_killed: usize = bundle
                .mutant_suites
                .iter()
                .map(|m| {
                    m.scores.killed_by_both
                        + m.scores.killed_by_formal_only
                        + m.scores.killed_by_concrete_only
                })
                .sum();
            let formal_killed: usize = bundle
                .mutant_suites
                .iter()
                .map(|m| m.scores.killed_by_both + m.scores.killed_by_formal_only)
                .sum();
            let concrete_killed: usize = bundle
                .mutant_suites
                .iter()
                .map(|m| m.scores.killed_by_both + m.scores.killed_by_concrete_only)
                .sum();
            format!(
                "{} suites · Combined **{:.2}%** · Formal **{:.2}%** · Concrete **{:.2}%** ({total_eval} evaluated, {total_survived} survived)",
                bundle.mutant_suites.len(),
                pct_two_dec(combined_killed, total_eval),
                pct_two_dec(formal_killed, total_eval),
                pct_two_dec(concrete_killed, total_eval),
            )
        };
        md.push_str(&format!(
            "| Formal Mutation Score | `{}` | {detail} |\n",
            status.as_str()
        ));
    }

    if let Some(suite) = &bundle.suite {
        md.push_str(&format!(
            "| Suite | `{}` | {}/{} passed ({} failed, {} flaky, {} inconclusive, {} not run) |\n",
            suite.status.as_str(),
            suite.passed,
            suite.total,
            suite.failed,
            suite.flaky,
            suite.inconclusive,
            suite.not_run
        ));
    }

    if let Some(fc) = &bundle.formal_coverage {
        let preview = if fc.models.is_empty() {
            "no TLA+ models reported".to_string()
        } else {
            fc.models
                .iter()
                .take(3)
                .map(format_model_delta_inline)
                .collect::<Vec<_>>()
                .join("; ")
        };
        let more = if fc.models.len() > 3 {
            format!(" (+{} more)", fc.models.len() - 3)
        } else {
            String::new()
        };
        md.push_str(&format!(
            "| Formal Coverage Delta | `{}` | {preview}{more} |\n",
            fc.status.as_str()
        ));
    }

    if let Some(explore) = &bundle.explore {
        let cov_str = explore
            .coverage_pct
            .map(|c| format!(", {c:.1}% cov"))
            .unwrap_or_default();
        md.push_str(&format!(
            "| Explore | `{}` | {}: {} iters, {} states{cov_str}, {} bug(s) |\n",
            explore.status.as_str(),
            md_inline_code(&explore.spec, 64),
            explore.iterations,
            explore.unique_states,
            explore.bugs_found
        ));
    }

    // Per-model TLA+ formal coverage delta table
    if let Some(fc) = &bundle.formal_coverage
        && !fc.models.is_empty()
    {
        md.push_str("\n## Formal TLA+ Coverage Delta\n\n");
        md.push_str(
            "| Model | Coverage (Before → After) | Delta | Newly Covered | Lost | Remaining Uncovered |\n",
        );
        md.push_str("| --- | --- | ---: | --- | --- | --- |\n");

        for model in &fc.models {
            let cov_cell = match (
                model.baseline_covered,
                model.baseline_total,
                model.baseline_pct,
            ) {
                (Some(bc), Some(bt), Some(bp)) => format!(
                    "{bc}/{bt} ({bp:.1}%) → {}/{} ({:.1}%)",
                    model.current_covered, model.current_total, model.current_pct
                ),
                _ => format!(
                    "{}/{} ({:.1}%)",
                    model.current_covered, model.current_total, model.current_pct
                ),
            };
            let delta_cell = match model.delta_pp {
                Some(d) => {
                    let flag = if model.regressed { " (regressed)" } else { "" };
                    format!("{d:+.1} pp{flag}")
                }
                None => "—".to_string(),
            };
            let gained_cell = if model.newly_covered_actions.is_empty() {
                "—".to_string()
            } else {
                join_limited_codes(
                    model.newly_covered_actions.iter().map(String::as_str),
                    6,
                    48,
                )
            };
            let lost_cell = if model.lost_actions.is_empty() {
                "—".to_string()
            } else {
                join_limited_codes(model.lost_actions.iter().map(String::as_str), 6, 48)
            };
            let rem_cell = format_remaining_witnesses_cell(model);

            md.push_str(&format!(
                "| {} | {} | {} | {} | {} | {} |\n",
                md_inline_code(&model.spec, 80),
                cov_cell,
                delta_cell,
                gained_cell,
                lost_cell,
                rem_cell
            ));
        }
    }

    // Explore shrunk repros (if any)
    if let Some(explore) = &bundle.explore
        && !explore.shrunk_repros.is_empty()
    {
        md.push_str("\n## Exploration Repros\n\n");
        for repro in explore.shrunk_repros.iter().take(20) {
            let inv = repro
                .invariant
                .as_deref()
                .map(|i| format!(" · invariant {}", md_inline_code(i, 64)))
                .unwrap_or_default();
            let steps = repro
                .steps
                .map(|s| format!(" · {s} step(s)"))
                .unwrap_or_default();
            let path = repro
                .path
                .as_deref()
                .map(|p| format!(" · {}", md_inline_code(p, 120)))
                .unwrap_or_default();
            md.push_str(&format!(
                "- {}{inv}{steps}{path}\n",
                md_inline_code(&repro.label, 80)
            ));
        }
    }

    // Redaction audit findings (only metadata, never leaked secrets)
    if !bundle.redaction_audit.clean {
        md.push_str("\n## Redaction Audit Findings\n\n");
        md.push_str("| Artifact | Rule | Line |\n");
        md.push_str("| --- | --- | ---: |\n");
        for finding in bundle.redaction_audit.findings.iter().take(50) {
            md.push_str(&format!(
                "| {} | `{}` | {} |\n",
                md_inline_code(&finding.path, 120),
                finding.rule.as_str(),
                finding.line
            ));
        }
    }

    // Relative links to included replays
    if !bundle.replays.is_empty() {
        md.push_str("\n## Replays\n\n");
        for link in bundle.replays.iter().take(50) {
            let html_md = format_safe_md_link(&link.html_path);
            let md_extra = link
                .md_path
                .as_deref()
                .map(|p| format!(" · {}", format_safe_md_link(p)))
                .unwrap_or_default();
            md.push_str(&format!(
                "- **{}** (`{}`): {html_md}{md_extra}\n",
                md_prose(&link.label, 80),
                link.source_kind.as_str(),
            ));
        }
    }

    // Tamper-evident manifest footer
    md.push_str(&format!(
        "\n---\n*Tamper-evident manifest: {} artifact(s) hashed · `bundle_sha256={}`*\n",
        bundle.manifest.len(),
        md_code_inner(&bundle.bundle_sha256, 64)
    ));

    // Single-exit redaction + hard character ceiling (guaranteed <= MAX_PR_PROOF_MARKDOWN_CHARS).
    let capped = redact::text(&redact::marked(&md, MAX_PR_PROOF_MARKDOWN_CHARS - 2), &[]);
    if capped.ends_with('\n') {
        capped
    } else {
        format!("{capped}\n")
    }
}

fn aggregate_layer_statuses(iter: impl Iterator<Item = LayerStatus>) -> LayerStatus {
    let mut has_inconclusive = false;
    let mut has_findings = false;
    for s in iter {
        match s {
            LayerStatus::Fail => return LayerStatus::Fail,
            LayerStatus::Inconclusive => has_inconclusive = true,
            LayerStatus::FindingsReported => has_findings = true,
            LayerStatus::Pass => {}
        }
    }
    if has_inconclusive {
        LayerStatus::Inconclusive
    } else if has_findings {
        LayerStatus::FindingsReported
    } else {
        LayerStatus::Pass
    }
}

fn pct_two_dec(num: usize, den: usize) -> f64 {
    if den == 0 {
        0.0
    } else {
        ((num as f64) * 100.0 / (den as f64) * 100.0).round() / 100.0
    }
}

fn format_model_delta_inline(m: &FormalModelDelta) -> String {
    match (
        m.baseline_covered,
        m.baseline_total,
        m.baseline_pct,
        m.delta_pp,
    ) {
        (Some(bc), Some(bt), Some(bp), Some(d)) => format!(
            "{}: {bc}/{bt} ({bp:.1}%) → {}/{} ({:.1}%) ({d:+.1} pp)",
            md_inline_code(&m.spec, 64),
            m.current_covered,
            m.current_total,
            m.current_pct
        ),
        _ => format!(
            "{}: {}/{} ({:.1}%)",
            md_inline_code(&m.spec, 64),
            m.current_covered,
            m.current_total,
            m.current_pct
        ),
    }
}

fn format_remaining_witnesses_cell(model: &FormalModelDelta) -> String {
    if model.remaining_uncovered == 0 {
        return "0".to_string();
    }
    let witness_previews: Vec<String> = model
        .remaining_witnesses
        .iter()
        .take(2)
        .map(|w| match &w.witness_path {
            Some(path) => format!(
                "{}: {}",
                md_inline_code(&w.action, 40),
                md_inline_code(path, 80)
            ),
            None => md_inline_code(&w.action, 40),
        })
        .collect();
    if witness_previews.is_empty() {
        model.remaining_uncovered.to_string()
    } else {
        format!(
            "{} ({})",
            model.remaining_uncovered,
            witness_previews.join("; ")
        )
    }
}

fn join_limited_codes<'a>(
    items: impl Iterator<Item = &'a str>,
    limit: usize,
    item_max: usize,
) -> String {
    let all: Vec<&str> = items.collect();
    let shown: Vec<String> = all
        .iter()
        .take(limit)
        .map(|s| md_inline_code(s, item_max))
        .collect();
    if all.len() > limit {
        format!("{} (+{} more)", shown.join(", "), all.len() - limit)
    } else {
        shown.join(", ")
    }
}

fn short_prefix(s: &str, max_bytes: usize) -> &str {
    let end = s.len().min(max_bytes);
    if s.is_char_boundary(end) {
        &s[..end]
    } else {
        s
    }
}

fn format_safe_md_link(rel: &str) -> String {
    let clean = redact::text(&redact::marked(rel, 240), &[])
        .replace(['\r', '\n', ')', '(', ']', '[', '`', '|', '<', '>'], "")
        .replace('@', &format!("@{ZERO_WIDTH_SPACE}"))
        .replace('#', &format!("#{ZERO_WIDTH_SPACE}"));
    format!("[`{clean}`]({clean})")
}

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
            '`' => out.push('\''),
            '\\' | '*' | '_' | '[' | ']' | '~' => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out
}

fn md_code_inner(text: &str, max: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded = redact::text(&redact::marked(&single_line, max), &[]);
    let no_scheme = bounded.replace("://", ":\u{200B}//");
    let no_www = WWW_RE.replace_all(&no_scheme, "$1\u{200B}.");
    let mut out = String::with_capacity(no_www.len());
    for c in no_www.chars() {
        match c {
            '`' => out.push('\''),
            '|' => out.push('│'),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '@' | '#' => {
                out.push(c);
                out.push(ZERO_WIDTH_SPACE);
            }
            c => out.push(c),
        }
    }
    out
}

fn md_inline_code(text: &str, max: usize) -> String {
    format!("`{}`", md_code_inner(text, max))
}

// -----------------------------------------------------------------------------
// Unit tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::formal::{CoveredAction, ModelCoverageReport, UncoveredAction, WitnessBudget};
    use serde_json::json;

    fn make_model_cov(
        spec: &str,
        total_actions: usize,
        covered: &[&str],
        uncovered: &[&str],
    ) -> FormalModelCoverage {
        FormalModelCoverage {
            spec: spec.to_string(),
            report: ModelCoverageReport {
                spec_path: format!("tla/{spec}"),
                cfg_path: None,
                total_actions,
                covered_actions: covered
                    .iter()
                    .map(|a| CoveredAction {
                        action: (*a).to_string(),
                        executions: 1,
                        spec_ids: vec!["spec-1".to_string()],
                    })
                    .collect(),
                uncovered_actions: uncovered
                    .iter()
                    .map(|a| UncoveredAction {
                        action: (*a).to_string(),
                        status: WitnessStatus::Found,
                        unreachable_within_budget: false,
                        witness: Some(vec![
                            WitnessStep {
                                action: None,
                                action_label: None,
                                state: BTreeMap::new(),
                            },
                            WitnessStep {
                                action: Some((*a).to_string()),
                                action_label: Some((*a).to_string()),
                                state: BTreeMap::new(),
                            },
                        ]),
                        states_explored: 5,
                    })
                    .collect(),
                coverage_pct: coverage_pct(covered.len(), total_actions),
                budget: WitnessBudget::default(),
                states_explored: 5,
            },
        }
    }

    #[test]
    fn formal_coverage_delta_calculates_exact_pp_gained_and_lost() {
        let baseline = vec![make_model_cov(
            "CashOut.tla",
            21,
            &["InitDebit", "Reserve", "FailDebit"],
            &["Approve", "Settle"],
        )];
        let current = vec![make_model_cov(
            "CashOut.tla",
            21,
            &[
                "InitDebit",
                "Reserve",
                "FailDebit",
                "Approve",
                "Settle",
                "Refund",
                "Timeout",
                "Compensate",
            ],
            &["Cancel"],
        )];

        let deltas = compute_formal_coverage_deltas(&current, Some(&baseline));
        assert_eq!(deltas.len(), 1);
        let d = &deltas[0];
        assert_eq!(d.spec, "CashOut.tla");
        assert_eq!(d.baseline_covered, Some(3));
        assert_eq!(d.baseline_total, Some(21));
        assert_eq!(d.baseline_pct, Some(14.3));
        assert_eq!(d.current_covered, 8);
        assert_eq!(d.current_total, 21);
        assert_eq!(d.current_pct, 38.1);
        assert_eq!(d.delta_pp, Some(23.8));
        assert_eq!(
            d.newly_covered_actions,
            vec!["Approve", "Compensate", "Refund", "Settle", "Timeout"]
        );
        assert!(d.lost_actions.is_empty());
        assert!(!d.regressed);
        assert_eq!(d.remaining_uncovered, 13);
        assert_eq!(d.remaining_witnesses.len(), 1);
        assert_eq!(
            d.remaining_witnesses[0].witness_path.as_deref(),
            Some("Init → Cancel")
        );
    }

    #[test]
    fn formal_coverage_delta_detects_regression_on_lost_action_or_drop() {
        let baseline = vec![make_model_cov("CashOut.tla", 10, &["A", "B", "C"], &["D"])];
        let current = vec![make_model_cov("CashOut.tla", 10, &["A", "D"], &["B", "C"])];
        let deltas = compute_formal_coverage_deltas(&current, Some(&baseline));
        assert_eq!(deltas.len(), 1);
        assert!(deltas[0].regressed);
        assert_eq!(deltas[0].lost_actions, vec!["B", "C"]);
        assert_eq!(deltas[0].newly_covered_actions, vec!["D"]);
        assert_eq!(deltas[0].delta_pp, Some(-10.0));
    }

    #[test]
    fn redaction_audit_detects_jwt_pem_and_bearer_but_allows_redacted_placeholders() {
        let clean_text = br#"{"authorization": "Bearer <redacted>", "jwt": "<redacted-jwt>"}"#;
        let (count, findings) = scan_bytes_for_secrets("clean.json", clean_text, 10);
        assert_eq!(count, 0);
        assert!(findings.is_empty());

        let dirty_text = concat!(
            "line1 ok\n",
            "token=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U\n",
            "-----BEGIN RSA PRIVATE KEY-----\n",
            "Authorization: Bearer sk_live_secret_token_999\n",
        );
        let (count, findings) = scan_bytes_for_secrets("dirty.json", dirty_text.as_bytes(), 10);
        assert_eq!(count, 3);
        assert_eq!(findings[0].rule, AuditRule::UnredactedJwt);
        assert_eq!(findings[0].line, 2);
        assert_eq!(findings[1].rule, AuditRule::PemPrivateKey);
        assert_eq!(findings[1].line, 3);
        assert_eq!(findings[2].rule, AuditRule::AuthorizationBearer);
        assert_eq!(findings[2].line, 4);
    }

    #[test]
    fn canonical_bundle_hash_is_key_order_independent_and_tamper_sensitive() {
        let a = json!({
            "bundle_sha256": "ignored-1",
            "z": 1,
            "a": {"k2": true, "k1": "hello"}
        });
        let b = json!({
            "a": {"k1": "hello", "k2": true},
            "z": 1,
            "bundle_sha256": "ignored-2"
        });
        let c = json!({
            "a": {"k1": "hello", "k2": false},
            "z": 1,
            "bundle_sha256": "ignored-1"
        });
        let ha = compute_bundle_sha256_from_value(&a).unwrap();
        let hb = compute_bundle_sha256_from_value(&b).unwrap();
        let hc = compute_bundle_sha256_from_value(&c).unwrap();
        assert_eq!(ha, hb);
        assert_ne!(ha, hc);
        assert!(is_valid_sha256_hex(&ha));
    }

    #[test]
    fn markdown_sanitizers_neutralize_mentions_refs_html_pipes_and_fences() {
        let hostile =
            "@alice #123 </script><img src=x> | col | ```rust\nboom\n``` https://evil.test";
        let prose = md_prose(hostile, 400);
        assert!(!prose.contains("@alice"), "{prose}");
        assert!(!prose.contains("#123"), "{prose}");
        assert!(!prose.contains("</script>"), "{prose}");
        assert!(!prose.contains('|'), "{prose}");
        assert!(!prose.contains("```"), "{prose}");
        assert!(!prose.contains("https://"), "{prose}");

        let code = md_code_inner(hostile, 400);
        assert!(!code.contains("@alice"), "{code}");
        assert!(!code.contains("#123"), "{code}");
        assert!(!code.contains("</script>"), "{code}");
        assert!(!code.contains('|'), "{code}");
        assert!(!code.contains('`'), "{code}");
    }

    #[test]
    fn validate_options_rejects_empty_sources_and_orphan_baseline() {
        let tmp = tempfile::tempdir().unwrap();
        let empty = PrProofOptions {
            out_dir: tmp.path().to_path_buf(),
            ..PrProofOptions::default()
        };
        assert!(build_pr_proof(&empty).is_err());

        let orphan_base = PrProofOptions {
            baseline_suite: Some(tmp.path().join("base.json")),
            pairs: vec![tmp.path().join("pair.json")],
            out_dir: tmp.path().to_path_buf(),
            ..PrProofOptions::default()
        };
        assert!(build_pr_proof(&orphan_base).is_err());
    }
}
