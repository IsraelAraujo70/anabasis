use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::config::EnvGuardConfig;
use crate::redact;
use crate::spec::HttpMethod;

use super::callback::{
    apply_reorder, deliver_rendered_callback, render_callback, summarize_deliveries,
};
use super::proxy::{accept_loop, interruptible_sleep};
use super::{MAX_CHAOS_DELAY_MS, MAX_DUPLICATE_TIMES, MIN_DUPLICATE_TIMES};
use anabasis_core::chaos::{
    ChaosCallRecord, ChaosCallback, ChaosFault, ChaosProviderConfig, ChaosRecord, ChaosRoute,
    DeliverySummary, validate_chaos_callback, validate_chaos_fault, validate_chaos_provider,
    validate_chaos_provider_env, validate_reorder_permutation, validate_route_pattern,
};

// -----------------------------------------------------------------------------
// Runtime state & handles
// -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(super) struct ActiveFaultRule {
    pub(super) route_path: Option<String>,
    pub(super) fault: ChaosFault,
    pub(super) skip_calls: usize,
    pub(super) for_calls: Option<usize>,
    pub(super) matched_calls: usize,
}

#[derive(Debug, Clone)]
pub(super) struct RenderedCallback {
    pub(super) service: String,
    pub(super) method: HttpMethod,
    pub(super) path: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body_bytes: Option<Vec<u8>>,
    pub(super) content_type: Option<String>,
}

pub(super) struct ChaosState {
    pub(super) routes: Vec<ChaosRoute>,
    pub(super) rules: Vec<ActiveFaultRule>,
    pub(super) calls: Vec<ChaosCallRecord>,
    pub(super) call_counter: usize,
    pub(super) reorder_buffer: Vec<RenderedCallback>,
    pub(super) reorder_config: Option<(usize, Option<Vec<usize>>)>,
    pub(super) delivery_counter: usize,
    /// The first callback of a fault that could not be made from the request it answers.
    pub(super) callback_error: Option<String>,
}

pub(super) struct ChaosServerInner {
    pub(super) name: String,
    pub(super) port: u16,
    pub(super) env_var: Option<String>,
    pub(super) url: String,
    pub(super) allow_non_loopback_services: bool,
    pub(super) state: Mutex<ChaosState>,
    pub(super) service_urls: RwLock<BTreeMap<String, String>>,
    pub(super) shutdown_flag: AtomicBool,
    pub(super) shutdown_signal: (Mutex<bool>, Condvar),
    pub(super) in_flight_callbacks: (Mutex<usize>, Condvar),
    pub(super) worker_threads: Mutex<Vec<JoinHandle<()>>>,
}

/// Cloneable control handle to a live loopback chaos provider.
///
/// Does not own the server's lifetime; the server stays alive until its owning
/// [`RunningChaosProviders`] guard is dropped.
#[derive(Clone)]
pub struct ChaosProviderHandle {
    inner: Arc<ChaosServerInner>,
}

impl std::fmt::Debug for ChaosProviderHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChaosProviderHandle")
            .field("name", &self.inner.name)
            .field("port", &self.inner.port)
            .field("url", &self.inner.url)
            .finish()
    }
}

/// RAII owner of all active chaos provider servers for one run.
///
/// Dropping signals shutdown, wakes every accept loop and sleeping fault thread,
/// joins all threads, and releases every bound loopback port.
pub struct RunningChaosProviders {
    servers: Vec<RunningChaosServer>,
}

struct RunningChaosServer {
    inner: Arc<ChaosServerInner>,
    accept_thread: Option<JoinHandle<()>>,
}

impl Drop for RunningChaosServer {
    fn drop(&mut self) {
        self.inner.shutdown_flag.store(true, Ordering::SeqCst);
        {
            let (lock, cv) = &self.inner.shutdown_signal;
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cv.notify_all();
        }
        // Wake the blocking `TcpListener::accept` on loopback so it exits immediately.
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.inner.port));
        let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(250));

        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }

        // Join all connection and callback worker threads so none outlive the run.
        let workers = {
            let mut guard = self
                .inner
                .worker_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for worker in workers {
            let _ = worker.join();
        }
    }
}

impl RunningChaosProviders {
    /// Returns `env_var -> http://127.0.0.1:<port>` bindings to inject into target services.
    pub fn env_vars(&self) -> BTreeMap<String, String> {
        self.servers
            .iter()
            .filter_map(|s| Some((s.inner.env_var.clone()?, s.inner.url.clone())))
            .collect()
    }

