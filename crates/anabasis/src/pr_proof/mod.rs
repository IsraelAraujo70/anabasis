//! Pull request summary (`anabasis pr-proof`, frozen): gathers reports into
//! `pr-proof.json` + GitHub-safe `pr-proof.md`, with the SHA-256 of each file,
//! and audits them for leaked secrets.
//!
//! The hashes are not a signature. They show that the bundle and the files it
//! lists have not changed since it was built, not who built it or that the
//! results are true: an edited `suite.json` built again is VERIFIED.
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

mod delta;
mod hash;
mod markdown;
mod schema;
#[cfg(test)]
mod tests;

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::mutant_suite::MutantSuiteOutput;
use crate::redact;
use crate::suite::SuiteOutput;

pub use self::delta::compute_formal_coverage_deltas;
pub use self::hash::compute_bundle_sha256_from_value;
pub use self::schema::{
    AuditRule, EvidenceDigest, EvidenceKind, ExploreShrunkRepro, ExploreSummary, FORMAT_VERSION,
    FormalCoverageSection, FormalModelDelta, JSON_FILE, LayerStatus, MARKDOWN_FILE,
    MAX_PR_PROOF_MARKDOWN_CHARS, MutantSuiteSummary, MutantSummary, PairSummary, PrProofBundle,
    PrProofOptions, PrProofStatus, PrProofVerification, RedactionAudit, RedactionFinding,
    RemainingWitness, ReplayLink, SuiteSummary,
};

use self::delta::{
    combine_overall_status, evaluate_mutant_suite_layer, mutant_verdict_status,
    pair_verdict_status, summarize_explore, summarize_suite,
};
use self::hash::{
    ArtifactCollector, MAX_EVIDENCE_FILE_BYTES, is_valid_sha256_hex, resolve_manifest_path,
    scan_bytes_for_secrets, sha256_hex,
};
use self::schema::{ExploreEvidenceInput, MutantEvidenceInput, PairEvidenceInput};

// -----------------------------------------------------------------------------
// Public entry points: `build_pr_proof` & `verify_pr_proof`
// -----------------------------------------------------------------------------

/// Compiles, hashes, audits for secret leaks, and writes `pr-proof.json`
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
///    detect a change in `pr-proof.json` since it was built.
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
                "file changed since the bundle was built: '{}' ({}): expected sha256={} ({} bytes), got sha256={} ({} bytes)",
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
