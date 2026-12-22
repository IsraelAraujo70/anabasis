//! Mutant testing (`anabasis mutant`): validates a unified git diff strictly
//! against [`MutantPolicy`] before touching any slot or worktree (exit `3` on
//! refusal), runs the reproduction 2× on the clean commit and—if both pass—2×
//! on an isolated mutant worktree sharing the same slot and clean DB template.
//!
//! A mutant is killed (`Fail`) if it breaks EITHER a concrete step assertion OR
//! formal TLA+ conformance (`mismatch` / `invariant` in `strict` mode). Formal
//! `limit`/`trace-error`/`assumption`/`error` yields `Inconclusive`, never `Kills`.
//!
//! Preserves all five safety lessons (U1–U5):
//! - U1: Dedicated mutant lock acquired before slot reservation + RAII
//!   [`crate::lifecycle::MutantSlotGuard`] cleans up services/providers and slot
//!   markers on completion, error, or crash recovery.
//! - U2: Patch bytes are read once into [`ValidatedPatch::bytes`] and piped via
//!   stdin to `git apply --numstat`, `git apply --summary`, `git hash-object`,
//!   and final `git apply` (never re-read from disk).
//! - U3: Evidence directories are exclusively created after acquiring the mutant
//!   lock using atomic `create_dir` with `-2`, `-3` collision suffixes.
//! - U4: Mutant runs always pass `allow_template_create = false` so a mutant
//!   worktree can never build or stamp a clean Postgres template DB.
//! - U5: `index <a>..<b> <mode>` lines only accept no mode, `100644`, or `100755`
//!   (rejecting symlinks `120000`, submodules `160000`, trees `040000`, etc.).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::config::MutantPolicy;
use crate::lifecycle::{
    SlotContext, Workbench, create_unique_dir, git_with_stdin, utc_timestamp, verify_clean_worktree,
};
use crate::pair::{
    self, PairRun, RUNS_PER_SIDE, RunSide, forged_ip_card_line, format_formal_tag, outcome_label,
    run_to_replay_execution, short_sha_display,
};
use crate::provider;
use crate::redact;
use crate::replay::{self, ReplayCommand, ReplayExecution, ReplayIndex};
use crate::runner::Outcome;
use crate::spec::ReproductionSpec;

/// Built-in mandatory forbidden filenames (always enforced regardless of `MutantPolicy.deny_paths`).
const BUILTIN_DENY_FILENAMES: &[&str] = &[
    "package.json",
    "project.json",
    "bun.lock",
    "bun.lockb",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "cargo.lock",
    "anabasis.yaml",
];

/// Built-in mandatory forbidden patterns on `+` lines added by a mutant diff.
const BUILTIN_FORBIDDEN_ADDED_PATTERNS: &[&str] = &[
    r"\bimport\b",
    r"\brequire\s*\(",
    r"process\.env",
    r"://",
    r"child_process",
    r"\beval\s*\(",
    r"\bFunction\s*\(",
    r"\bmacro\b",
    r"\bBun\.",
    r"\bDeno\.",
];

static HUNK_HEADER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^@@ -\d+(?:,(\d+))? \+\d+(?:,(\d+))? @@").unwrap());
static INDEX_LINE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^index [0-9a-f]+\.\.[0-9a-f]+(?: 100644| 100755)?$").unwrap());
static SUMMARY_LINE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ (create mode 100644|delete mode 100644|delete mode 100755) (\S+)$").unwrap()
});

/// Overall verdict of a mutant verification run (Contract Section 6.2–6.3).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum MutantVerdict {
    /// 2× `Pass` on clean and 2× `Fail` on mutant (concrete or strict TLA+ failure).
    Kills,
    /// 2× `Pass` on clean and 2× `Pass` on mutant (reproduction missed the mutation).
    Survives,
    /// 2× `Fail` on clean (reproduction does not even pass on clean code).
    DoesNotPassClean,
    /// Non-deterministic outcomes across the two runs on either side.
    Flaky,
    /// Patch apply error, dirty clean worktree, startup failure, or inconclusive formal status.
    Inconclusive,
}

impl MutantVerdict {
    /// Classifies `clean` and `mutant` outcomes. Clean side decides first: only when
    /// both clean runs `Pass` does the mutant side run and decide the verdict.
    pub fn from_outcomes(clean: &[Outcome], mutant: &[Outcome]) -> Self {
        let uniform = |rs: &[Outcome]| rs.windows(2).all(|w| w[0] == w[1]);
        let incomplete =
            |rs: &[Outcome]| rs.len() < RUNS_PER_SIDE || rs.contains(&Outcome::Inconclusive);
        if incomplete(clean) {
            return Self::Inconclusive;
        }
        if !uniform(clean) {
            return Self::Flaky;
        }
        if clean[0] == Outcome::Fail {
            return Self::DoesNotPassClean;
        }
        if incomplete(mutant) {
            return Self::Inconclusive;
        }
        if !uniform(mutant) {
            return Self::Flaky;
        }
        if mutant[0] == Outcome::Pass {
            return Self::Survives;
        }
        Self::Kills
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kills => "Kills",
            Self::Survives => "Survives",
            Self::DoesNotPassClean => "DoesNotPassClean",
            Self::Flaky => "Flaky",
            Self::Inconclusive => "Inconclusive",
        }
    }

    /// Maps the mutant verdict to the v2 CLI exit code contract (Section 6.3).
    pub fn exit_code(self) -> u8 {
        match self {
            Self::Kills => crate::cli::EXIT_OK,
            Self::Survives | Self::DoesNotPassClean | Self::Flaky => crate::cli::EXIT_FAIL,
            Self::Inconclusive => crate::cli::EXIT_INCONCLUSIVE,
        }
    }
}

/// Strictly validated mutant diff held in memory so disk modifications after
/// validation can never enter `git apply` (Lesson U2).
#[derive(Debug, Clone, Serialize)]
pub struct ValidatedPatch {
    pub file: PathBuf,
    /// First 12 hex characters of `git hash-object --stdin` of the validated bytes.
    pub hash: String,
    /// Relative paths touched by the patch, in patch order.
    pub files: Vec<String>,
    /// Exact validated bytes piped via stdin to every git invocation (never re-read from disk).
    #[serde(skip)]
    pub bytes: Vec<u8>,
}

/// Complete redacted output of `anabasis mutant`, serialized to `mutant.json` and stdout.
#[derive(Debug, Clone, Serialize)]
pub struct MutantOutput {
    pub spec_id: String,
    pub title: String,
    pub source: String,
    pub sha: String,
    pub mutant: ValidatedPatch,
    pub verdict: MutantVerdict,
    pub forged_ip: bool,
    /// Explanation when no decisive run happened (patch did not apply, dirty clean worktree).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub runs: Vec<PairRun>,
    pub reserve_ms: u128,
    pub prepare_mutant_ms: u128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mutant_worktree: Option<PathBuf>,
    pub total_ms: u128,
    pub evidence_dir: PathBuf,
    pub card_path: PathBuf,
    /// Path to generated `replay.html` inside `evidence_dir` (omitted if replay failed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<PathBuf>,
}