    /// Returns metadata records for all running chaos providers.
    pub fn records(&self) -> Vec<ChaosRecord> {
        self.servers
            .iter()
            .map(|s| ChaosRecord {
                name: s.inner.name.clone(),
                port: s.inner.port,
                env_var: s.inner.env_var.clone(),
                url: s.inner.url.clone(),
            })
            .collect()
    }

    /// Returns a map of provider name -> [`ChaosProviderHandle`] for `RunTarget`.
    pub fn handles(&self) -> BTreeMap<String, ChaosProviderHandle> {
        self.servers
            .iter()
            .map(|s| {
                (
                    s.inner.name.clone(),
                    ChaosProviderHandle {
                        inner: Arc::clone(&s.inner),
                    },
                )
            })
            .collect()
    }

    /// Updates the declared service name -> loopback base URL table on every chaos server
    /// (called once target services have been resolved/started).
    pub fn set_service_urls(&self, urls: &BTreeMap<String, String>) {
        for srv in &self.servers {
            let mut guard = srv
                .inner
                .service_urls
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *guard = urls.clone();
        }
    }

    /// Returns `true` when there are no running chaos providers.
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }
}

/// Merges project-level and spec-level chaos provider configs (spec overrides project on same name).
pub fn merge_chaos_configs(
    project: &[ChaosProviderConfig],
    spec: &[ChaosProviderConfig],
) -> Vec<ChaosProviderConfig> {
    let mut merged: BTreeMap<String, ChaosProviderConfig> = BTreeMap::new();
    for cfg in project {
        merged.insert(cfg.name.clone(), cfg.clone());
    }
    for cfg in spec {
        merged.insert(cfg.name.clone(), cfg.clone());
    }
    merged.into_values().collect()
}

/// Starts all configured chaos providers on loopback (`127.0.0.1:<port>` or `127.0.0.1:0`).
pub fn start_chaos_providers<F>(
    configs: &[ChaosProviderConfig],
    env_guard_cfg: &EnvGuardConfig,
    resolve_port: F,
    evidence_dir: Option<&Path>,
) -> Result<RunningChaosProviders>
where
    F: Fn(u16) -> Result<u16>,
{
    let mut running = RunningChaosProviders {
        servers: Vec::with_capacity(configs.len()),
    };

    for cfg in configs {
        validate_chaos_provider(cfg)?;
        validate_chaos_provider_env(cfg, env_guard_cfg)?;

        let bind_port = match cfg.port {
            Some(base) => resolve_port(base)
                .with_context(|| format!("chaos provider '{}': port resolution", cfg.name))?,
            None => 0,
        };
        let bind_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, bind_port));
        let listener = TcpListener::bind(bind_addr).with_context(|| {
            format!(
                "chaos provider '{}': failed to bind loopback {}",
                cfg.name, bind_addr
            )
        })?;
        let actual_port = listener
            .local_addr()
            .context("failed to read chaos provider local_addr")?
            .port();
        let url = format!("http://127.0.0.1:{actual_port}");

        let inner = Arc::new(ChaosServerInner {
            name: cfg.name.clone(),
            port: actual_port,
            env_var: cfg.env_var.clone(),
            url,
            allow_non_loopback_services: env_guard_cfg.allow_non_loopback_services,
            state: Mutex::new(ChaosState {
                routes: cfg.routes.clone(),
                rules: Vec::new(),
                calls: Vec::new(),
                call_counter: 0,
                reorder_buffer: Vec::new(),
                reorder_config: None,
                delivery_counter: 0,
                callback_error: None,
            }),
            service_urls: RwLock::new(BTreeMap::new()),
            shutdown_flag: AtomicBool::new(false),
            shutdown_signal: (Mutex::new(false), Condvar::new()),
            in_flight_callbacks: (Mutex::new(0), Condvar::new()),
            worker_threads: Mutex::new(Vec::new()),
        });

        let accept_inner = Arc::clone(&inner);
        let thread_name = format!("anabasis-chaos-{}", cfg.name);
        let accept_thread = std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || accept_loop(listener, accept_inner))
            .with_context(|| {
                format!(
                    "chaos provider '{}': failed to spawn accept thread",
                    cfg.name
                )
            })?;

        running.servers.push(RunningChaosServer {
            inner,
            accept_thread: Some(accept_thread),
        });
    }

    if let Some(dir) = evidence_dir
        && !running.servers.is_empty()
    {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create evidence dir {}", dir.display()))?;
        std::fs::write(
            dir.join("chaos-providers.json"),
            serde_json::to_string_pretty(&running.records())?,
        )?;
    }

    Ok(running)
}

// -----------------------------------------------------------------------------
// Public control API (`ChaosProviderHandle`)
// -----------------------------------------------------------------------------

impl ChaosProviderHandle {
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn url(&self) -> &str {
        &self.inner.url
    }

