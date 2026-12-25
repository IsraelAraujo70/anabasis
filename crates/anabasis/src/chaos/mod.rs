//! Built-in declarative HTTP chaos/mock provider (`std::net::TcpListener`, zero
//! external scripts and zero extra Cargo crates).
//!
//! Each configured [`ChaosProviderConfig`] spins up a loopback-only
//! (`127.0.0.1:<port>`) HTTP/1.1 server on a dedicated accept thread with
//! interruptible fault delays, programmable fault injection (`normal`,
//! `status`, `delay`, `timeout_after_accept`, `drop`, `duplicate`, `reorder`),
//! loopback-only webhook/callback delivery with `{{request.body.<path>}}` and
//! `{{call_index}}` template rendering, inspectable call records, and clean
//! RAII teardown on [`Drop`] (zero leaked threads or ports).

mod callback;
mod controller;
mod proxy;
mod rules;

#[cfg(test)]
mod tests;

/// Maximum deterministic delay or hold duration accepted by `delay` / `timeout_after_accept`.
pub const MAX_CHAOS_DELAY_MS: u64 = 30_000;
/// Minimum duplicate callback deliveries for `ChaosFault::Duplicate`.
pub const MIN_DUPLICATE_TIMES: usize = 2;
/// Maximum duplicate callback deliveries for `ChaosFault::Duplicate`.
pub const MAX_DUPLICATE_TIMES: usize = 5;
/// Minimum buffer size for `ChaosFault::Reorder`.
pub const MIN_REORDER_BUFFER: usize = 2;
/// Maximum buffer size for `ChaosFault::Reorder`.
pub const MAX_REORDER_BUFFER: usize = 10;
/// Maximum nesting depth for `ChaosFault::Delay { inner }`.
pub(super) const MAX_FAULT_NESTING: usize = 8;
/// Maximum incoming HTTP request header bytes accepted by the chaos server (64 KiB).
pub(super) const MAX_REQUEST_HEADER_BYTES: usize = 64 * 1024;
/// Maximum incoming HTTP request body bytes accepted by the chaos server (4 MiB).
pub(super) const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum HTTP response payload read back from a callback target (2 MiB).
pub(super) const MAX_CALLBACK_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

pub use controller::{
    ChaosProviderHandle, RunningChaosProviders, merge_chaos_configs, start_chaos_providers,
};
pub(crate) use proxy::{read_http_request, write_http_response};
pub use rules::{
    CallbackDeliveryRecord, ChaosCallRecord, ChaosCallback, ChaosFault, ChaosProviderConfig,
    ChaosRecord, ChaosRoute, DeliverySummary, is_valid_chaos_name, validate_chaos_callback,
    validate_chaos_fault, validate_chaos_provider, validate_chaos_provider_env,
    validate_chaos_route, validate_reorder_permutation, validate_route_pattern,
};