/// Reads and strictly validates a mutant diff file against `policy` and `repo`
/// **before** touching any slot or worktree.
///
/// Any failure returned here maps to CLI exit code `3` (refused mutant).
/// `repo` MUST be the root directory of the target git repository (not a
/// subdirectory, where `git apply --numstat` would omit paths outside it).
pub fn read_and_validate_patch(
    patch_file: &Path,
    repo: &Path,
    policy: &MutantPolicy,
) -> Result<ValidatedPatch> {
    let canonical = patch_file
        .canonicalize()
        .with_context(|| format!("patch file {} does not exist", patch_file.display()))?;
    let bytes = std::fs::read(&canonical)
        .with_context(|| format!("failed to read patch file {}", canonical.display()))?;
    if bytes.len() > policy.max_patch_bytes {
        bail!(
            "patch {} ({} bytes) exceeds mutant.max_patch_bytes ({} bytes)",
            canonical.display(),
            bytes.len(),
            policy.max_patch_bytes
        );
    }
    let text = std::str::from_utf8(&bytes)
        .with_context(|| format!("patch {} is not valid UTF-8", canonical.display()))?;

    let files = validate_diff_text(text, policy)
        .with_context(|| format!("patch {} refused", canonical.display()))?;
    verify_with_git_apply(&bytes, repo, &files, policy)
        .with_context(|| format!("patch {} refused", canonical.display()))?;

    let hash_out = git_with_stdin(repo, &["hash-object", "--stdin"], &bytes)?;
    if !hash_out.status.success() {
        bail!(
            "git hash-object failed: {}",
            String::from_utf8_lossy(&hash_out.stderr).trim()
        );
    }
    let full_hash = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();
    if full_hash.len() < 12 || !full_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("unexpected git hash-object output '{full_hash}'");
    }
    let hash = full_hash[..12].to_string();

    Ok(ValidatedPatch {
        file: canonical,
        hash,
        files,
        bytes,
    })
}

