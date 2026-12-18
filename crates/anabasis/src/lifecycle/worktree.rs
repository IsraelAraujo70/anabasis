use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use anyhow::{Context, Result, anyhow, bail};

use crate::config::MAX_SLOTS_LIMIT;
use crate::provider;

use super::Workbench;
use super::context::SlotContext;
use super::state::{MutantRecord, MutantSlotGuard, read_mutant_marker, validate_mutant_lock_name};
use super::util::short_sha;

impl Workbench {
    // -------------------------------------------------------------------------
    // Git & Worktree management
    // -------------------------------------------------------------------------

    /// Resolves `sha_ref` to a full commit SHA inside `self.repo`, fetching from
    /// `origin` if needed.
    pub fn resolve_sha(&self, sha_ref: &str) -> Result<String> {
        let repo = self.repo.as_deref().ok_or_else(|| {
            anyhow!("git ref '{sha_ref}' requires Level 2 configuration with 'repo' (or --repo)")
        })?;
        let target = format!("{sha_ref}^{{commit}}");
        if let Ok(full) = git(repo, &["rev-parse", "--verify", "-q", &target]) {
            return Ok(full);
        }
        let _ = git(repo, &["fetch", "-q", "origin"]);
        if let Ok(full) = git(repo, &["rev-parse", "--verify", "-q", &target]) {
            return Ok(full);
        }
        let _ = git(repo, &["fetch", "-q", "origin", sha_ref]);
        git(repo, &["rev-parse", "--verify", "-q", &target])
            .with_context(|| format!("git commit '{sha_ref}' not found in {}", repo.display()))
    }

    /// Candidate clean worktree paths for `sha`:
    /// `<workdir>/worktrees/<sha7>`, `<workdir>/worktrees/<sha7>-2`, ...
    pub fn clean_worktree_candidates(&self, sha: &str) -> Vec<PathBuf> {
        let short = short_sha(sha);
        let base = self.worktrees_dir();
        (1..=usize::from(MAX_SLOTS_LIMIT))
            .map(|k| {
                if k == 1 {
                    base.join(short)
                } else {
                    base.join(format!("{short}-{k}"))
                }
            })
            .collect()
    }

    /// Creates or reuses a detached git worktree at `worktree` pinned to `sha`.
    ///
    /// If `worktree` exists without a `.git` file (remnant of an interrupted `worktree add`)
    /// or was manually deleted, removes the remnant, runs `git worktree prune`, and recreates
    /// the worktree cleanly.
    pub fn ensure_worktree(&self, sha: &str, worktree: &Path) -> Result<()> {
        let repo = self.repo.as_deref().ok_or_else(|| {
            anyhow!("creating a git worktree requires Level 2 configuration with 'repo'")
        })?;
        if !worktree.join(".git").exists() {
            if worktree.exists() {
                std::fs::remove_dir_all(worktree).with_context(|| {
                    format!("failed to clean incomplete worktree {}", worktree.display())
                })?;
            }
            if let Some(parent) = worktree.parent() {
                std::fs::create_dir_all(parent)?;
            }
            git(repo, &["worktree", "prune"])?;
            let wt_str = worktree.to_string_lossy();
            git(repo, &["worktree", "add", "--detach", &wt_str, sha])?;
        }
        let head = git(worktree, &["rev-parse", "HEAD"])?;
        if head != sha {
            bail!(
                "worktree {} is at commit {head}, expected {sha}",
                worktree.display()
            );
        }
        Ok(())
    }

