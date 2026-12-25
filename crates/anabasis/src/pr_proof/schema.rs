//! Public options, statuses, output bundle schema, verification result types,
//! and tolerant evidence input deserializers for `anabasis pr-proof`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::cause::CauseCounts;
use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
use crate::formal::WitnessStatus;
use crate::mutant::MutantVerdict;
use crate::mutant_suite::{CleanStatus, MutantSuiteScores, MutantSuiteVerdict};
use crate::pair::PairVerdict;
use crate::runner::{FormalSummary, Outcome};

use super::markdown::render_bundle_markdown;

/// Schema format version written to `pr-proof.json`.
pub const FORMAT_VERSION: u32 = 1;

/// Default filename for the signed JSON proof bundle.
pub const JSON_FILE: &str = "pr-proof.json";

/// Default filename for the GitHub PR comment / Step Summary Markdown report.
pub const MARKDOWN_FILE: &str = "pr-proof.md";

/// Hard character ceiling for `pr-proof.md` (below GitHub's 65,536-char comment limit).
pub const MAX_PR_PROOF_MARKDOWN_CHARS: usize = 60_000;

/// Inputs and policy flags controlling [`super::build_pr_proof`].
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

/// Overall verdict of a pull request bundle.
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
    /// Non-passing specs by cause (product, environment, spec, limit).
    #[serde(default, skip_serializing_if = "CauseCounts::is_empty")]
    pub causes: CauseCounts,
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
    /// Uncovered actions that the current suite only inferred, never observed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inferred_actions: Vec<String>,
    /// Uncovered actions that the test only simulated.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub simulated_actions: Vec<String>,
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

/// Pull request bundle written to `pr-proof.json`: reports and their hashes, not signed.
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

/// Result of [`super::verify_pr_proof`] checking `bundle_sha256`, every file digest in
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
pub(super) struct PairRunInput {
    #[allow(dead_code)]
    #[serde(default)]
    pub(super) outcome: Option<Outcome>,
    #[allow(dead_code)]
    #[serde(default)]
    pub(super) formal: Option<FormalSummary>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct PairEvidenceInput {
    pub(super) spec_id: String,
    #[serde(default)]
    pub(super) title: String,
    #[serde(default)]
    pub(super) before_sha: String,
    #[serde(default)]
    pub(super) after_sha: String,
    pub(super) verdict: PairVerdict,
    #[serde(default)]
    pub(super) replay: Option<PathBuf>,
    #[allow(dead_code)]
    #[serde(default)]
    pub(super) runs: Vec<PairRunInput>,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct MutantPatchInput {
    #[serde(default)]
    pub(super) hash: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(super) struct MutantEvidenceInput {
    pub(super) spec_id: String,
    #[serde(default)]
    pub(super) title: String,
    #[serde(default)]
    pub(super) sha: String,
    #[serde(default)]
    pub(super) mutant: Option<MutantPatchInput>,
    pub(super) verdict: MutantVerdict,
    #[serde(default)]
    pub(super) reason: Option<String>,
    #[serde(default)]
    pub(super) replay: Option<PathBuf>,
    #[allow(dead_code)]
    #[serde(default)]
    pub(super) runs: Vec<PairRunInput>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(super) enum ExploreReproInput {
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
pub(super) struct ExploreEvidenceInput {
    pub(super) spec: String,
    #[serde(default)]
    pub(super) iterations: u64,
    #[serde(default)]
    pub(super) unique_states: u64,
    #[serde(default)]
    pub(super) coverage_pct: Option<f64>,
    #[serde(default)]
    pub(super) bugs_found: usize,
    #[serde(default)]
    pub(super) shrunk_repros: Vec<ExploreReproInput>,
    #[serde(default)]
    pub(super) status: Option<String>,
    #[serde(default)]
    pub(super) replay: Option<PathBuf>,
    /// An action that had to be seen done and was not: no bug, and still not a pass.
    #[serde(default)]
    pub(super) missing_required: Vec<serde::de::IgnoredAny>,
    /// Walks without an answer. A report without `status` was written before they counted.
    #[serde(default)]
    pub(super) inconclusive_runs: usize,
}