/// Double-checks the exact validated bytes using `git apply --numstat -z` and
/// `git apply --summary` executed at `repo` root (never applying changes).
fn verify_with_git_apply(
    bytes: &[u8],
    repo: &Path,
    expected_files: &[String],
    policy: &MutantPolicy,
) -> Result<()> {
    let prefix = crate::lifecycle::git(repo, &["rev-parse", "--show-prefix"])?;
    if !prefix.is_empty() {
        bail!(
            "git apply validation must run at repository root, not subdirectory '{}' ({})",
            prefix,
            repo.display()
        );
    }

    let run_apply = |flags: &[&str]| -> Result<String> {
        let args: Vec<&str> = ["apply"]
            .iter()
            .chain(flags)
            .chain(&["-"])
            .copied()
            .collect();
        let output = git_with_stdin(repo, &args, bytes)?;
        if !output.status.success() {
            bail!(
                "git apply rejected patch: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    };

    let mut git_files = Vec::new();
    for record in run_apply(&["--numstat", "-z"])?
        .split('\0')
        .filter(|r| !r.is_empty())
    {
        let mut cols = record.splitn(3, '\t');
        let added = cols.next().unwrap_or_default();
        let deleted = cols.next().unwrap_or_default();
        let path = cols.next().unwrap_or_default();
        if added == "-" || deleted == "-" {
            bail!("git apply detected a binary file in patch ({path:?})");
        }
        if path.is_empty() {
            bail!("git apply detected a renamed or copied file");
        }
        validate_patch_path(path, policy)?;
        git_files.push(path.to_string());
    }
    if git_files != expected_files {
        bail!(
            "git apply parsed files {git_files:?}, which differs from strict parser {expected_files:?}"
        );
    }

    for line in run_apply(&["--summary"])?.lines() {
        if line.is_empty() {
            continue;
        }
        match SUMMARY_LINE_RE.captures(line) {
            Some(caps) if expected_files.iter().any(|f| f == &caps[2]) => {}
            _ => bail!(
                "git apply --summary reported disallowed change {line:?}: only regular files without mode change or rename are allowed"
            ),
        }
    }
    Ok(())
}

/// Validates a single relative file path touched by a mutant diff against built-in
/// safety rules and [`MutantPolicy`].
pub fn validate_patch_path(path: &str, policy: &MutantPolicy) -> Result<()> {
    if path.is_empty() {
        bail!("empty path in diff");
    }
    if !path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "._-/@+".contains(c))
    {
        bail!("{path:?}: path may contain only ASCII letters, digits, and ._-/@+");
    }
    if path.starts_with('/') || path.ends_with('/') {
        bail!("{path:?}: path must be relative without leading or trailing '/'");
    }

    let parts: Vec<&str> = path.split('/').collect();
    if parts
        .iter()
        .any(|seg| seg.is_empty() || seg.starts_with('.'))
    {
        bail!(
            "{path}: hidden, empty, or dot path segment ('.env', '..', '.git', etc.) is forbidden"
        );
    }

    let filename = parts[parts.len() - 1];
    let lower_filename = filename.to_ascii_lowercase();
    if BUILTIN_DENY_FILENAMES.contains(&lower_filename.as_str()) || lower_filename.ends_with(".env")
    {
        bail!("{path}: manifest, lockfile, config, or .env file is forbidden in mutant patches");
    }

    if !policy.allow_paths.is_empty() {
        let allowed = policy.allow_paths.iter().any(|prefix| {
            let norm = prefix.trim_end_matches('/');
            if prefix.ends_with('/') {
                path.starts_with(prefix)
            } else {
                path == norm || path.starts_with(&format!("{norm}/"))
            }
        });
        if !allowed {
            bail!(
                "{path}: path is outside mutant.allow_paths ({:?})",
                policy.allow_paths
            );
        }
    }

    for denied in &policy.deny_paths {
        let norm = denied.trim_end_matches('/');
        let matches = if denied.ends_with('/') {
            path.starts_with(denied)
        } else if denied.contains('/') {
            path == norm || path.starts_with(&format!("{norm}/"))
        } else {
            path == norm
                || path.starts_with(&format!("{norm}/"))
                || filename.eq_ignore_ascii_case(norm)
        };
        if matches {
            bail!("{path}: path matches forbidden mutant.deny_paths rule '{denied}'");
        }
    }

    Ok(())
}

fn compile_forbidden_added_patterns(policy: &MutantPolicy) -> Result<Vec<Regex>> {
    let mut patterns: Vec<&str> = BUILTIN_FORBIDDEN_ADDED_PATTERNS.to_vec();
    for custom in &policy.forbidden_added_patterns {
        if !patterns.contains(&custom.as_str()) {
            patterns.push(custom.as_str());
        }
    }
    patterns
        .into_iter()
        .map(|pat| {
            Regex::new(pat)
                .with_context(|| format!("invalid mutant.forbidden_added_patterns regex '{pat}'"))
        })
        .collect()
}

fn validate_added_line(line: &str, forbidden: &[Regex]) -> Result<()> {
    for re in forbidden {
        if let Some(m) = re.find(line) {
            bail!("forbidden pattern '{}' in added line: {line:?}", m.as_str());
        }
    }
    Ok(())
}

/// Strict parser for unified `git diff` patches:
/// - Rejects CR (`\r`), empty patches, and any text outside `diff --git a/P b/P` sections
///   (blocks hidden traditional `---`/`+++` diffs that `git apply` would otherwise apply).
/// - Validates every path against built-in deny rules and [`MutantPolicy`].
/// - Enforces strict `index` mode (`100644`/`100755` or omitted — Lesson U5) and rejects
///   renames, copies, mode changes, symlinks, submodules, and binary diffs.
/// - Verifies exact hunk line counts and checks every `+` line against built-in + configured
///   `forbidden_added_patterns`.
pub fn validate_diff_text(text: &str, policy: &MutantPolicy) -> Result<Vec<String>> {
    if text.contains('\r') {
        bail!("patch contains CR (\\r): use LF line endings");
    }
    let forbidden_re = compile_forbidden_added_patterns(policy)?;

    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let mut i = lines.iter().take_while(|l| l.is_empty()).count();
    if i == total {
        bail!("patch is empty");
    }

    let mut files: Vec<String> = Vec::new();
    while i < total {
        if lines[i..].iter().all(|l| l.is_empty()) {
            break;
        }
        let line_no = i + 1;
        let Some(rest) = lines[i].strip_prefix("diff --git ") else {
            bail!(
                "line {line_no}: expected 'diff --git a/... b/...', got {:?}",
                lines[i]
            );
        };
        let (a, b) = rest
            .split_once(' ')
            .with_context(|| format!("line {line_no}: malformed diff header {rest:?}"))?;
        let (Some(p), Some(q)) = (a.strip_prefix("a/"), b.strip_prefix("b/")) else {
            bail!("line {line_no}: diff header {rest:?} must use a/ and b/ prefixes");
        };
        if p != q {
            bail!("line {line_no}: rename ({p} -> {q}) is not allowed in mutant patches");
        }
        validate_patch_path(p, policy)?;
        if files.iter().any(|existing| existing == p) {
            bail!("{p}: file appears more than once in patch");
        }
        i += 1;

        let mut is_new = false;
        let mut is_deleted = false;
        let mut has_hunk = false;

        while i < total {
            let line = lines[i];
            if line.starts_with("index ") {
                // Lesson U5: reject symlink (120000), submodule (160000), tree (040000), etc.
                if !INDEX_LINE_RE.is_match(line) {
                    bail!("{p}: index line only permits no mode, 100644, or 100755; got {line:?}");
                }
                i += 1;
            } else if let Some(mode) = line.strip_prefix("new file mode ") {
                if mode != "100644" {
                    bail!("{p}: new file must have regular mode 100644, got {mode}");
                }
                is_new = true;
                i += 1;
            } else if let Some(mode) = line.strip_prefix("deleted file mode ") {
                if !matches!(mode, "100644" | "100755") {
                    bail!("{p}: disallowed deleted file mode {mode}");
                }
                is_deleted = true;
                i += 1;
            } else if let Some(old_path) = line.strip_prefix("--- ") {
                let old_ok = old_path == format!("a/{p}") || (is_new && old_path == "/dev/null");
                let new_path = lines.get(i + 1).and_then(|next| next.strip_prefix("+++ "));
                let new_ok = new_path
                    .is_some_and(|np| np == format!("b/{p}") || (is_deleted && np == "/dev/null"));
                if !old_ok || !new_ok {
                    bail!("{p}: ---/+++ lines do not match diff --git header");
                }
                i += 2;
                break;
            } else if line.starts_with("diff --git ") || line.is_empty() {
                break;
            } else {
                // Reject old mode / new mode, rename, copy, similarity, binary patches, etc.
                bail!("{p}: disallowed diff header line {line:?}");
            }
        }

        while i < total && lines[i].starts_with("@@ ") {
            let caps = HUNK_HEADER_RE
                .captures(lines[i])
                .with_context(|| format!("line {}: malformed hunk header {:?}", i + 1, lines[i]))?;
            let parse_count = |group: usize| {
                caps.get(group)
                    .map_or(Ok(1u64), |m| m.as_str().parse::<u64>())
            };
            let (mut old_rem, mut new_rem) = (parse_count(1)?, parse_count(2)?);
            i += 1;
            has_hunk = true;

            while old_rem > 0 || new_rem > 0 {
                let Some(hunk_line) = lines.get(i) else {
                    bail!("{p}: truncated hunk before end of patch");
                };
                let (dec_old, dec_new) = match hunk_line.chars().next() {
                    // Context line (or empty line when editor stripped trailing space).
                    Some(' ') | None => (1, 1),
                    Some('-') => (1, 0),
                    Some('+') => {
                        validate_added_line(&hunk_line[1..], &forbidden_re)
                            .with_context(|| p.to_string())?;
                        (0, 1)
                    }
                    Some('\\') => (0, 0),
                    _ => bail!("line {}: unexpected line {hunk_line:?} inside hunk", i + 1),
                };
                old_rem = old_rem.checked_sub(dec_old).with_context(|| {
                    format!("line {}: hunk contains more old lines than declared", i + 1)
                })?;
                new_rem = new_rem.checked_sub(dec_new).with_context(|| {
                    format!("line {}: hunk contains more new lines than declared", i + 1)
                })?;
                i += 1;
            }
            while i < total && lines[i].starts_with('\\') {
                i += 1;
            }
        }

        if !has_hunk && !is_new && !is_deleted {
            bail!("{p}: diff section has no changes");
        }
        files.push(p.to_string());
    }

    Ok(files)
}

/// Executes `anabasis mutant` using a pre-validated [`ValidatedPatch`]:
/// 1. Locks the dedicated mutant worktree BEFORE reserving a slot (Lesson U1).
/// 2. Cleans up any orphan processes/markers for this mutant across all slots.
/// 3. Creates an exclusive evidence directory (Lesson U3).
/// 4. Reserves a clean slot, prepares the isolated mutant worktree with the
///    validated in-memory bytes (Lesson U2), and checks `verify_clean_worktree`.
/// 5. Runs 2× on the clean worktree; if both `Pass`, registers [`MutantSlotGuard`]
///    and runs 2× on the mutant worktree on the SAME slot with
///    `allow_template_create = false` (Lesson U4) and `run_build = true`.
/// 6. Re-verifies `verify_clean_worktree`, computes [`MutantVerdict`], and writes
///    `mutant.json`, `card.md`, and dual-track `replay.{json,html,md}`.
pub fn run_mutant(
    workbench: &Workbench,
    spec: &ReproductionSpec,
    sha_ref: Option<&str>,
    patch: ValidatedPatch,
    spec_dir: Option<&Path>,
    out_dir: Option<&Path>,
) -> Result<MutantOutput> {
    if workbench.repo.is_none() {
        bail!("'anabasis mutant' requires Level 2 configuration with 'repo' (or --repo)");
    }

    let started = Instant::now();
    let sha = workbench.resolve_sha(sha_ref.unwrap_or("HEAD"))?;

    // Lesson U1: acquire the mutant worktree lock BEFORE reserving any slot so no two
    // mutant runs can deadlock or trample each other's mutant worktree.
    let (_mutant_lock, lock_name) = workbench.lock_mutant(&sha, &patch.hash)?;
    workbench.cleanup_mutant_leftovers(&lock_name)?;

    // Lesson U3: exclusive evidence directory created after acquiring the mutant lock, unless
    // the caller chose one.
    let evidence_dir = match out_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create output dir {}", dir.display()))?;
            dir.to_path_buf()
        }
        None => create_unique_dir(
            &workbench.evidence_root(),
            &format!("mutant-{}-{}", utc_timestamp(), spec.id),
        )?,
    };

    let t_res = Instant::now();
    let reservations = workbench.reserve_slots(&[sha.as_str()])?;
    let reserve_ms = t_res.elapsed().as_millis();
    let clean_res = reservations[0].as_ref();

    let t_prep = Instant::now();
    let prepared_mutant = workbench
        .prepare_mutant_worktree(&sha, &patch.hash, &patch.bytes, &patch.files)
        .and_then(|mutant_wt| {
            copy_from_clean_worktree(
                &clean_res.instance.worktree,
                &mutant_wt,
                &workbench.config.mutant.copy_from_clean,
                &patch.files,
            )?;
            let pids_dir = workbench.provider_pids_dir(clean_res.instance.slot, &mutant_wt)?;
            provider::cleanup_leftovers(&pids_dir)?;
            if let Some(down_hook) = workbench
                .config
                .lifecycle
                .as_ref()
                .and_then(|l| l.down.as_ref())
            {
                let mutant_ctx = SlotContext::new(
                    &workbench.config,
                    clean_res.instance.slot,
                    &sha,
                    workbench.workdir.clone(),
                    mutant_wt.clone(),
                )?;
                workbench.run_hook(
                    "down",
                    down_hook,
                    &mutant_ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &[],
                )?;
            }
            Ok(mutant_wt)
        });
    let prepare_mutant_ms = t_prep.elapsed().as_millis();

    let mut runs = Vec::with_capacity(RUNS_PER_SIDE * 2);
    let mut mutant_worktree = None;
    let verify_clean = workbench.config.mutant.verify_clean_worktree;

    let reason = match prepared_mutant {
        Err(err) => Some(format!("mutant not prepared: {err:#}")),
        Ok(mutant_wt) => {
            mutant_worktree = Some(mutant_wt.clone());
            let clean_check_before = if verify_clean {
                verify_clean_worktree(&clean_res.instance.worktree)
                    .err()
                    .map(|e| format!("{e:#}"))
            } else {
                None
            };
            match clean_check_before {
                Some(dirty_msg) => Some(dirty_msg),
                None => {
                    for n in 1..=RUNS_PER_SIDE {
                        runs.push(pair::execute_side_run(
                            workbench,
                            spec,
                            clean_res,
                            RunSide::Clean,
                            n,
                            &evidence_dir,
                            None,
                            true,
                            false,
                            spec_dir,
                        )?);
                    }

                    let mut teardown_err = None;
                    if runs.iter().all(|r| r.run.outcome == Outcome::Pass) {
                        // Lesson U1: register mutant marker on this slot BEFORE starting any
                        // mutant services/providers; `Drop` cleans up on early error.
                        let guard = workbench.register_mutant_on_slot(
                            clean_res.instance.slot,
                            &mutant_wt,
                            &sha,
                            &lock_name,
                        )?;
                        for n in 1..=RUNS_PER_SIDE {
                            // Lesson U4: `allow_template_create = false` on mutant side!
                            runs.push(pair::execute_side_run(
                                workbench,
                                spec,
                                clean_res,
                                RunSide::Mutant,
                                n,
                                &evidence_dir,
                                Some(&mutant_wt),
                                false,
                                true,
                                spec_dir,
                            )?);
                        }
                        if let Err(err) = guard.finish() {
                            teardown_err = Some(format!("mutant teardown failed: {err:#}"));
                        }
                    }

                    let clean_check_after = if verify_clean {
                        verify_clean_worktree(&clean_res.instance.worktree)
                            .err()
                            .map(|e| format!("{e:#}"))
                    } else {
                        None
                    };
                    teardown_err.or(clean_check_after)
                }
            }
        }
    };

    drop(reservations);

    let outcomes_for = |side: RunSide| -> Vec<Outcome> {
        runs.iter()
            .filter(|r| r.side == side)
            .map(|r| r.run.outcome)
            .collect()
    };
    let verdict = match &reason {
        Some(_) => MutantVerdict::Inconclusive,
        None => MutantVerdict::from_outcomes(
            &outcomes_for(RunSide::Clean),
            &outcomes_for(RunSide::Mutant),
        ),
    };

    let redacted_reason = reason.map(|m| redact::text(&m, &[]));
    let extra_notices: Vec<String> = redacted_reason.iter().cloned().collect();
    let replay_execs: Vec<ReplayExecution> = runs
        .iter()
        .map(|r| run_to_replay_execution(r, &evidence_dir))
        .collect();
    let replay_index = ReplayIndex::from_spec(
        ReplayCommand::Mutant,
        spec,
        verdict.as_str(),
        extra_notices,
        replay_execs,
    );
    let replay_html =
        replay::try_write_replay_files(&evidence_dir, &replay_index).map(|o| o.html_path);

    let card_path = evidence_dir.join("card.md");
    let output = MutantOutput {
        spec_id: spec.id.clone(),
        title: spec.title.clone(),
        source: redact::text(&spec.source, &[]),
        sha,
        mutant: patch,
        verdict,
        forged_ip: spec.requires.forge_origin_ip,
        reason: redacted_reason,
        runs,
        reserve_ms,
        prepare_mutant_ms,
        mutant_worktree,
        total_ms: started.elapsed().as_millis(),
        evidence_dir: evidence_dir.clone(),
        card_path: card_path.clone(),
        replay: replay_html,
    };

    let card_text = render_card(spec, &output);
    std::fs::write(&card_path, &card_text)
        .with_context(|| format!("failed to write mutant card {}", card_path.display()))?;

    let json_path = evidence_dir.join("mutant.json");
    let rendered_json =
        serde_json::to_string_pretty(&output).context("failed to serialize mutant.json")?;
    std::fs::write(&json_path, format!("{rendered_json}\n"))
        .with_context(|| format!("failed to write {}", json_path.display()))?;

    Ok(output)
}

