use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::context::SlotContext;
use super::util::now_millis;
use super::{SLOT_WAIT_INTERVAL, Workbench};

// -----------------------------------------------------------------------------
// Persisted slot state & orphan mutant tracking
// -----------------------------------------------------------------------------

/// Persisted metadata for an allocated slot at `<workdir>/slots/slot-<n>.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlotInstance {
    pub slot: u8,
    pub sha: String,
    pub worktree: PathBuf,
    pub updated_at_ms: u128,
}

/// Result of non-blocking slot selection: locked reservations plus evicted old instances.
type SlotSelection = (Vec<Arc<SlotReservation>>, Vec<SlotInstance>);

/// Active slot reservation holding an exclusive OS file lock on `slot-<n>.lock`.
/// Dropping the reservation explicitly unlocks and closes the OS lock (and a crash
/// or `SIGKILL` still releases it when the kernel closes the fd).
#[derive(Debug)]
pub struct SlotReservation {
    pub instance: SlotInstance,
    pub context: SlotContext,
    _lock: File,
}

impl Drop for SlotReservation {
    fn drop(&mut self) {
        // Explicitly call `unlock()` (`flock(LOCK_UN)`) before closing the fd so the OS
        // lock on the underlying open file description is released immediately even if a
        // sibling thread concurrently `fork()`s a child process that briefly inherits the
        // fd before `exec()` closes `O_CLOEXEC`. On crash/`SIGKILL`, closing all fds to
        // the open file description still releases the lock.
        let _ = self._lock.unlock();
    }
}

/// Marker stored at `<workdir>/slots/slot-<n>.mutant` while a mutant worktree may
/// have running services or fake providers on slot `n`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct MutantRecord {
    pub(super) worktree: PathBuf,
    pub(super) lock_name: String,
    pub(super) sha: String,
}

/// RAII guard for a mutant registered on a clean slot.
///
/// On normal completion ([`MutantSlotGuard::finish`]) or early error (`Drop`),
/// stops the mutant's fake providers and services and removes the slot marker.
/// If the process dies without running `Drop` (e.g. `SIGKILL`), the marker remains
/// so the next process acquiring that slot automatically cleans up the remnants
/// (Lesson U1).
#[derive(Debug)]
pub struct MutantSlotGuard {
    pub(super) workbench: Workbench,
    pub(super) slot: u8,
    pub(super) record: MutantRecord,
    pub(super) marker_path: PathBuf,
    pub(super) finished: bool,
}

impl MutantSlotGuard {
    /// Tears down mutant services/providers and removes the slot marker, returning
    /// any error to the caller.
    pub fn finish(mut self) -> Result<()> {
        self.finished = true;
        self.workbench
            .teardown_mutant_record(self.slot, &self.record, &self.marker_path)
    }
}

impl Drop for MutantSlotGuard {
    fn drop(&mut self) {
        if !self.finished
            && let Err(e) =
                self.workbench
                    .teardown_mutant_record(self.slot, &self.record, &self.marker_path)
        {
            eprintln!(
                "anabasis: failed to tear down mutant {} on slot {} ({e:#}); next slot reservation will retry",
                self.record.worktree.display(),
                self.slot
            );
        }
    }
}

impl Workbench {
    // -------------------------------------------------------------------------
    // Concurrent Slot Allocation (`0..slots`)
    // -------------------------------------------------------------------------

