//! Level 1 & Level 2 instance lifecycle manager (`anabasis run --sha`, `anabasis down`,
//! and reusable clean-run orchestration for `pair`, `mutant`, and `run <DIR>`).
//!
//! Responsibilities:
//! - Concurrent slot allocation (`0..slots`) with cross-platform exclusive file locks
//!   (`std::fs::File::try_lock` / `lock`) under `<workdir>/slots/slot-<n>.lock`.
//! - Deterministic port shifting (`slot 0 -> 0`; `slot n >= 1 -> base + step * n`) and
//!   template rendering for `slots.env`, service/DB/Redis endpoints, and lifecycle hooks.
//! - Git worktree lifecycle (`<workdir>/worktrees/<sha7>`, auto-prune on missing `.git`,
//!   clean-worktree verification) plus reusable helpers for mutant worktrees and orphan
//!   mutant slot markers (`<workdir>/slots/slot-<n>.mutant`) with RAII `Drop` cleanup
//!   and automatic recovery on subsequent slot acquisition.
//! - Parameterized lifecycle hook execution (`prepare`, `build`, `template`, `up`, `down`,
//!   `reset`, `teardown`) with timeout enforcement, dead-proxy precedence, generated
//!   `{{env_file}}`, and redacted output capture.
//! - Optional Postgres template DB creation/cloning (`COMMENT ON DATABASE` SHA stamping,
//!   `allow_create` guard so mutant runs never recreate templates) with unprivileged SQL
//!   role provisioning (`NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS`)
//!   and Redis `FLUSHALL` on reset.
//! - Post-`up` service healthcheck + dead-proxy verification and `anabasis down` teardown.

mod context;
mod database;
mod mysql;
mod process;
mod retry;
mod run;
mod state;
mod util;
mod warm;
mod worktree;

#[cfg(test)]
mod tests;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::{MAX_SLOTS_LIMIT, ProjectConfig};
use crate::containers::RunningContainers;

/// Default maximum characters kept from lifecycle hook output when reporting errors.
pub(super) const HOOK_OUTPUT_CAP: usize = 4_000;

/// Wait interval when all matching slots are currently held by other processes.
pub(super) const SLOT_WAIT_INTERVAL: Duration = Duration::from_secs(2);

/// Default TCP readiness timeout when a service has a port but no HTTP healthcheck.
pub(super) const DEFAULT_PORT_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

pub use context::SlotContext;
pub(crate) use context::is_run_name;
pub(crate) use database::postgres_dsn;
pub use database::{TemplateStatus, validate_pg_ident};
pub(crate) use process::run_command_with_timeout;
pub use state::{MutantSlotGuard, SlotInstance, SlotReservation};
pub use util::{absolutize_path, create_unique_dir, random_hex_32, utc_timestamp};
pub(crate) use util::{
    attach_run_replay, hex_encode, push_unique, resolve_under, sha256_hex, short_prefix, short_sha,
    utc_date_and_time,
};
pub use warm::WarmEnvironment;
pub use worktree::{git, git_with_stdin, verify_clean_worktree};

// -----------------------------------------------------------------------------
// Clean-run options & Workbench
// -----------------------------------------------------------------------------

/// Options passed to [`Workbench::run_once`] by `run`, `pair`, and `mutant`.
#[derive(Debug, Clone)]
pub struct RunOnceOptions<'a> {
    /// Git commit/ref to test (Level 2). `None` runs Level 1 (or `HEAD` when a Level 2
    /// repo is configured without an explicit `--sha`).
    pub sha: Option<&'a str>,
    /// Pre-reserved slot to reuse (used by `pair`, `mutant`, `run <DIR>`).
    pub reservation: Option<&'a SlotReservation>,
    /// Optional suite-scoped running containers to reuse across specs on the same worker/slot.
    pub reused_containers: Option<&'a RunningContainers>,
    /// Optional worktree override (used by `mutant` to run inside a mutant worktree on
    /// an already-reserved clean slot).
    pub worktree_override: Option<&'a Path>,
    /// Whether `ensure_template` is permitted to create/rebuild the Postgres template DB.
    /// Mutant runs MUST set this to `false` (Lesson U4).
    pub allow_template_create: bool,
    /// Optional output directory for run evidence (`steps.jsonl`, `formal.json`, etc.).
    pub out_dir: Option<&'a Path>,
    /// Directory containing the spec YAML (added to formal search roots).
    pub spec_dir: Option<&'a Path>,
    /// Skip formal TLA+ conformance checking (`--no-formal`).
    pub skip_formal: bool,
    /// Force running `lifecycle.build` before `lifecycle.up` (e.g. on mutant worktrees).
    pub run_build: bool,
    /// Generate `replay.json`, `replay.html`, and `replay.md` inside `evidence_dir` when finished.
    /// Standalone `anabasis run` leaves this `true`; `pair` and `mutant` set this `false`
    /// so they emit one combined replay at the parent evidence directory.
    pub generate_replay: bool,
    /// Reusable environment of the caller (`lifecycle.reuse_environment`): a suite worker or an
    /// `explore`, which also hold the slot (`reservation`) it lives on. `pair` and `mutant` always
    /// start from scratch, and a run inside a mutant worktree (`worktree_override`) ignores it.
    pub warm: Option<&'a WarmEnvironment>,
    /// With `warm`: start a brand-new environment instead of reusing the kept one. The suite
    /// sets it on the repeat of a failed first attempt, so a failure seen in a reused
    /// environment is checked in a clean one and the two results are classified together.
    pub fresh_environment: bool,
    /// Repeat in a brand-new environment, here and not in the caller, a run that did not pass in
    /// a reused one. The schedules of an `interleave` always do.
    pub confirm_reused: bool,
    /// Without `warm`: keep the services between the schedules of an `interleave`, when
    /// `lifecycle.reuse_environment` is on.
    pub reuse_between_schedules: bool,
    /// Leave in the evidence of a run that did not pass what its services wrote in their logs.
    pub service_logs: bool,
}