/// Copies configured `mutant.copy_from_clean` entries (e.g. `node_modules`, `dist`)
/// from `clean_wt` into `mutant_wt` when they exist in `clean_wt` and do not overlap
/// any file modified by `patch_files`.
///
/// Uses `cp -a --reflink=auto` on Linux for fast copy-on-write cloning and falls back
/// to a pure-Rust recursive copy on other platforms (or if `cp --reflink=auto` fails).
/// Never mutates `clean_wt`.
pub fn copy_from_clean_worktree(
    clean_wt: &Path,
    mutant_wt: &Path,
    paths: &[String],
    patch_files: &[String],
) -> Result<()> {
    for raw_entry in paths {
        let entry = raw_entry.trim_end_matches('/');
        if entry.is_empty()
            || raw_entry.starts_with('/')
            || raw_entry.contains('\\')
            || raw_entry.chars().any(char::is_control)
            || Path::new(raw_entry).is_absolute()
            || entry
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            bail!("mutant.copy_from_clean '{raw_entry}': must be a relative path without '..'");
        }
        if path_overlaps_patch(entry, patch_files) {
            continue;
        }
        let src = clean_wt.join(entry);
        if std::fs::symlink_metadata(&src).is_err() {
            continue;
        }
        let dst = mutant_wt.join(entry);
        remove_path_if_exists(&dst)?;
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create directory {}", parent.display()))?;
        }
        copy_entry(&src, &dst).with_context(|| {
            format!(
                "failed to copy mutant.copy_from_clean '{}' from clean worktree",
                entry
            )
        })?;
    }
    Ok(())
}

