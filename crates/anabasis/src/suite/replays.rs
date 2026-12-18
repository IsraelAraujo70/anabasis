//! Safe replay copying and `failed_step` extraction for non-passing suite items.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::formal::{FormalReport, FormalStatus};
use crate::redact;
use crate::replay;

use super::report::{SuiteItem, formal_status_label};
use super::scheduler::SuiteStatus;

/// Maximum file size copied for `replay.html` or `replay.md` (64 MiB).
const MAX_REPLAY_COPY_BYTES: u64 = 64 << 20;

/// Maximum file size read for `steps.jsonl` when extracting `failed_step` (64 MiB).
const MAX_STEPS_READ_BYTES: u64 = 64 << 20;

/// Identifies where a non-passing spec stopped: either a concrete step mismatch/error
/// from `steps.jsonl` or a TLA+ formal conformance failure.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FailedStep {
    /// `"step"` for a concrete step mismatch/error, or `"formal"` for a TLA+ failure.
    pub source: String,
    /// Step index (`0` for environment/lifecycle/fixture pre-steps, `1..=N` for spec steps,
    /// or `None` if a formal failure has no linked concrete step).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// Concrete step name or formal invariant/spec name.
    pub name: String,
    /// Concrete step `type` (`"http"`, `"sql"`, `"lifecycle"`, ...) or formal status
    /// (`"mismatch"`, `"invariant"`, `"error"`, ...).
    pub kind: String,
    /// Redacted reason explaining why the step or formal check failed.
    pub reason: String,
    /// Raw redacted `steps.jsonl` line or failed formal observation (when available).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Value>,
}

impl FailedStep {
    pub fn redacted(&self) -> Self {
        Self {
            source: redact::text(&self.source, &[]),
            index: self.index,
            name: redact::text(&self.name, &[]),
            kind: redact::text(&self.kind, &[]),
            reason: redact::text(&self.reason, &[]),
            evidence: self.evidence.as_ref().map(|v| redact::value(v, &[])),
        }
    }
}

/// Resolves a source artifact inside `evidence_dir` strictly without following
/// symlinks or escaping `evidence_dir`.
fn resolve_safe_source_file(
    evidence_dir: &Path,
    candidate: &Path,
    expected_name: &str,
    max_bytes: u64,
) -> Result<PathBuf> {
    if candidate.file_name().and_then(|s| s.to_str()) != Some(expected_name) {
        bail!(
            "refusing artifact '{}': expected filename '{expected_name}'",
            candidate.display()
        );
    }

    let base_sym = std::fs::symlink_metadata(evidence_dir).with_context(|| {
        format!(
            "failed to inspect evidence directory '{}'",
            evidence_dir.display()
        )
    })?;
    if base_sym.file_type().is_symlink() || !base_sym.is_dir() {
        bail!(
            "refusing evidence directory '{}': must be a non-symlink directory",
            evidence_dir.display()
        );
    }
    let base_canon = evidence_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize evidence directory '{}'",
            evidence_dir.display()
        )
    })?;

    let sym_meta = std::fs::symlink_metadata(candidate)
        .with_context(|| format!("failed to inspect artifact '{}'", candidate.display()))?;
    if sym_meta.file_type().is_symlink() {
        bail!(
            "refusing to read symlink artifact '{}' (symlink escape rejected)",
            candidate.display()
        );
    }
    if !sym_meta.is_file() {
        bail!(
            "refusing artifact '{}': not a regular file",
            candidate.display()
        );
    }
    if sym_meta.len() > max_bytes {
        bail!(
            "refusing artifact '{}': {} bytes exceeds limit of {max_bytes} bytes",
            candidate.display(),
            sym_meta.len()
        );
    }

    let real = candidate
        .canonicalize()
        .with_context(|| format!("failed to canonicalize artifact '{}'", candidate.display()))?;
    if !real.starts_with(&base_canon) {
        bail!(
            "refusing artifact '{}': resolves outside evidence directory '{}' (symlink escape rejected)",
            candidate.display(),
            evidence_dir.display()
        );
    }
    Ok(real)
}

/// Ensures `<out_dir>/replays` exists as a real non-symlink directory contained inside `out_dir`,
/// and that destination files are not pre-existing symlinks.
fn prepare_safe_replays_dir(out_dir: &Path) -> Result<PathBuf> {
    let out_canon = out_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize suite output directory '{}'",
            out_dir.display()
        )
    })?;
    let replays_dir = out_dir.join("replays");
    if replays_dir.exists() || std::fs::symlink_metadata(&replays_dir).is_ok() {
        let meta = std::fs::symlink_metadata(&replays_dir)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!(
                "refusing destination '{}': must be a non-symlink directory",
                replays_dir.display()
            );
        }
    } else {
        std::fs::create_dir(&replays_dir).with_context(|| {
            format!(
                "failed to create replays directory '{}'",
                replays_dir.display()
            )
        })?;
    }
    let replays_canon = replays_dir.canonicalize()?;
    if !replays_canon.starts_with(&out_canon) {
        bail!(
            "refusing destination '{}': resolves outside suite output directory",
            replays_dir.display()
        );
    }
    Ok(replays_dir)
}