impl Default for RunOnceOptions<'_> {
    fn default() -> Self {
        Self {
            sha: None,
            reservation: None,
            reused_containers: None,
            worktree_override: None,
            allow_template_create: true,
            out_dir: None,
            spec_dir: None,
            skip_formal: false,
            run_build: false,
            generate_replay: true,
            warm: None,
            fresh_environment: false,
            confirm_reused: false,
            reuse_between_schedules: false,
            service_logs: false,
        }
    }
}

/// Unified Level 1 & Level 2 lifecycle orchestrator.
#[derive(Debug, Clone)]
pub struct Workbench {
    pub config: ProjectConfig,
    pub config_dir: PathBuf,
    pub workdir: PathBuf,
    pub repo: Option<PathBuf>,
    pub slots: u8,
}

impl Workbench {
    /// Where the files of the project are looked for: its repository, and the folder of
    /// `anabasis.yaml`.
    pub(crate) fn search_roots(&self) -> Vec<PathBuf> {
        let mut roots = Vec::new();
        if let Some(repo) = self.repo.as_ref().filter(|repo| repo.is_dir()) {
            push_unique(&mut roots, repo);
        }
        push_unique(&mut roots, &self.config_dir);
        roots
    }

    /// Builds a [`Workbench`] from a validated [`ProjectConfig`] and optional CLI overrides.
    pub fn from_config(
        config: ProjectConfig,
        config_dir: PathBuf,
        workdir_override: Option<PathBuf>,
        repo_override: Option<PathBuf>,
        slots_override: Option<u8>,
    ) -> Result<Self> {
        let config_dir = absolutize_path(&config_dir)?;
        let workdir = match workdir_override {
            Some(w) => absolutize_path(&w)?,
            None => absolutize_path(&resolve_under(&config_dir, &config.workdir))?,
        };
        let repo = match repo_override {
            Some(r) => Some(absolutize_path(&r)?),
            None => config
                .repo
                .as_deref()
                .map(|r| absolutize_path(&resolve_under(&config_dir, r)))
                .transpose()?,
        };

        let max_slots = config
            .slots
            .as_ref()
            .map(|s| s.max)
            .unwrap_or(MAX_SLOTS_LIMIT);
        let default_slots = config.slots.as_ref().map(|s| s.default).unwrap_or(1);
        let slots = match slots_override {
            Some(0) => bail!("--slots must be at least 1"),
            Some(n) if n > max_slots => {
                bail!("--slots ({n}) exceeds configured slots.max ({max_slots})")
            }
            Some(n) if n > MAX_SLOTS_LIMIT => {
                bail!("--slots ({n}) exceeds hard limit ({MAX_SLOTS_LIMIT})")
            }
            Some(n) => n,
            None => default_slots,
        };

        Ok(Self {
            config,
            config_dir,
            workdir,
            repo,
            slots,
        })
    }

    /// Directory where evidence runs are stored by default.
    pub fn evidence_root(&self) -> PathBuf {
        self.workdir.join("evidence")
    }

    /// Directory storing slot locks, slot JSON state, env files, and orphan mutant markers.
    pub fn slots_dir(&self) -> Result<PathBuf> {
        let dir = self.workdir.join("slots");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create slots dir {}", dir.display()))?;
        Ok(dir)
    }

    /// Directory storing clean git worktrees (`<workdir>/worktrees/<sha7>`).
    pub fn worktrees_dir(&self) -> PathBuf {
        self.workdir.join("worktrees")
    }

    /// Directory storing mutant git worktrees (`<workdir>/mutants/<sha7>-<hash>`).
    pub fn mutants_dir(&self) -> PathBuf {
        self.workdir.join("mutants")
    }

    pub(super) fn slot_lock_path(&self, slot: u8) -> Result<PathBuf> {
        Ok(self.slots_dir()?.join(format!("slot-{slot}.lock")))
    }

    pub(super) fn slot_state_path(&self, slot: u8) -> Result<PathBuf> {
        Ok(self.slots_dir()?.join(format!("slot-{slot}.json")))
    }

    pub(super) fn slot_env_file_path(&self, slot: u8) -> Result<PathBuf> {
        Ok(self.slots_dir()?.join(format!("slot-{slot}.env")))
    }

    /// Path to the orphan mutant marker for `slot` (`<workdir>/slots/slot-<n>.mutant`).
    pub fn mutant_marker_path(&self, slot: u8) -> Result<PathBuf> {
        Ok(self.slots_dir()?.join(format!("slot-{slot}.mutant")))
    }

    /// Directory where fake provider PIDs are tracked for a slot or worktree.
    pub fn provider_pids_dir(&self, slot: u8, worktree: &Path) -> Result<PathBuf> {
        let is_mutant = worktree.starts_with(self.mutants_dir());
        if is_mutant {
            let name = worktree
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("mutant");
            Ok(self.slots_dir()?.join(format!("mutant-pids-{name}")))
        } else {
            Ok(self.slots_dir()?.join(format!("slot-{slot}-providers")))
        }
    }

    pub(super) fn open_lock_file(&self, name: &str) -> Result<File> {
        let path = self.slots_dir()?.join(name);
        File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open lock file {}", path.display()))
    }

    pub(super) fn acquire_general_lock(&self) -> Result<File> {
        let file = self.open_lock_file("general.lock")?;
        file.lock()
            .context("failed to acquire general slot coordinator lock")?;
        Ok(file)
    }
}
