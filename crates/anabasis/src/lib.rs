//! Checks a TLA+ model of a backend, holds the running service to it, and keeps
//! what breaks as a YAML regression.
//!
//! See `docs/contract.md` for the complete specification of `anabasis.yaml`,
//! reproduction YAML specs, `formal:` trace projections, and CLI exit codes.

pub(crate) use anabasis_core::markdown;
pub use anabasis_core::{cause, config, env_guard, exit, json_match, redact, spec};
pub use anabasis_flow as flow;
pub use anabasis_formal::{formal, tla_check};

pub mod aws;
pub mod chaos;
pub mod cli;
pub mod compare;
pub mod containers;
pub mod explore;
pub mod flow_run;
pub mod init;
pub mod interleave;
pub mod lifecycle;
pub mod mcp;
pub mod mutant;
pub mod mutant_suite;
mod mysql_db;
pub mod pair;
pub mod pr_proof;
pub mod provider;
pub mod redis;
mod removed;
pub mod replay;
pub mod runner;
pub mod stand_in;
pub mod suite;
pub mod synthesize;

#[cfg(test)]
#[path = "../tests/support/live_env.rs"]
pub(crate) mod live_env;
#[cfg(test)]
#[path = "../tests/support/ports.rs"]
mod test_ports;
