//! What runs: one spec against the service (`runner`), a flow file (`flow_run`), a folder of specs
//! (`suite`), a spec on two commits (`pair`) or on a mutant (`mutant`, `mutant_suite`), the search
//! for a failure (`explore`), the tests that a trace writes (`synthesize`), and what is left to read
//! afterwards (`replay`, `pr_proof`).
//!
//! The command line is not here: `anabasis` is the crate that reads the arguments, and nothing in
//! this one calls it back.

pub(crate) use anabasis_core::{
    cause, config, env_guard, exit, json_match, markdown, redact, spec,
};
pub(crate) use anabasis_env::{
    aws, chaos, containers, lifecycle, provider, redis, services, shell, stand_in,
};
pub(crate) use anabasis_flow as flow;
pub(crate) use anabasis_formal::{formal, tla_check};
pub(crate) use anabasis_interleave as interleave;
pub(crate) use anabasis_interleave::mysql_db;

pub mod compare;
pub mod explore;
pub mod flow_run;
mod interleave_search;
pub mod mutant;
pub mod mutant_suite;
pub mod pair;
pub mod pr_proof;
pub mod replay;
pub mod runner;
pub mod suite;
pub mod synthesize;
pub mod workbench_run;

pub use workbench_run::WorkbenchRun;
