//! Pre-validation and discovery for `anabasis mutant` with a folder (exit 3 before touching
//! any slot, lock, or worktree).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::config::MutantPolicy;
use crate::lifecycle::Workbench;
use crate::mutant::{self, ValidatedPatch};
use crate::spec::ReproductionSpec;
use crate::suite::{self, LoadedSpec};

/// Validates `--min-score` / `--min-formal-score` percentage bounds (`0.0..=100.0`).
pub fn validate_score_threshold(flag: &str, value: Option<f64>) -> Result<Option<f64>> {
    match value {
        None => Ok(None),
        Some(pct) if pct.is_finite() && (0.0..=100.0).contains(&pct) => Ok(Some(pct)),
        Some(pct) => bail!("{flag} must be a finite percentage in 0.0..=100.0, got {pct}"),
    }
}

/// Discovers and strictly pre-validates every `*.diff` file in `mutants_dir`
/// (non-recursive, sorted alphabetically by filename) against `policy` and `repo`.
/// A path to one patch file is that patch alone.
///
/// Any invalid directory, empty patch set, escaping/broken symlink, or single patch
/// violating `MutantPolicy` causes the entire suite to be refused (exit `3`) before
/// any slot or worktree is touched.
pub fn discover_and_validate_mutants(
    mutants_dir: &Path,
    repo: &Path,
    policy: &MutantPolicy,
) -> Result<Vec<(String, ValidatedPatch)>> {
    let dir_meta = std::fs::metadata(mutants_dir).with_context(|| {
        format!(
            "mutants directory '{}' is not accessible",
            mutants_dir.display()
        )
    })?;
    if dir_meta.is_file() {
        let name = mutants_dir.file_name().unwrap_or(mutants_dir.as_os_str());
        let patch = mutant::read_and_validate_patch(mutants_dir, repo, policy)?;
        return Ok(vec![(name.to_string_lossy().into_owned(), patch)]);
    }
    let dir_canon = mutants_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize mutants directory '{}'",
            mutants_dir.display()
        )
    })?;

    let mut entries: Vec<PathBuf> = std::fs::read_dir(mutants_dir)
        .with_context(|| format!("failed to read mutants directory {}", mutants_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("failed to enumerate {}", mutants_dir.display()))?
        .into_iter()
        .map(|e| e.path())
        .collect();
    entries.sort_by(|a, b| a.file_name().cmp(&b.file_name()));

    let mut errors = Vec::new();
    let mut diff_files = Vec::new();

    for path in entries {
        let ext = path.extension().and_then(|e| e.to_str());
        if ext != Some("diff") {
            continue;
        }
        let sym_meta = match std::fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: cannot inspect entry ({e})", path.display()));
                continue;
            }
        };
        if sym_meta.file_type().is_symlink() {
            match path.canonicalize() {
                Err(_) => {
                    errors.push(format!(
                        "{}: broken symlink in mutants directory",
                        path.display()
                    ));
                    continue;
                }
                Ok(real) if !real.starts_with(&dir_canon) => {
                    errors.push(format!(
                        "{}: symlink points outside mutants directory",
                        path.display()
                    ));
                    continue;
                }
                Ok(_) => {}
            }
        }
        let meta = match std::fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: unreadable patch file ({e})", path.display()));
                continue;
            }
        };
        if !meta.is_file() {
            errors.push(format!(
                "{}: is not a readable regular file",
                path.display()
            ));
            continue;
        }
        diff_files.push(path);
    }

    if diff_files.is_empty() && errors.is_empty() {
        bail!(
            "no mutant patches (*.diff) found in '{}'",
            mutants_dir.display()
        );
    }

    let mut validated = Vec::with_capacity(diff_files.len());
    for file in diff_files {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
            .unwrap_or_else(|| file.display().to_string());
        match mutant::read_and_validate_patch(&file, repo, policy) {
            Ok(patch) => validated.push((name, patch)),
            Err(err) => errors.push(format!("{name}: {err:#}")),
        }
    }

    if !errors.is_empty() {
        bail!(
            "mutants refused ({} patch error(s)):\n  - {}",
            errors.len(),
            errors.join("\n  - ")
        );
    }

    Ok(validated)
}

/// Loads and validates a `.yaml` spec, a file of tests, or a directory of them.
pub(super) fn load_target_specs(
    spec_target: &Path,
    workbench: &Workbench,
) -> Result<(Vec<LoadedSpec>, bool)> {
    let meta = std::fs::metadata(spec_target)
        .with_context(|| format!("spec target '{}' is not accessible", spec_target.display()))?;
    if meta.is_dir() || suite::is_file_of_tests(spec_target) {
        let (specs, _skipped) = suite::discover_and_validate_specs(spec_target, &workbench.config)?;
        Ok((specs, meta.is_dir()))
    } else if meta.is_file() {
        crate::flow::not_here(spec_target)?;
        let ext = spec_target.extension().and_then(|e| e.to_str());
        if ext != Some("yaml") {
            bail!(
                "spec target '{}' must be a .yaml spec file or a directory",
                spec_target.display()
            );
        }
        let spec = ReproductionSpec::load_for(spec_target, &workbench.config)?;
        let loaded = LoadedSpec {
            id: spec.id.clone(),
            file: spec_target.to_path_buf(),
            spec,
        };
        Ok((vec![loaded], false))
    } else {
        bail!(
            "spec target '{}' is neither a regular file nor a directory",
            spec_target.display()
        );
    }
}
