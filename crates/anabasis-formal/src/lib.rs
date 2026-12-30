//! Checks a TLA+ model with the embedded everystate engine (`tla_check`), and holds the trace of a
//! running service to it (`formal`). Nothing here starts a service: what a run observed comes in
//! as data.

pub mod formal;
pub mod tla_check;
