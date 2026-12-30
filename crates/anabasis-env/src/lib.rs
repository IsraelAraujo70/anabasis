//! Everything that a run needs around the service under test, and that is not a step: the slots, the
//! worktrees and the databases of `anabasis.yaml` (`lifecycle`), the containers, the fake providers,
//! the stand-ins of a flow file, Redis, AWS and the chaos proxies.
//!
//! This crate does not know what a run is. It depends on `anabasis-core` for the config and the
//! specs, and on `anabasis-interleave` for the proxy of the database; the runs that use it are in
//! `anabasis-runner`.

pub use anabasis_core::{cause, config, env_guard, exit, json_match, markdown, redact, spec};
pub use anabasis_interleave as interleave;
pub use anabasis_interleave::mysql_db;

pub mod aws;
pub mod chaos;
pub mod containers;
pub mod lifecycle;
pub mod provider;
pub mod redis;
pub mod services;
pub mod shell;
pub mod stand_in;

/// Maximum HTTP response payload accepted (20 MiB).
pub const MAX_RESPONSE_BYTES: u64 = 20 << 20;

#[cfg(test)]
#[path = "../../anabasis/tests/support/live_env.rs"]
pub mod live_env;
#[cfg(test)]
#[path = "../../anabasis/tests/support/ports.rs"]
mod test_ports;