    /// Reads all persisted slot instances from `<workdir>/slots/slot-*.json`.
    pub fn list_slot_instances(&self) -> Result<Vec<SlotInstance>> {
        let slots_dir = self.slots_dir()?;
        let mut instances = Vec::new();
        for entry in std::fs::read_dir(&slots_dir)? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with("slot-") && name.ends_with(".json") {
                let raw = std::fs::read_to_string(&path)
                    .with_context(|| format!("failed to read slot state {}", path.display()))?;
                let inst: SlotInstance = serde_json::from_str(&raw)
                    .with_context(|| format!("invalid slot state JSON in {}", path.display()))?;
                instances.push(inst);
            }
        }
        instances.sort_by_key(|i| i.slot);
        Ok(instances)
    }

    pub(super) fn write_slot_instance(&self, inst: &SlotInstance) -> Result<()> {
        let path = self.slot_state_path(inst.slot)?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(inst)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    pub(super) fn remove_slot_instance(&self, slot: u8) -> Result<()> {
        for path in [self.slot_state_path(slot)?, self.slot_env_file_path(slot)?] {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Tries to acquire an exclusive non-blocking lock on `slot` (`slot-<n>.lock`).
    ///
    /// Returns `Ok(None)` if another process holds the slot lock or holds a mutant lock
    /// for an orphan mutant marker on this slot. If an orphan mutant marker is found and
    /// its mutant lock is free, cleans up the mutant's remnants automatically before
    /// returning the slot lock.
    pub fn try_lock_slot(&self, slot: u8) -> Result<Option<File>> {
        let path = self.slot_lock_path(slot)?;
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open slot lock {}", path.display()))?;

        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
        }

        let marker = self.mutant_marker_path(slot)?;
        if let Some(record) = read_mutant_marker(&marker)? {
            let mutant_lock = self.open_lock_file(&record.lock_name)?;
            match mutant_lock.try_lock() {
                Ok(()) => {
                    self.teardown_mutant_record(slot, &record, &marker)?;
                }
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
            }
        }

        Ok(Some(file))
    }

    /// Reserves one locked slot per requested SHA (blocking until all slots are available).
    ///
    /// Allocation is all-or-nothing (no deadlock between concurrent multi-SHA callers like
    /// `pair`), reuses unlocked slots already at the same SHA first, prefers free slots next,
    /// and evicts the least-recently-used unlocked slot last. Repeated SHAs in `shas` share
    /// the same reservation.
    pub fn reserve_slots(&self, shas: &[&str]) -> Result<Vec<Arc<SlotReservation>>> {
        let mut warned = false;
        loop {
            let general = self.acquire_general_lock()?;
            if let Some(reservations) = self.try_reserve_slots(shas)? {
                let mut prepared: Vec<PathBuf> = Vec::new();
                for res in &reservations {
                    if prepared.contains(&res.instance.worktree) {
                        continue;
                    }
                    if self.repo.is_some() {
                        self.prepare_clean_worktree(&res.context)?;
                    }
                    let updated = SlotInstance {
                        updated_at_ms: now_millis(),
                        ..res.instance.clone()
                    };
                    self.write_slot_instance(&updated)?;
                    prepared.push(res.instance.worktree.clone());
                }
                return Ok(reservations);
            }
            drop(general);
            if !warned {
                eprintln!(
                    "anabasis: all {} slot(s) are currently in use; waiting for one to become free",
                    self.slots
                );
                warned = true;
            }
            std::thread::sleep(SLOT_WAIT_INTERVAL);
        }
    }

    /// Single non-blocking attempt to choose, lock, and evict slots for `shas`.
    /// Caller must hold `general.lock` (or call in single-threaded tests).
    pub fn try_reserve_slots(&self, shas: &[&str]) -> Result<Option<Vec<Arc<SlotReservation>>>> {
        let Some((reservations, evict)) = self.choose_slots(shas)? else {
            return Ok(None);
        };
        for old in evict {
            self.teardown_slot_instance(&old)?;
        }
        Ok(Some(reservations))
    }

    fn choose_slots(&self, shas: &[&str]) -> Result<Option<SlotSelection>> {
        let mut distinct: Vec<&str> = Vec::new();
        for &sha in shas {
            if !distinct.contains(&sha) {
                distinct.push(sha);
            }
        }
        if distinct.len() > usize::from(self.slots) {
            bail!(
                "{} distinct SHA(s) cannot fit in {} slot(s) (--slots / slots.default)",
                distinct.len(),
                self.slots
            );
        }

        let occupied = self.list_slot_instances()?;
        let mut assigned: Vec<(&str, Arc<SlotReservation>)> = Vec::new();
        let is_taken = |slot: u8, assigned: &[(&str, Arc<SlotReservation>)]| {
            assigned.iter().any(|(_, r)| r.instance.slot == slot)
        };

        // Pass 1: reuse an unlocked slot already holding this exact SHA.
        for &sha in &distinct {
            for inst in occupied
                .iter()
                .filter(|i| i.sha == sha && i.slot < self.slots)
            {
                if is_taken(inst.slot, &assigned) {
                    continue;
                }
                if let Some(lock) = self.try_lock_slot(inst.slot)? {
                    let context = SlotContext::new(
                        &self.config,
                        inst.slot,
                        &inst.sha,
                        self.workdir.clone(),
                        inst.worktree.clone(),
                    )?;
                    assigned.push((
                        sha,
                        Arc::new(SlotReservation {
                            instance: inst.clone(),
                            context,
                            _lock: lock,
                        }),
                    ));
                    break;
                }
            }
        }

        // Pass 2: assign free slots first, then evict least-recently-used unlocked slots
        // (preferring slots holding SHAs outside the current request).
        let mut evict: Vec<SlotInstance> = Vec::new();
        for &sha in &distinct {
            if assigned.iter().any(|(s, _)| *s == sha) {
                continue;
            }
            let mut chosen: Option<(u8, File)> = None;
            for slot in 0..self.slots {
                if is_taken(slot, &assigned) || occupied.iter().any(|i| i.slot == slot) {
                    continue;
                }
                if let Some(lock) = self.try_lock_slot(slot)? {
                    chosen = Some((slot, lock));
                    break;
                }
            }
            if chosen.is_none() {
                let mut candidates: Vec<&SlotInstance> = occupied
                    .iter()
                    .filter(|i| i.slot < self.slots && !is_taken(i.slot, &assigned))
                    .collect();
                candidates.sort_by_key(|i| (distinct.contains(&i.sha.as_str()), i.updated_at_ms));
                for old in candidates {
                    if let Some(lock) = self.try_lock_slot(old.slot)? {
                        evict.push(old.clone());
                        chosen = Some((old.slot, lock));
                        break;
                    }
                }
            }

            let Some((slot, lock)) = chosen else {
                return Ok(None);
            };

            let worktree = if self.repo.is_some() {
                self.clean_worktree_candidates(sha)
                    .into_iter()
                    .find(|cand| {
                        !occupied
                            .iter()
                            .any(|i| i.worktree == *cand && !evict.iter().any(|e| e.slot == i.slot))
                            && !assigned.iter().any(|(_, r)| r.instance.worktree == *cand)
                    })
                    .context("no free worktree directory available for SHA")?
            } else {
                self.config_dir.clone()
            };

            let instance = SlotInstance {
                slot,
                sha: sha.to_string(),
                worktree: worktree.clone(),
                updated_at_ms: now_millis(),
            };
            let context =
                SlotContext::new(&self.config, slot, sha, self.workdir.clone(), worktree)?;
            assigned.push((
                sha,
                Arc::new(SlotReservation {
                    instance,
                    context,
                    _lock: lock,
                }),
            ));
        }

        let ordered = shas
            .iter()
            .map(|sha| {
                assigned
                    .iter()
                    .find(|(s, _)| s == sha)
                    .map(|(_, r)| Arc::clone(r))
                    .expect("every requested SHA received a slot")
            })
            .collect();

        Ok(Some((ordered, evict)))
    }
}

pub(super) fn read_mutant_marker(path: &Path) -> Result<Option<MutantRecord>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let record: MutantRecord = serde_json::from_str(&text)
        .with_context(|| format!("invalid mutant marker JSON at {}", path.display()))?;
    validate_mutant_lock_name(&record.lock_name)
        .with_context(|| format!("invalid mutant marker {}", path.display()))?;
    Ok(Some(record))
}

pub(super) fn validate_mutant_lock_name(name: &str) -> Result<()> {
    if !(name.starts_with("mutant-")
        && name.ends_with(".lock")
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains(".."))
    {
        bail!("invalid mutant lock name '{name}'");
    }
    Ok(())
}