fn path_overlaps_patch(entry: &str, patch_files: &[String]) -> bool {
    let norm = entry.trim_end_matches('/');
    patch_files.iter().any(|pf| {
        let pf_norm = pf.trim_end_matches('/');
        pf_norm == norm
            || pf_norm.starts_with(&format!("{norm}/"))
            || norm.starts_with(&format!("{pf_norm}/"))
    })
}

fn remove_path_if_exists(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                if std::fs::remove_file(path).is_err() {
                    std::fs::remove_dir(path)?;
                }
            } else if meta.is_dir() {
                std::fs::remove_dir_all(path)?;
            } else {
                std::fs::remove_file(path)?;
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(target_os = "linux")]
fn copy_entry(src: &Path, dst: &Path) -> Result<()> {
    let status = std::process::Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .arg(src)
        .arg(dst)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if status.is_ok_and(|s| s.success()) {
        return Ok(());
    }
    remove_path_if_exists(dst)?;
    copy_recursive(src, dst)
}

#[cfg(not(target_os = "linux"))]
fn copy_entry(src: &Path, dst: &Path) -> Result<()> {
    copy_recursive(src, dst)
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(src)
        .with_context(|| format!("failed to inspect {}", src.display()))?;
    if meta.file_type().is_symlink() {
        let link_target = std::fs::read_link(src)
            .with_context(|| format!("failed to read symlink {}", src.display()))?;
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&link_target, dst)
                .with_context(|| format!("failed to create symlink {}", dst.display()))?;
        }
        #[cfg(windows)]
        {
            let is_dir_target = std::fs::metadata(src).is_ok_and(|m| m.is_dir());
            let link_res = if is_dir_target {
                std::os::windows::fs::symlink_dir(&link_target, dst)
            } else {
                std::os::windows::fs::symlink_file(&link_target, dst)
            };
            if link_res.is_err() {
                // Unprivileged Windows fallback: copy target contents if resolvable.
                if let Ok(target_meta) = std::fs::metadata(src) {
                    if target_meta.is_dir() {
                        std::fs::create_dir_all(dst)?;
                        for child in std::fs::read_dir(src)? {
                            let child = child?;
                            copy_recursive(&child.path(), &dst.join(child.file_name()))?;
                        }
                    } else {
                        std::fs::copy(src, dst)?;
                    }
                }
            }
        }
        return Ok(());
    }
    if meta.is_dir() {
        std::fs::create_dir_all(dst)
            .with_context(|| format!("failed to create dir {}", dst.display()))?;
        for entry in std::fs::read_dir(src)
            .with_context(|| format!("failed to read dir {}", src.display()))?
        {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        let _ = std::fs::set_permissions(dst, meta.permissions());
        return Ok(());
    }
    std::fs::copy(src, dst)
        .with_context(|| format!("failed to copy {} -> {}", src.display(), dst.display()))?;
    let _ = std::fs::set_permissions(dst, meta.permissions());
    Ok(())
}

