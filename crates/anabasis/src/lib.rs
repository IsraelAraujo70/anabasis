//! Checks a TLA+ model of a backend, holds the running service to it, and keeps
//! what breaks as a YAML regression.
//!
//! See `docs/contract.md` for the complete specification of `anabasis.yaml`,
//! reproduction YAML specs, `formal:` trace projections, and CLI exit codes.
//!
//! This crate is the entry point: the command line (`cli`, `mcp`, `init`) and a facade that
//! re-exports, under the paths they always had, the crates that do the work: `anabasis-core`,
//! `anabasis-flow`, `anabasis-formal`, `anabasis-interleave`, `anabasis-env` and
//! `anabasis-runner`.

pub use anabasis_core::{cause, config, env_guard, exit, json_match, redact, spec};
pub use anabasis_env::{aws, chaos, containers, lifecycle, provider, redis, stand_in};
pub use anabasis_flow as flow;
pub use anabasis_formal::{formal, tla_check};
pub use anabasis_interleave as interleave;
pub use anabasis_runner::{
    WorkbenchRun, compare, explore, flow_run, mutant, mutant_suite, pair, pr_proof, replay, runner,
    suite, synthesize,
};

pub mod cli;
pub mod init;
pub mod mcp;
mod removed;

#[cfg(test)]
#[path = "../tests/support/live_env.rs"]
pub(crate) mod live_env;
#[cfg(test)]
#[path = "../tests/support/ports.rs"]
mod test_ports;
