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

#[cfg(test)]
mod tests;

/// Maximum incoming HTTP request header bytes accepted by the chaos server (64 KiB).
pub(super) const MAX_REQUEST_HEADER_BYTES: usize = 64 * 1024;
/// Maximum incoming HTTP request body bytes accepted by the chaos server (4 MiB).
pub(super) const MAX_REQUEST_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum HTTP response payload read back from a callback target (2 MiB).
pub(super) const MAX_CALLBACK_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

pub use anabasis_core::chaos::{
    CallbackDeliveryRecord, ChaosCallRecord, ChaosCallback, ChaosFault, ChaosProviderConfig,
    ChaosRecord, ChaosRoute, DeliverySummary, MAX_CHAOS_DELAY_MS, MAX_DUPLICATE_TIMES,
    MAX_REORDER_BUFFER, MIN_DUPLICATE_TIMES, MIN_REORDER_BUFFER, is_valid_chaos_name,
    validate_chaos_callback, validate_chaos_fault, validate_chaos_provider,
    validate_chaos_provider_env, validate_chaos_route, validate_reorder_permutation,
    validate_route_pattern,
};
pub use controller::{
    ChaosProviderHandle, RunningChaosProviders, merge_chaos_configs, start_chaos_providers,
};
pub(crate) use proxy::{read_http_request, write_http_response};
