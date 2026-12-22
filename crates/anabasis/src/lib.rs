//! Anabasis v2: declarative black-box verification and TLA+ trace conformance
//! harness for backend services.
//!
//! See `docs/v2-contract.md` for the complete specification of `anabasis.yaml`,
//! reproduction YAML specs, `formal:` trace projections, and CLI exit codes.

pub mod aws;
pub mod cause;
pub mod chaos;
pub mod cli;
pub mod config;
pub mod containers;
pub mod env_guard;
pub mod explore;
pub mod formal;
pub mod interleave;
pub mod json_match;
pub mod lifecycle;
pub mod mcp;
pub mod mutant;
pub mod mutant_suite;
pub mod pair;
pub mod pr_proof;
pub mod provider;
pub mod redact;
pub mod redis;
pub mod replay;
pub mod runner;
pub mod setup;
pub mod spec;
pub mod suite;
pub mod synthesize;
pub mod tla_check;