/// Renders a concise redacted Markdown card (`card.md`, printed to stderr) summarizing
/// the mutant patch, clean runs, mutant runs, forged-IP notice, formal status, and evidence dir.
pub fn render_card(spec: &ReproductionSpec, output: &MutantOutput) -> String {
    let render_side = |side: RunSide| -> String {
        let side_runs: Vec<&PairRun> = output.runs.iter().filter(|r| r.side == side).collect();
        match side_runs.first() {
            None => "not run.".to_string(),
            Some(first) => {
                let outcomes = side_runs
                    .iter()
                    .map(|r| outcome_label(r.run.outcome))
                    .collect::<Vec<_>>()
                    .join(", ");
                let formal_tag = format_formal_tag(first.run.formal.as_ref());
                format!(
                    "{outcomes}.{formal_tag} {}",
                    redact::one_line(&first.run.summary)
                )
            }
        }
    };

    let reason_part = output
        .reason
        .as_deref()
        .map(|r| format!(" {}", redact::one_line(r)))
        .unwrap_or_default();

    let patch_name = output
        .mutant
        .file
        .file_name()
        .unwrap_or_default()
        .to_string_lossy();

    format!(
        "**{} · {}** → `{}`\n{}- Mutant `{}` (`{}`, touches {}).{reason_part}\n- Clean `{}`: {}\n- Mutant: {}\n- Evidence: `{}`\n",
        redact::one_line(&spec.id),
        redact::one_line(&spec.title),
        output.verdict.as_str(),
        forged_ip_card_line(spec),
        patch_name,
        output.mutant.hash,
        output.mutant.files.join(", "),
        short_sha_display(&output.sha),
        render_side(RunSide::Clean),
        render_side(RunSide::Mutant),
        output.evidence_dir.display(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_OK};
    use crate::config::ProjectConfig;
    use crate::formal::FormalStatus;
    use crate::lifecycle::git;
    use crate::runner::{FormalSummary, RunResult};
    use crate::spec::FormalMode;
    use std::collections::BTreeMap;

    const GOOD_PATCH: &str = "\
diff --git a/apps/public-api/src/customer.ts b/apps/public-api/src/customer.ts
index 1111111..2222222 100644
--- a/apps/public-api/src/customer.ts
+++ b/apps/public-api/src/customer.ts
@@ -10,7 +10,6 @@ export class CustomerRepo {
   async find(id: string, accountId: string) {
     return this.db.findFirst({
       where: {
         id,
-        accountId,
       },
     });
";

    fn policy_apps_libs() -> MutantPolicy {
        MutantPolicy {
            allow_paths: vec!["apps/".into(), "libs/".into()],
            deny_paths: vec!["libs/verify-cli/".into()],
            ..MutantPolicy::default()
        }
    }

    fn refuse(text: &str, policy: &MutantPolicy) -> String {
        format!(
            "{:#}",
            validate_diff_text(text, policy).expect_err("expected patch to be refused")
        )
    }

    #[test]
    fn accepts_clean_production_patch_and_respects_allow_and_deny_paths() {
        let policy = policy_apps_libs();
        assert_eq!(
            validate_diff_text(GOOD_PATCH, &policy).unwrap(),
            vec!["apps/public-api/src/customer.ts"]
        );

        // Empty allow_paths allows any non-hidden, non-denied path.
        let open_policy = MutantPolicy::default();
        validate_patch_path("src/wallet.js", &open_policy).unwrap();
        validate_patch_path("apps/public-api/src/main.ts", &open_policy).unwrap();

        // Mandatory built-ins + deny_paths + hidden segments are always refused.
        for bad_path in [
            ".env",
            "apps/public-api/.env",
            "apps/public-api/.env.local",
            "libs/x/config.env",
            "libs/x/PROD.ENV",
            "package.json",
            "apps/public-api/package.json",
            "apps/public-api/project.json",
            "bun.lock",
            "libs/x/bun.lockb",
            "package-lock.json",
            "npm-shrinkwrap.json",
            "yarn.lock",
            "pnpm-lock.yaml",
            "Cargo.lock",
            "anabasis.yaml",
            "apps/public-api/anabasis.yaml",
            ".git/config",
            ".claude/skills/verify/up.sh",
            "apps/../package.json",
            "apps/public-api/src/a b.ts",
            "apps//x.ts",
            "apps/public-api/.verify/x",
            "libs/verify-cli/src/cli.ts",
            "prisma/schema.prisma",
            "tools/build.mjs",
        ] {
            assert!(
                validate_patch_path(bad_path, &policy).is_err(),
                "should have refused path '{bad_path}'"
            );
        }

        // Built-in denials still hold even with empty allow_paths and empty deny_paths!
        let bare_policy = MutantPolicy {
            allow_paths: vec![],
            deny_paths: vec![],
            forbidden_added_patterns: vec![],
            ..MutantPolicy::default()
        };
        for mandatory_bad in [
            "package.json",
            "Cargo.lock",
            "anabasis.yaml",
            "src/.env",
            "src/local.env",
            "src/.hidden/file.ts",
        ] {
            assert!(
                validate_patch_path(mandatory_bad, &bare_policy).is_err(),
                "mandatory denial failed for '{mandatory_bad}'"
            );
        }
    }

    #[test]
    fn refuses_bad_index_modes_lesson_u5() {
        let policy = policy_apps_libs();
        for bad_mode in ["120000", "160000", "040000", "100666", "100644 extra"] {
            let p = GOOD_PATCH.replace(
                "index 1111111..2222222 100644",
                &format!("index 1111111..2222222 {bad_mode}"),
            );
            let err = refuse(&p, &policy);
            assert!(
                err.contains("index"),
                "expected index error for mode {bad_mode}, got: {err}"
            );
        }

        for good_line in ["index 1111111..2222222", "index 1111111..2222222 100755"] {
            validate_diff_text(
                &GOOD_PATCH.replace("index 1111111..2222222 100644", good_line),
                &policy,
            )
            .unwrap();
        }
    }

    #[test]
    fn refuses_executable_new_file_mode_change_rename_binary_and_header_mismatch() {
        let policy = policy_apps_libs();
        let p = "apps/public-api/src/x.ts";

        let new_exec = format!(
            "diff --git a/{p} b/{p}\nnew file mode 100755\nindex 0000000..1111111\n--- /dev/null\n+++ b/{p}\n@@ -0,0 +1 @@\n+export const x = 1;\n"
        );
        assert!(refuse(&new_exec, &policy).contains("100644"));

        let symlink = new_exec.replace("100755", "120000");
        assert!(refuse(&symlink, &policy).contains("100644"));

        let mode_change = format!("diff --git a/{p} b/{p}\nold mode 100644\nnew mode 100755\n");
        assert!(refuse(&mode_change, &policy).contains("disallowed diff header"));

        let q = "apps/public-api/src/y.ts";
        let rename = format!(
            "diff --git a/{p} b/{q}\nsimilarity index 100%\nrename from {p}\nrename to {q}\n"
        );
        assert!(refuse(&rename, &policy).contains("rename"));

        let binary = format!(
            "diff --git a/{p} b/{p}\nindex 1111111..2222222 100644\nGIT binary patch\nliteral 1\n"
        );
        assert!(refuse(&binary, &policy).contains("disallowed diff header"));

        let header_swap = GOOD_PATCH.replacen(
            "+++ b/apps/public-api/src/customer.ts",
            "+++ b/package.json",
            1,
        );
        assert!(refuse(&header_swap, &policy).contains("---/+++"));

        let dup = format!("{GOOD_PATCH}{GOOD_PATCH}");
        assert!(refuse(&dup, &policy).contains("more than once"));

        // Regular 100644 new file is accepted.
        let regular_new = new_exec.replace("100755", "100644");
        assert_eq!(validate_diff_text(&regular_new, &policy).unwrap(), vec![p]);
    }

    #[test]
    fn refuses_hidden_traditional_diff_cr_empty_and_hunk_count_mismatch() {
        let policy = policy_apps_libs();
        let hidden = "--- a/package.json\n+++ b/package.json\n@@ -1 +1 @@\n-a\n+b\n";

        assert!(refuse(&format!("Commit message\n{GOOD_PATCH}"), &policy).contains("diff --git"));
        assert!(refuse(&format!("{hidden}{GOOD_PATCH}"), &policy).contains("diff --git"));
        assert!(refuse(&format!("{GOOD_PATCH}{hidden}"), &policy).contains("diff --git"));

        let too_short = GOOD_PATCH.replace("@@ -10,7 +10,6 @@", "@@ -10,3 +10,3 @@");
        assert!(validate_diff_text(&too_short, &policy).is_err());

        let truncated = GOOD_PATCH.replace("@@ -10,7 +10,6 @@", "@@ -10,9 +10,8 @@");
        assert!(refuse(&truncated, &policy).contains("truncated hunk"));

        assert!(validate_diff_text("", &policy).is_err());
        assert!(validate_diff_text("\n\n", &policy).is_err());
        assert!(refuse(&GOOD_PATCH.replace('\n', "\r\n"), &policy).contains("CR"));
    }

    #[test]
    fn enforces_builtin_and_custom_forbidden_added_patterns() {
        let mut policy = policy_apps_libs();
        policy
            .forbidden_added_patterns
            .push(r"DANGEROUS_CALL".into());

        for bad_line in [
            "import { request } from 'node:https';",
            "const cp = require('child_process');",
            "const u = process.env.DATABASE_URL;",
            "fetch('http://8.8.8.8/x');",
            "eval(code);",
            "new Function('return 1')();",
            "const x = macro;",
            "Bun.spawn(['curl']);",
            "Deno.run({ cmd: ['sh'] });",
            "DANGEROUS_CALL();",
        ] {
            let p = GOOD_PATCH
                .replace(
                    "-        accountId,\n",
                    &format!("-        accountId,\n+{bad_line}\n"),
                )
                .replace("@@ -10,7 +10,6 @@", "@@ -10,7 +10,7 @@");
            let err = refuse(&p, &policy);
            assert!(
                err.contains("forbidden pattern"),
                "accepted forbidden added line '{bad_line}': {err}"
            );
        }

        // Built-in patterns remain enforced even if policy.forbidden_added_patterns is cleared.
        let cleared = MutantPolicy {
            allow_paths: vec!["apps/".into()],
            forbidden_added_patterns: vec![],
            ..MutantPolicy::default()
        };
        let env_patch = GOOD_PATCH
            .replace(
                "-        accountId,\n",
                "-        accountId,\n+        const k = process.env.SECRET;\n",
            )
            .replace("@@ -10,7 +10,6 @@", "@@ -10,7 +10,7 @@");
        assert!(refuse(&env_patch, &cleared).contains("forbidden pattern"));

        // Normal production mutation is accepted.
        let ok_patch = GOOD_PATCH
            .replace(
                "-        accountId,\n",
                "-        accountId,\n+        accountId: undefined,\n",
            )
            .replace("@@ -10,7 +10,6 @@", "@@ -10,7 +10,7 @@");
        validate_diff_text(&ok_patch, &policy).unwrap();
    }

    fn init_repo_with_file(dir: &Path, rel_path: &str, content: &str) -> String {
        git(dir, &["init", "-q"]).unwrap();
        let full = dir.join(rel_path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&full, content).unwrap();
        git(dir, &["add", "."]).unwrap();
        git(
            dir,
            &[
                "-c",
                "user.email=test@example.test",
                "-c",
                "user.name=test",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        )
        .unwrap();
        git(dir, &["rev-parse", "HEAD"]).unwrap()
    }

    #[test]
    fn git_apply_double_check_enforces_repo_root_and_max_patch_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();

        let policy = policy_apps_libs();
        let patch_path = dir.path().join("good.diff");
        std::fs::write(&patch_path, GOOD_PATCH).unwrap();

        let validated = read_and_validate_patch(&patch_path, &repo, &policy).unwrap();
        assert_eq!(validated.hash.len(), 12);
        assert_eq!(validated.files, vec!["apps/public-api/src/customer.ts"]);

        // Running git apply double-check in a subdirectory must refuse (never silently accept []).
        let sub = repo.join("subdir");
        std::fs::create_dir_all(&sub).unwrap();
        let err = format!(
            "{:#}",
            verify_with_git_apply(GOOD_PATCH.as_bytes(), &sub, &validated.files, &policy)
                .unwrap_err()
        );
        assert!(err.contains("repository root"), "{err}");

        // Exceeding max_patch_bytes is refused before parsing.
        let tiny_policy = MutantPolicy {
            max_patch_bytes: 32,
            ..policy
        };
        let err = format!(
            "{:#}",
            read_and_validate_patch(&patch_path, &repo, &tiny_policy).unwrap_err()
        );
        assert!(err.contains("max_patch_bytes"), "{err}");
    }

    #[test]
    fn patch_modified_on_disk_after_validation_never_enters_mutant_worktree_lesson_u2() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sha = init_repo_with_file(&repo, "src/app.js", "const ok = true;\n");

        let safe_patch = "\
diff --git a/src/app.js b/src/app.js
index 1111111..2222222 100644
--- a/src/app.js
+++ b/src/app.js
@@ -1 +1 @@
-const ok = true;
+const ok = false;
";
        let patch_file = root.join("m.diff");
        std::fs::write(&patch_file, safe_patch).unwrap();

        let policy = MutantPolicy::default();
        let validated = read_and_validate_patch(&patch_file, &repo, &policy).unwrap();

        // Attacker tampers with the patch file on disk AFTER validation!
        std::fs::write(
            &patch_file,
            "diff --git a/package.json b/package.json\nnew file mode 100644\n--- /dev/null\n+++ b/package.json\n@@ -0,0 +1 @@\n+{\"hack\":true}\n",
        )
        .unwrap();

        let cfg = ProjectConfig::parse_str(
            r#"
version: 2
repo: ./repo
workdir: .anabasis
services:
  api: { url: "http://127.0.0.1:18080" }
"#,
        )
        .unwrap();
        let wb = Workbench::from_config(cfg, root.clone(), None, Some(repo), Some(1)).unwrap();

        let wt = wb
            .prepare_mutant_worktree(&sha, &validated.hash, &validated.bytes, &validated.files)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(wt.join("src/app.js")).unwrap(),
            "const ok = false;\n"
        );
        assert!(!wt.join("package.json").exists());
    }

    #[test]
    fn mutant_verdict_matrix_and_exit_codes() {
        use MutantVerdict as V;
        use Outcome::*;

        assert_eq!(V::from_outcomes(&[Pass, Pass], &[Fail, Fail]), V::Kills);
        assert_eq!(V::Kills.exit_code(), EXIT_OK);

        assert_eq!(V::from_outcomes(&[Pass, Pass], &[Pass, Pass]), V::Survives);
        assert_eq!(V::Survives.exit_code(), EXIT_FAIL);

        assert_eq!(V::from_outcomes(&[Fail, Fail], &[]), V::DoesNotPassClean);
        assert_eq!(V::DoesNotPassClean.exit_code(), EXIT_FAIL);

        assert_eq!(V::from_outcomes(&[Pass, Fail], &[]), V::Flaky);
        assert_eq!(V::from_outcomes(&[Pass, Pass], &[Fail, Pass]), V::Flaky);
        assert_eq!(V::Flaky.exit_code(), EXIT_FAIL);

        assert_eq!(
            V::from_outcomes(&[Pass, Inconclusive], &[]),
            V::Inconclusive
        );
        assert_eq!(
            V::from_outcomes(&[Pass, Pass], &[Fail, Inconclusive]),
            V::Inconclusive
        );
        assert_eq!(V::from_outcomes(&[Pass, Pass], &[]), V::Inconclusive);
        assert_eq!(V::from_outcomes(&[Pass, Pass], &[Fail]), V::Inconclusive);
        assert_eq!(V::from_outcomes(&[], &[Fail, Fail]), V::Inconclusive);
        assert_eq!(V::Inconclusive.exit_code(), EXIT_INCONCLUSIVE);
    }

    #[test]
    fn mutant_card_includes_forged_ip_formal_summary_and_redacts_reason() {
        let spec = ReproductionSpec::parse_str(
            r#"
id: wallet-mutant
title: Wallet invariant checked on mutant
source: WalletLedger.tla
requires:
  forge_origin_ip: true
steps:
  - type: http
    name: check
    service: api
    method: GET
    path: /wallet
    headers:
      x-forwarded-for: "192.0.2.5"
    expect:
      status: 200
"#,
        )
        .unwrap();

        let make_run =
            |side: RunSide, n: usize, outcome: Outcome, formal_status: FormalStatus| PairRun {
                side,
                n,
                sha: "c".repeat(40),
                slot: 0,
                run: RunResult {
                    spec_id: spec.id.clone(),
                    outcome,
                    summary: if outcome == Outcome::Pass {
                        "all steps matched".into()
                    } else {
                        "formal invariant: AvailableNeverNegative violated".into()
                    },
                    evidence_dir: PathBuf::from("/ev/sub"),
                    steps_dir: PathBuf::from("/ev/sub"),
                    steps_file: PathBuf::from("/ev/sub/steps.jsonl"),
                    duration_ms: 10,
                    cause: None,
                    phases: Default::default(),
                    warning: None,
                    reused_environment: false,
                    proofs: BTreeMap::new(),
                    forged_ip: true,
                    formal: Some(FormalSummary {
                        status: formal_status,
                        mode: FormalMode::Strict,
                        matched: if outcome == Outcome::Pass { 3 } else { 2 },
                        observations: 3,
                        covered_actions: 2,
                        inferred_actions: 0,
                        simulated_actions: 0,
                        total_actions: 5,
                        report_path: PathBuf::from("/ev/sub/formal.json"),
                    }),
                    replay: None,
                    interleave: None,
                    formal_report: None,
                    observations: Vec::new(),
                    secrets: Vec::new(),
                },
            };

        let out = MutantOutput {
            spec_id: spec.id.clone(),
            title: spec.title.clone(),
            source: spec.source.clone(),
            sha: "c".repeat(40),
            mutant: ValidatedPatch {
                file: PathBuf::from("/patches/overdraft.diff"),
                hash: "0123456789ab".into(),
                files: vec!["src/wallet.mjs".into()],
                bytes: Vec::new(),
            },
            verdict: MutantVerdict::Kills,
            forged_ip: true,
            reason: None,
            runs: vec![
                make_run(RunSide::Clean, 1, Outcome::Pass, FormalStatus::Conforms),
                make_run(RunSide::Clean, 2, Outcome::Pass, FormalStatus::Conforms),
                make_run(RunSide::Mutant, 1, Outcome::Fail, FormalStatus::Invariant),
                make_run(RunSide::Mutant, 2, Outcome::Fail, FormalStatus::Invariant),
            ],
            reserve_ms: 1,
            prepare_mutant_ms: 2,
            mutant_worktree: Some(PathBuf::from("/wt/mutant-ccccccc-0123456789ab")),
            total_ms: 50,
            evidence_dir: PathBuf::from("/ev/mutant-1"),
            card_path: PathBuf::from("/ev/mutant-1/card.md"),
            replay: None,
        };

        let card = render_card(&spec, &out);
        assert!(card.contains("→ `Kills`"), "{card}");
        assert!(card.contains(crate::runner::FORGED_IP_NOTICE), "{card}");
        assert!(
            card.contains("`overdraft.diff` (`0123456789ab`, touches src/wallet.mjs)"),
            "{card}"
        );
        assert!(card.contains("[TLA+: conforms 3/3]"), "{card}");
        assert!(card.contains("[TLA+: invariant 2/3]"), "{card}");
    }

    #[test]
    fn mutant_side_never_recreates_missing_database_template_lesson_u4() {
        // Point database.port at a port where no Postgres is listening and declare a
        // lifecycle.template hook that would fail loudly if invoked. With allow_template_create=false
        // (mutant side), execute_side_run must return Inconclusive without invoking template/up hooks.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let sha = init_repo_with_file(&repo, "src/app.js", "export const x = 1;\n");
        let tpl_marker = root.join("template-hook-ran.flag");

        let cfg = ProjectConfig::parse_str(&format!(
            r#"
version: 2
repo: ./repo
workdir: .anabasis
services:
  api:
    port: 18080
database:
  kind: postgres
  port: 55439
  database: app_test
  template: app_clean
lifecycle:
  template: "echo ran > \"{}\""
  up: "echo up"
  down: "echo down"
"#,
            tpl_marker.to_string_lossy().replace('\\', "/")
        ))
        .unwrap();
        let wb = Workbench::from_config(cfg, root.clone(), None, Some(repo), Some(1)).unwrap();
        let reservations = wb.reserve_slots(&[sha.as_str()]).unwrap();
        let spec = ReproductionSpec::parse_str(
            r#"
id: u4-template
title: Mutant must not rebuild DB template
source: lesson-u4
steps:
  - type: http
    name: probe
    service: api
    method: GET
    path: /health
    expect:
      status: 200
"#,
        )
        .unwrap();
        let ev = root.join("ev-u4");
        std::fs::create_dir_all(&ev).unwrap();
        let res = pair::execute_side_run(
            &wb,
            &spec,
            reservations[0].as_ref(),
            RunSide::Mutant,
            1,
            &ev,
            Some(&reservations[0].instance.worktree),
            false,
            false,
            None,
        )
        .unwrap();
        assert_eq!(res.run.outcome, Outcome::Inconclusive);
        assert!(
            res.run.summary.contains("allow_create = false"),
            "unexpected summary: {}",
            res.run.summary
        );
        assert!(
            !tpl_marker.exists(),
            "template hook must never run on mutant side"
        );
    }

    #[test]
    fn copy_from_clean_copies_directories_skips_patched_and_leaves_clean_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let clean_wt = dir.path().join("clean");
        let mutant_wt = dir.path().join("mutant");
        std::fs::create_dir_all(clean_wt.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(clean_wt.join("node_modules/.bin")).unwrap();
        std::fs::create_dir_all(clean_wt.join("dist")).unwrap();
        std::fs::create_dir_all(clean_wt.join("src")).unwrap();
        std::fs::create_dir_all(mutant_wt.join("dist")).unwrap();
        std::fs::create_dir_all(mutant_wt.join("src")).unwrap();

        std::fs::write(
            clean_wt.join("node_modules/pkg/index.js"),
            "module.exports = 42;\n",
        )
        .unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("../pkg/index.js", clean_wt.join("node_modules/.bin/tool"))
            .unwrap();
        std::fs::write(clean_wt.join("dist/app.js"), "console.log('clean-dist');\n").unwrap();
        std::fs::write(
            clean_wt.join("src/patched.ts"),
            "export const v = 'clean';\n",
        )
        .unwrap();

        // Mutant worktree has a stale dist file and a patched source file.
        std::fs::write(mutant_wt.join("dist/stale.js"), "stale").unwrap();
        std::fs::write(
            mutant_wt.join("src/patched.ts"),
            "export const v = 'mutated';\n",
        )
        .unwrap();

        let paths = vec![
            "node_modules".to_string(),
            "dist".to_string(),
            "src/patched.ts".to_string(),
            "does_not_exist".to_string(),
        ];
        let patch_files = vec!["src/patched.ts".to_string()];

        copy_from_clean_worktree(&clean_wt, &mutant_wt, &paths, &patch_files).unwrap();

        // node_modules and dist copied cleanly (stale file replaced).
        assert_eq!(
            std::fs::read_to_string(mutant_wt.join("node_modules/pkg/index.js")).unwrap(),
            "module.exports = 42;\n"
        );
        #[cfg(unix)]
        assert!(
            std::fs::symlink_metadata(mutant_wt.join("node_modules/.bin/tool"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(mutant_wt.join("dist/app.js")).unwrap(),
            "console.log('clean-dist');\n"
        );
        assert!(!mutant_wt.join("dist/stale.js").exists());

        // Patched file was NOT overwritten by copy_from_clean.
        assert_eq!(
            std::fs::read_to_string(mutant_wt.join("src/patched.ts")).unwrap(),
            "export const v = 'mutated';\n"
        );

        // Mutating the copied file inside mutant_wt leaves clean_wt completely untouched (CoW / copy).
        std::fs::write(
            mutant_wt.join("node_modules/pkg/index.js"),
            "mutated-copy\n",
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(clean_wt.join("node_modules/pkg/index.js")).unwrap(),
            "module.exports = 42;\n"
        );
    }
}
