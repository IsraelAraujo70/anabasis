//! Checks a TLA+ model of a backend, holds the running service to it, and keeps
//! what breaks as a YAML regression.
//!
//! See `docs/contract.md` for the complete specification of `anabasis.yaml`,
//! reproduction YAML specs, `formal:` trace projections, and CLI exit codes.

pub mod aws;
pub mod cause;
pub mod chaos;
pub mod cli;
pub mod compare;
pub mod config;
pub mod containers;
pub mod env_guard;
pub mod explore;
pub mod flow;
pub mod flow_run;
pub mod formal;
pub mod init;
pub mod interleave;
pub mod json_match;
pub mod lifecycle;
mod markdown;
pub mod mcp;
pub mod mutant;
pub mod mutant_suite;
mod mysql_db;
pub mod pair;
pub mod pr_proof;
pub mod provider;
pub mod redact;
pub mod redis;
mod removed;
pub mod replay;
pub mod runner;
pub mod spec;
pub mod stand_in;
pub mod suite;
pub mod synthesize;
pub mod tla_check;

#[cfg(test)]
#[path = "../tests/support/live_env.rs"]
pub(crate) mod live_env;
#[cfg(test)]
#[path = "../tests/support/ports.rs"]
mod test_ports;
