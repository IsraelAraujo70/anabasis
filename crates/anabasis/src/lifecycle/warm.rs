//! Reusable environment when `lifecycle.reuse_environment` is on.
//!
//! A suite worker, a search of `interleave` or an `explore` keeps the services started for one
//! run alive for the next run that asks for *exactly* the same environment. Everything that
//! carries state anabasis can reset still goes back to clean between runs: the database is
//! re-cloned from its template, Redis is flushed, service logs are truncated,
//! `lifecycle.reset_reused` (or `reset`) runs, and fake providers are stopped and started again.
//! What it cannot reset is memory inside the services, which is why reuse is opt-in.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::json;

use crate::containers::RunningContainers;
use crate::interleave::{self, PgProxy};
use crate::runner;
use crate::spec::ReproductionSpec;

use super::Workbench;
use super::process::{Level2ServicesGuard, SlotManagedChild, stop_managed_children};

/// The long-lived parts of one started environment. Dropping it tears everything down:
/// managed services are stopped, `lifecycle.down` runs (via the guard), containers are removed.
pub(super) struct WarmParts {
    pub(super) up_guard: Option<Level2ServicesGuard>,
    pub(super) managed_children: Vec<SlotManagedChild>,
    pub(super) containers: RunningContainers,
    /// The proxy the services were started with. It goes last: they talk to it until they stop.
    pub(super) pg_proxy: Option<Arc<PgProxy>>,
}

impl WarmParts {
    pub(super) fn cold() -> Self {
        Self {
            up_guard: None,
            managed_children: Vec::new(),
            containers: RunningContainers::empty(),
            pg_proxy: None,
        }
    }
}

impl Drop for WarmParts {
    fn drop(&mut self) {
        // Field drops that follow: `up_guard` (runs `lifecycle.down`), `containers`, `pg_proxy`.
        stop_managed_children(&mut self.managed_children);
    }
}

struct WarmSlot {
    key: String,
    parts: WarmParts,
}

/// Holder for the reusable environment of one suite worker, search or `explore`. Not shared across threads.
#[derive(Default)]
pub struct WarmEnvironment {
    slot: RefCell<Option<WarmSlot>>,
    /// Why a run here was repeated in a new environment, when the environment was to blame.
    repeated: RefCell<Option<String>>,
}

impl std::fmt::Debug for WarmEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WarmEnvironment")
            .field("key", &self.slot.borrow().as_ref().map(|s| s.key.clone()))
            .finish()
    }
}

impl WarmEnvironment {
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` while a started environment is being kept for the next run.
    pub fn is_warm(&self) -> bool {
        self.slot.borrow().is_some()
    }

    pub(super) fn note_repeat(&self, why: &str) {
        *self.repeated.borrow_mut() = Some(why.to_string());
    }

    /// Why a run since the last call was already repeated because the environment failed.
    pub(crate) fn take_repeat(&self) -> Option<String> {
        self.repeated.borrow_mut().take()
    }

    /// Tears down any kept environment.
    pub fn discard(&self) {
        drop(self.slot.borrow_mut().take());
    }

    /// Hands out the kept environment when it was started for exactly `key`; otherwise tears
    /// it down (its ports and containers would collide with a different environment).
    pub(super) fn take_matching(&self, key: &str) -> Option<WarmParts> {
        let slot = self.slot.borrow_mut().take()?;
        if slot.key == key {
            Some(slot.parts)
        } else {
            None
        }
    }

    pub(super) fn store(&self, key: String, parts: WarmParts) {
        *self.slot.borrow_mut() = Some(WarmSlot { key, parts });
    }
}

impl Workbench {
    /// `true` when `lifecycle.reuse_environment` is on and this is a Level 2 configuration.
    pub fn reuse_environment_enabled(&self) -> bool {
        self.config.is_level2()
            && self
                .config
                .lifecycle
                .as_ref()
                .is_some_and(|l| l.reuse_environment)
    }

    /// Identity of the environment a spec needs: the services that run, env, flags, fake
    /// providers, chaos providers, and the commit. Two specs with the same key can share
    /// one started environment.
    pub fn environment_key(&self, spec: &ReproductionSpec, sha: &str) -> String {
        let services = runner::infer_required_services(spec, &self.config);
        environment_key_for(spec, sha, &services)
    }
}

pub(super) fn environment_key_for(
    spec: &ReproductionSpec,
    sha: &str,
    required_services: &[String],
) -> String {
    // The order a spec lists its services in says nothing.
    let services: BTreeSet<&String> = required_services.iter().collect();
    json!({
        "sha": sha,
        "services": services,
        "flags": spec.requires.flags,
        "env": spec.requires.env,
        "providers": spec.requires.providers,
        "chaos_providers": spec.requires.chaos_providers,
        "stand_ins": (spec.requires.stand_ins.iter())
            .map(|s| (&s.name, &s.env_var))
            .collect::<Vec<_>>(),
        // Keeps a spec whose services talk to the proxy apart from the ones that can share.
        "interleave": interleave::is_used(spec),
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taking_with_a_different_key_discards_the_kept_environment() {
        let warm = WarmEnvironment::new();
        warm.store("a".into(), WarmParts::cold());
        assert!(warm.is_warm());
        assert!(warm.take_matching("b").is_none());
        assert!(
            !warm.is_warm(),
            "a mismatching key must tear the old one down"
        );
    }

    #[test]
    fn taking_with_the_same_key_hands_it_out_once() {
        let warm = WarmEnvironment::new();
        warm.store("a".into(), WarmParts::cold());
        assert!(warm.take_matching("a").is_some());
        assert!(warm.take_matching("a").is_none());
    }
}