    pub fn env_var(&self) -> Option<&str> {
        self.inner.env_var.as_deref()
    }

    pub fn record(&self) -> ChaosRecord {
        ChaosRecord {
            name: self.inner.name.clone(),
            port: self.inner.port,
            env_var: self.inner.env_var.clone(),
            url: self.inner.url.clone(),
        }
    }

    /// Returns `true` if the loopback TCP listener is accepting connections.
    pub fn is_alive(&self) -> bool {
        if self.inner.shutdown_flag.load(Ordering::SeqCst) {
            return false;
        }
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, self.inner.port));
        TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok()
    }

    /// Updates the service name -> base URL map on this provider (useful in unit tests).
    pub fn set_service_urls(&self, urls: BTreeMap<String, String>) {
        let mut guard = self
            .inner
            .service_urls
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = urls;
    }

    /// Installs or replaces a programmable fault rule.
    ///
    /// - `route_path`: if `Some`, scopes this rule to matching paths (exact or trailing `*`);
    ///   if `None`, installs as the default provider-wide rule.
    /// - `skip_calls`: number of matching calls allowed through normally before the fault activates.
    /// - `for_calls`: if `Some(n)`, applies the fault for `n` matching calls then reverts to `Normal`.
    pub fn set_fault(
        &self,
        fault: ChaosFault,
        route_path: Option<String>,
        skip_calls: usize,
        for_calls: Option<usize>,
    ) -> Result<()> {
        validate_chaos_fault(&fault)?;
        if let Some(rp) = &route_path {
            validate_route_pattern(rp)?;
        }
        if for_calls == Some(0) {
            bail!("for_calls must be >= 1 when specified");
        }

        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.rules.retain(|r| r.route_path != route_path);
        st.rules.push(ActiveFaultRule {
            route_path,
            fault,
            skip_calls,
            for_calls,
            matched_calls: 0,
        });
        st.reorder_config = st.rules.iter().rev().find_map(|r| match &r.fault {
            ChaosFault::Reorder {
                buffer_size, order, ..
            } => Some((*buffer_size, order.clone())),
            _ => None,
        });
        Ok(())
    }

    /// Resets all fault rules to `Normal`, clears buffered callbacks, and optionally clears
    /// the recorded call history when `clear_calls` is `true`.
    pub fn reset(&self, clear_calls: bool) {
        self.wait_for_in_flight_callbacks(Duration::from_secs(5));
        let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.rules.clear();
        st.reorder_buffer.clear();
        st.reorder_config = None;
        if clear_calls {
            st.calls.clear();
            st.call_counter = 0;
        }
    }

    /// Flushes all callbacks accumulated in the `Reorder` buffer, delivering them in reverse
    /// order (or the configured `order` permutation when lengths match).
    pub fn flush(&self) -> Result<DeliverySummary> {
        self.wait_for_in_flight_callbacks(Duration::from_secs(5));
        let (items, order_opt) = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let drained = std::mem::take(&mut st.reorder_buffer);
            let order_opt = st.reorder_config.as_ref().and_then(|(_, ord)| ord.clone());
            (drained, order_opt)
        };
        let ordered = apply_reorder(items, order_opt.as_deref());
        let deliveries = ordered
            .into_iter()
            .map(|cb| deliver_rendered_callback(&self.inner, &cb))
            .collect::<Vec<_>>();
        Ok(summarize_deliveries(deliveries, 0))
    }

    /// Manually delivers one or more callbacks against declared local services.
    ///
    /// Supports:
    /// - `duplicate`: repeat each callback `times` (`2..=5`) with optional `delay_between_ms`.
    /// - `reorder` / `order`: deliver multiple callbacks in reverse order or declared permutation.
    /// - Stateful `Reorder` fault buffer: when a single callback is delivered with no explicit
    ///   `duplicate`/`reorder`/`order` override and the provider currently has an active
    ///   `Reorder` fault configured, the callback is buffered until `buffer_size` is reached
    ///   (auto-flushing in reordered sequence) or [`ChaosProviderHandle::flush`] is called.
    pub fn deliver(
        &self,
        callbacks: &[ChaosCallback],
        duplicate: Option<usize>,
        delay_between_ms: Option<u64>,
        reorder: bool,
        order: Option<&[usize]>,
    ) -> Result<DeliverySummary> {
        if callbacks.is_empty() {
            bail!("deliver requires at least one callback");
        }
        for cb in callbacks {
            validate_chaos_callback(cb)?;
        }
        if let Some(times) = duplicate
            && !(MIN_DUPLICATE_TIMES..=MAX_DUPLICATE_TIMES).contains(&times)
        {
            bail!(
                "deliver duplicate must be {MIN_DUPLICATE_TIMES}..={MAX_DUPLICATE_TIMES}, got {times}"
            );
        }
        if let Some(ms) = delay_between_ms
            && ms > MAX_CHAOS_DELAY_MS
        {
            bail!("deliver delay_between_ms must be 0..={MAX_CHAOS_DELAY_MS}, got {ms}");
        }

        // Render all callbacks using the sequential delivery index.
        let mut rendered = Vec::with_capacity(callbacks.len());
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            for cb in callbacks {
                st.delivery_counter += 1;
                let idx = st.delivery_counter;
                rendered.push(render_callback(cb, &Value::Null, idx)?);
            }
        }

        // Stateful reorder buffer path: single callback when a Reorder fault is active
        // and no one-shot duplicate/reorder/order override was passed on the step itself.
        let has_override = duplicate.is_some() || reorder || order.is_some();
        if rendered.len() == 1 && !has_override {
            let single = rendered.remove(0);
            let maybe_batch = {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((buf_size, ord_opt)) = st.reorder_config.clone() {
                    st.reorder_buffer.push(single);
                    if st.reorder_buffer.len() >= buf_size {
                        let batch: Vec<_> = st.reorder_buffer.drain(..buf_size).collect();
                        let remaining = st.reorder_buffer.len();
                        Some((Some(apply_reorder(batch, ord_opt.as_deref())), remaining))
                    } else {
                        let remaining = st.reorder_buffer.len();
                        Some((None, remaining))
                    }
                } else {
                    rendered.push(single);
                    None
                }
            };
            if let Some((flush_batch, buffered)) = maybe_batch {
                return match flush_batch {
                    Some(items) => {
                        let deliveries = items
                            .into_iter()
                            .map(|cb| deliver_rendered_callback(&self.inner, &cb))
                            .collect::<Vec<_>>();
                        Ok(summarize_deliveries(deliveries, buffered))
                    }
                    None => Ok(DeliverySummary {
                        delivered: 0,
                        failed: 0,
                        buffered,
                        deliveries: Vec::new(),
                    }),
                };
            }
        }

        // Apply optional explicit reorder/permutation.
        if let Some(ord) = order {
            validate_reorder_permutation(ord, rendered.len())?;
            rendered = apply_reorder(rendered, Some(ord));
        } else if reorder {
            rendered.reverse();
        }

        // Apply optional duplication.
        let repeat = duplicate.unwrap_or(1);
        let mut expanded = Vec::with_capacity(rendered.len() * repeat);
        for item in rendered {
            for _ in 0..repeat {
                expanded.push(item.clone());
            }
        }

        let mut deliveries = Vec::with_capacity(expanded.len());
        let delay = delay_between_ms.unwrap_or(0);
        for (idx, item) in expanded.into_iter().enumerate() {
            if idx > 0
                && delay > 0
                && !interruptible_sleep(&self.inner, Duration::from_millis(delay))
            {
                break;
            }
            deliveries.push(deliver_rendered_callback(&self.inner, &item));
        }

        let buffered = {
            let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.reorder_buffer.len()
        };

        Ok(summarize_deliveries(deliveries, buffered))
    }

    /// Returns the raw inspect snapshot (`{ provider, url, count, buffered_callbacks, calls }`)
    /// after waiting briefly for any in-flight background callbacks to complete.
    pub fn inspect_raw(&self) -> Value {
        self.wait_for_in_flight_callbacks(Duration::from_secs(5));
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        json!({
            "provider": self.inner.name,
            "url": self.inner.url,
            "count": st.calls.len(),
            "buffered_callbacks": st.reorder_buffer.len(),
            "calls": st.calls,
        })
    }

    /// Returns the inspect snapshot passed through the single-exit [`crate::redact::value`]
    /// sanitizer (safe for writing to `steps.jsonl` evidence).
    pub fn inspect_redacted(&self, secrets: &[String]) -> Value {
        redact::value(&self.inspect_raw(), secrets)
    }

    /// Returns a cloned copy of all recorded calls.
    pub fn calls(&self) -> Vec<ChaosCallRecord> {
        self.wait_for_in_flight_callbacks(Duration::from_secs(5));
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.calls.clone()
    }

    /// Why a fault could not send its callback: the request lacks what the callback takes
    /// from it. The fault that the spec asks for did not happen.
    pub(crate) fn callback_error(&self) -> Option<String> {
        let st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.callback_error.clone()
    }

    fn wait_for_in_flight_callbacks(&self, timeout: Duration) {
        let (lock, cv) = &self.inner.in_flight_callbacks;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == 0 {
            return;
        }
        let _ = cv.wait_timeout_while(guard, timeout, |count| *count > 0);
    }
}