    /// Prepares a clean worktree at `ctx.worktree`: creates/reuses the git worktree,
    /// verifies that it has no uncommitted or untracked non-ignored files, and runs
    /// `lifecycle.prepare` once per SHA.
    pub fn prepare_clean_worktree(&self, ctx: &SlotContext) -> Result<()> {
        self.ensure_worktree(&ctx.sha, &ctx.worktree)?;
        verify_clean_worktree(&ctx.worktree)?;

        let stamp = self.prepare_stamp_path(&ctx.worktree);
        if std::fs::read_to_string(&stamp).ok().as_deref() != Some(ctx.sha.as_str()) {
            if let Some(hook) = self
                .config
                .lifecycle
                .as_ref()
                .and_then(|l| l.prepare.as_ref())
            {
                self.run_hook(
                    "prepare",
                    hook,
                    ctx,
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &BTreeMap::new(),
                    &[],
                )?;
            }
            if let Some(parent) = stamp.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&stamp, &ctx.sha)?;
        }
        Ok(())
    }

    pub(super) fn prepare_stamp_path(&self, worktree: &Path) -> PathBuf {
        let name = worktree
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("worktree");
        self.worktrees_dir().join(format!(".prepared-{name}"))
    }

    pub(super) fn build_stamp_path(&self, worktree: &Path) -> PathBuf {
        let name = worktree
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("worktree");
        self.worktrees_dir().join(format!(".built-{name}"))
    }

    // -------------------------------------------------------------------------
    // Mutant worktree & orphan slot marker helpers (reusable by Slice 5)
    // -------------------------------------------------------------------------

    /// Deterministic mutant worktree path (`<workdir>/mutants/mutant-<sha7>-<patch_hash>`).
    pub fn mutant_worktree_path(&self, sha: &str, patch_hash: &str) -> PathBuf {
        self.mutants_dir()
            .join(format!("mutant-{}-{patch_hash}", short_sha(sha)))
    }

    /// Lock file name for a mutant worktree inside `<workdir>/slots/`.
    pub fn mutant_lock_name(sha: &str, patch_hash: &str) -> String {
        format!("mutant-{}-{patch_hash}.lock", short_sha(sha))
    }

    /// Acquires the exclusive lock for a mutant worktree (`<workdir>/slots/mutant-<sha7>-<hash>.lock`).
    pub fn lock_mutant(&self, sha: &str, patch_hash: &str) -> Result<(File, String)> {
        let lock_name = Self::mutant_lock_name(sha, patch_hash);
        let file = self.open_lock_file(&lock_name)?;
        file.lock()
            .with_context(|| format!("failed to acquire mutant lock {lock_name}"))?;
        Ok((file, lock_name))
    }

    /// Creates or reuses a mutant worktree at `sha`, resets tracked/untracked state,
    /// applies the validated `patch_bytes`, and verifies that only `expected_files` changed.
    pub fn prepare_mutant_worktree(
        &self,
        sha: &str,
        patch_hash: &str,
        patch_bytes: &[u8],
        expected_files: &[String],
    ) -> Result<PathBuf> {
        let worktree = self.mutant_worktree_path(sha, patch_hash);
        {
            let _general = self.acquire_general_lock()?;
            std::fs::create_dir_all(self.mutants_dir())?;
            self.ensure_worktree(sha, &worktree)?;
        }

        git(&worktree, &["reset", "-q", "--hard", "HEAD"])?;
        git(&worktree, &["clean", "-fdq"])?;

        let applied = git_with_stdin(
            &worktree,
            &["apply", "--whitespace=nowarn", "-"],
            patch_bytes,
        )?;
        if !applied.status.success() {
            bail!(
                "mutant patch does not apply cleanly on {}: {}",
                short_sha(sha),
                String::from_utf8_lossy(&applied.stderr).trim()
            );
        }

        let mut changed: Vec<String> = [
            git(&worktree, &["diff", "--name-only", "HEAD"])?,
            git(&worktree, &["ls-files", "--others", "--exclude-standard"])?,
        ]
        .iter()
        .flat_map(|s| s.lines().filter(|l| !l.is_empty()).map(str::to_string))
        .collect();
        let mut declared = expected_files.to_vec();
        changed.sort();
        declared.sort();
        if changed != declared {
            bail!(
                "after applying mutant patch, changed files were {changed:?}, expected {declared:?}"
            );
        }

        Ok(worktree)
    }

    /// Records that a mutant worktree is running on `slot` before starting its services
    /// or fake providers. Returns an RAII [`MutantSlotGuard`] that tears down mutant
    /// services/providers and deletes the marker on completion or early error.
    pub fn register_mutant_on_slot(
        &self,
        slot: u8,
        worktree: &Path,
        sha: &str,
        lock_name: &str,
    ) -> Result<MutantSlotGuard> {
        validate_mutant_lock_name(lock_name)?;
        let marker_path = self.mutant_marker_path(slot)?;
        let record = MutantRecord {
            worktree: worktree.to_path_buf(),
            lock_name: lock_name.to_string(),
            sha: sha.to_string(),
        };
        let tmp_path = marker_path.with_extension("mutant.tmp");
        std::fs::write(&tmp_path, serde_json::to_string_pretty(&record)?)?;
        std::fs::rename(&tmp_path, &marker_path)?;
        Ok(MutantSlotGuard {
            workbench: self.clone(),
            slot,
            record,
            marker_path,
            finished: false,
        })
    }

    /// Cleans up orphan mutant markers belonging to `lock_name` across all slots.
    /// Caller must hold the mutant lock named `lock_name`.
    pub fn cleanup_mutant_leftovers(&self, lock_name: &str) -> Result<()> {
        validate_mutant_lock_name(lock_name)?;
        for slot in 0..MAX_SLOTS_LIMIT {
            let marker = self.mutant_marker_path(slot)?;
            if let Some(record) = read_mutant_marker(&marker)?
                && record.lock_name == lock_name
            {
                self.teardown_mutant_record(slot, &record, &marker)?;
            }
        }
        Ok(())
    }

    pub(super) fn teardown_mutant_record(
        &self,
        slot: u8,
        record: &MutantRecord,
        marker_path: &Path,
    ) -> Result<()> {
        let pids_dir = self.provider_pids_dir(slot, &record.worktree)?;
        provider::cleanup_leftovers(&pids_dir)?;

        if record.worktree.exists()
            && let Some(down_hook) = self.config.lifecycle.as_ref().and_then(|l| l.down.as_ref())
        {
            let ctx = SlotContext::new(
                &self.config,
                slot,
                &record.sha,
                self.workdir.clone(),
                record.worktree.clone(),
            )?;
            self.run_hook(
                "down",
                down_hook,
                &ctx,
                &BTreeMap::new(),
                &BTreeMap::new(),
                &BTreeMap::new(),
                &[],
            )?;
        }

        match std::fs::remove_file(marker_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

// -----------------------------------------------------------------------------
// Git, Postgres, Process, and Randomness helpers
// -----------------------------------------------------------------------------

/// Runs `git -C <dir> <args...>` and returns trimmed stdout on success.
pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("failed to execute git {}", args.join(" ")))?;
    if !output.status.success() {
        bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Runs `git -C <dir> <args...>` piping `input` to stdin on a dedicated thread
/// (avoiding pipe deadlocks on large outputs) and returns the raw [`Output`].
pub fn git_with_stdin(dir: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn git {}", args.join(" ")))?;
    let mut stdin = child.stdin.take().expect("piped git stdin");
    let data = input.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&data));
    let output = child.wait_with_output()?;
    let write_res = writer
        .join()
        .map_err(|_| anyhow!("git stdin writer thread panicked"))?;
    if output.status.success() {
        write_res?;
    }
    Ok(output)
}

/// Verifies that `worktree` has no modified tracked files and no non-ignored untracked
/// files (`git status --porcelain --untracked-files=all` is empty).
pub fn verify_clean_worktree(worktree: &Path) -> Result<()> {
    let status = git(
        worktree,
        &["status", "--porcelain", "--untracked-files=all"],
    )?;
    if !status.is_empty() {
        bail!(
            "clean worktree {} has uncommitted or untracked files:\n{status}",
            worktree.display()
        );
    }
    Ok(())
}