pub(super) fn ensure_destination_not_symlink(dest: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            bail!(
                "refusing to overwrite symlink destination '{}'",
                dest.display()
            );
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn is_safe_replay_id(id: &str) -> bool {
    !id.is_empty()
        && id != "."
        && id != ".."
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Extracts [`FailedStep`] for a non-passing item from its `steps.jsonl` (first line with
/// `verdict != "match"`) or, if all concrete steps matched, from its non-conforming
/// [`FormalReport`].
pub fn extract_failed_step(
    evidence_dir: Option<&Path>,
    steps_file: Option<&Path>,
    formal_report: Option<&FormalReport>,
) -> Option<FailedStep> {
    if let (Some(ev_dir), Some(steps_path)) = (evidence_dir, steps_file)
        && let Ok(safe_steps) =
            resolve_safe_source_file(ev_dir, steps_path, "steps.jsonl", MAX_STEPS_READ_BYTES)
        && let Ok(raw) = std::fs::read_to_string(&safe_steps)
    {
        for line in raw.lines() {
            let Ok(parsed) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(verdict) = parsed.get("verdict").and_then(Value::as_str) else {
                continue;
            };
            if verdict != "match" {
                let index = parsed
                    .get("step")
                    .and_then(Value::as_u64)
                    .and_then(|n| usize::try_from(n).ok());
                let name = parsed
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("unnamed step")
                    .to_string();
                let kind = parsed
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                let reason = parsed
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or(verdict)
                    .to_string();
                return Some(
                    FailedStep {
                        source: "step".to_string(),
                        index,
                        name,
                        kind,
                        reason,
                        evidence: Some(redact::value(&parsed, &[])),
                    }
                    .redacted(),
                );
            }
        }
    }

    if let Some(report) = formal_report
        && report.status != FormalStatus::Conforms
    {
        let diag = report.diagnostics.as_ref();
        let status_label = formal_status_label(report.status);
        let name = diag
            .and_then(|d| d.step_name.clone())
            .or_else(|| diag.and_then(|d| d.invariant_name.clone()))
            .unwrap_or_else(|| format!("formal:{status_label}"));
        return Some(
            FailedStep {
                source: "formal".to_string(),
                index: diag.and_then(|d| d.step_index),
                name,
                kind: status_label.to_string(),
                reason: report.message.clone(),
                evidence: diag.and_then(|d| d.failed_observation.clone()),
            }
            .redacted(),
        );
    }

    None
}

/// For every non-passing item (`Fail`, `Flaky`, `Inconclusive`), extracts `failed_step`
/// and safely copies `replay.html` + `replay.md` to `<out_dir>/replays/<id>.{html,md}`.
///
/// Passing (`Pass`) and unstarted (`NotRun`) items never copy replays or carry `failed_step`.
/// Symlinks or files escaping the evidence directory are rejected without losing suite results,
/// and partial copies are cleaned up immediately.
pub fn collect_failed_replays(out_dir: &Path, items: &mut [SuiteItem]) {
    for item in items.iter_mut() {
        if matches!(item.status, SuiteStatus::Pass | SuiteStatus::NotRun) {
            item.replay = None;
            item.failed_step = None;
            continue;
        }

        item.failed_step = extract_failed_step(
            item.attempt_evidence_dir.as_deref(),
            item.evidence.as_deref(),
            item.attempt_formal_report.as_ref(),
        );

        let (Some(ev_dir), Some(html_src)) = (
            item.attempt_evidence_dir.as_deref(),
            item.attempt_replay_html.as_deref(),
        ) else {
            continue;
        };

        if !is_safe_replay_id(&item.id) {
            item.replay = None;
            eprintln!(
                "anabasis: replay for '{}' was not copied: unsafe spec id for filename",
                redact::text(&item.id, &[])
            );
            continue;
        }

        let rel_html = format!("replays/{}.html", item.id);
        let dest_html = out_dir.join("replays").join(format!("{}.html", item.id));
        let dest_md = out_dir.join("replays").join(format!("{}.md", item.id));

        let copy_pair = || -> Result<()> {
            let safe_html = resolve_safe_source_file(
                ev_dir,
                html_src,
                replay::HTML_FILE,
                MAX_REPLAY_COPY_BYTES,
            )?;
            let md_src = html_src.with_file_name(replay::MARKDOWN_FILE);
            let safe_md = resolve_safe_source_file(
                ev_dir,
                &md_src,
                replay::MARKDOWN_FILE,
                MAX_REPLAY_COPY_BYTES,
            )?;

            prepare_safe_replays_dir(out_dir)?;
            ensure_destination_not_symlink(&dest_html)?;
            ensure_destination_not_symlink(&dest_md)?;

            std::fs::copy(&safe_html, &dest_html).with_context(|| {
                format!(
                    "failed to copy {} to {}",
                    safe_html.display(),
                    dest_html.display()
                )
            })?;
            std::fs::copy(&safe_md, &dest_md).with_context(|| {
                format!(
                    "failed to copy {} to {}",
                    safe_md.display(),
                    dest_md.display()
                )
            })?;
            Ok(())
        };

        match copy_pair() {
            Ok(()) => {
                item.replay = Some(rel_html);
            }
            Err(err) => {
                let _ = std::fs::remove_file(&dest_html);
                let _ = std::fs::remove_file(&dest_md);
                item.replay = None;
                eprintln!(
                    "anabasis: replay for '{}' was not copied: {}",
                    redact::text(&item.id, &[]),
                    redact::text(&format!("{err:#}"), &[])
                );
            }
        }
    }
}
