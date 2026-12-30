use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::runner::method_name;

use super::callback::{apply_reorder, deliver_rendered_callback, now_epoch_ms, render_callback};
use super::controller::{ActiveFaultRule, ChaosServerInner, RenderedCallback};
use super::{MAX_REQUEST_BODY_BYTES, MAX_REQUEST_HEADER_BYTES};
use anabasis_core::chaos::{ChaosCallRecord, ChaosCallback, ChaosFault, ChaosRoute};

// -----------------------------------------------------------------------------
// Pure-Rust HTTP/1.1 loopback accept loop & request handling
// -----------------------------------------------------------------------------

pub(super) fn accept_loop(listener: TcpListener, inner: Arc<ChaosServerInner>) {
    while !inner.shutdown_flag.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                if inner.shutdown_flag.load(Ordering::SeqCst) {
                    let _ = stream.shutdown(Shutdown::Both);
                    break;
                }
                let conn_inner = Arc::clone(&inner);
                if let Ok(handle) = std::thread::Builder::new()
                    .name(format!("anabasis-chaos-conn-{}", inner.name))
                    .spawn(move || handle_connection(stream, conn_inner))
                {
                    let mut workers = inner
                        .worker_threads
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    workers.retain(|h| !h.is_finished());
                    workers.push(handle);
                }
            }
            Err(_) => {
                if inner.shutdown_flag.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

pub(crate) struct ParsedHttpRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Value,
}

fn handle_connection(stream: TcpStream, inner: Arc<ChaosServerInner>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(mut write_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);

    let Some(req) = read_http_request(&mut reader) else {
        return;
    };

    // Evaluate active fault rule and matching route under lock, then immediately release lock
    // before any sleep or outbound callback HTTP call.
    let (call_index, chosen_fault, matched_route) = {
        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        st.call_counter = st.call_counter.saturating_add(1);
        let idx = st.call_counter;
        let path_no_query = strip_query(&req.path);
        let fault = select_fault_for_path(&mut st.rules, path_no_query);
        let route = find_matching_route(&st.routes, &req.method, path_no_query).cloned();
        (idx, fault, route)
    };

    execute_fault_for_request(
        &inner,
        &mut write_stream,
        req,
        call_index,
        chosen_fault,
        matched_route.as_ref(),
    );
}

fn execute_fault_for_request(
    inner: &Arc<ChaosServerInner>,
    stream: &mut TcpStream,
    req: ParsedHttpRequest,
    call_index: usize,
    fault: ChaosFault,
    route: Option<&ChaosRoute>,
) {
    let fault_label = fault.kind_name();
    let timestamp_ms = now_epoch_ms();
    // Before any delay and before the call is recorded, so that a step that saw the call, or got
    // tired of waiting for its answer, finds the error.
    let mut callbacks = Vec::new();
    fault.collect_callbacks(&mut callbacks);
    let callback =
        (callbacks.first()).and_then(|cb| render_fault_callback(inner, cb, &req.body, call_index));

    // Unwrap nested Delay faults deterministically while staying interruptible on Drop.
    let mut active = fault;
    while let ChaosFault::Delay {
        delay_ms,
        inner: next,
    } = active
    {
        if !interruptible_sleep(inner, Duration::from_millis(delay_ms)) {
            let _ = stream.shutdown(Shutdown::Both);
            return;
        }
        active = next.map(|b| *b).unwrap_or(ChaosFault::Normal);
    }

    match active {
        ChaosFault::Normal => {
            let (status, headers, body_bytes) = build_route_response(route, &req.path);
            let accepted = status < 400;
            record_call(
                inner,
                req,
                call_index,
                accepted,
                fault_label,
                Some(status),
                timestamp_ms,
            );
            let _ = write_http_response(stream, status, &headers, &body_bytes);
        }
        ChaosFault::Status {
            status,
            body,
            body_text,
            headers,
        } => {
            let (resp_headers, body_bytes) =
                build_body_and_headers(body.as_ref(), body_text.as_deref(), &headers);
            let accepted = status < 400;
            record_call(
                inner,
                req,
                call_index,
                accepted,
                fault_label,
                Some(status),
                timestamp_ms,
            );
            let _ = write_http_response(stream, status, &resp_headers, &body_bytes);
        }
        ChaosFault::Drop => {
            record_call(
                inner,
                req,
                call_index,
                false,
                fault_label,
                None,
                timestamp_ms,
            );
            let _ = stream.shutdown(Shutdown::Both);
        }
        ChaosFault::TimeoutAfterAccept { hold_ms, .. } => {
            // Record accepted: true immediately (simulating provider persisted the operation).
            record_call(
                inner,
                req,
                call_index,
                true,
                fault_label,
                None,
                timestamp_ms,
            );

            if let Some(rendered) = callback {
                spawn_background_callback(inner, vec![rendered], 0);
            }

            if hold_ms > 0 {
                let _ = interruptible_sleep(inner, Duration::from_millis(hold_ms));
            }
            // Close socket without sending any HTTP response bytes.
            let _ = stream.shutdown(Shutdown::Both);
        }
        ChaosFault::Duplicate {
            times,
            delay_between_ms,
            ..
        } => {
            let (status, headers, body_bytes) = build_route_response(route, &req.path);
            record_call(
                inner,
                req,
                call_index,
                true,
                fault_label,
                Some(status),
                timestamp_ms,
            );
            let _ = write_http_response(stream, status, &headers, &body_bytes);

            if let Some(rendered) = callback {
                let batch = vec![rendered; times];
                spawn_background_callback(inner, batch, delay_between_ms.unwrap_or(0));
            }
        }
        ChaosFault::Reorder {
            buffer_size, order, ..
        } => {
            let (status, headers, body_bytes) = build_route_response(route, &req.path);
            record_call(
                inner,
                req,
                call_index,
                true,
                fault_label,
                Some(status),
                timestamp_ms,
            );
            let _ = write_http_response(stream, status, &headers, &body_bytes);

            if let Some(rendered) = callback {
                let flush_batch = {
                    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.reorder_config = Some((buffer_size, order.clone()));
                    st.reorder_buffer.push(rendered);
                    if st.reorder_buffer.len() >= buffer_size {
                        let batch: Vec<_> = st.reorder_buffer.drain(..buffer_size).collect();
                        Some(apply_reorder(batch, order.as_deref()))
                    } else {
                        None
                    }
                };
                if let Some(items) = flush_batch {
                    spawn_background_callback(inner, items, 0);
                }
            }
        }
        ChaosFault::Delay { .. } => unreachable!("all Delay layers unwrapped above"),
    }
}

/// The callback of a fault for this request. When it cannot be made, keeps the reason for the
/// runner, which does not let the scenario pass.
fn render_fault_callback(
    inner: &ChaosServerInner,
    cb: &ChaosCallback,
    request_body: &Value,
    call_index: usize,
) -> Option<RenderedCallback> {
    match render_callback(cb, request_body, call_index) {
        Ok(rendered) => Some(rendered),
        Err(e) => {
            let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.callback_error
                .get_or_insert_with(|| format!("call {call_index}: {e:#}"));
            None
        }
    }
}

fn record_call(
    inner: &ChaosServerInner,
    req: ParsedHttpRequest,
    index: usize,
    accepted: bool,
    fault_applied: String,
    responded_status: Option<u16>,
    timestamp_ms: u64,
) {
    let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    st.calls.push(ChaosCallRecord {
        index,
        method: req.method,
        path: req.path,
        headers: req.headers,
        body: req.body,
        accepted,
        fault_applied,
        responded_status,
        timestamp_ms,
    });
}

fn spawn_background_callback(
    inner: &Arc<ChaosServerInner>,
    batch: Vec<RenderedCallback>,
    delay_between_ms: u64,
) {
    {
        let (lock, _) = &inner.in_flight_callbacks;
        let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
        *count += 1;
    }
    let cb_inner = Arc::clone(inner);
    let spawned = std::thread::Builder::new()
        .name(format!("anabasis-chaos-cb-{}", inner.name))
        .spawn(move || {
            struct FlightGuard(Arc<ChaosServerInner>);
            impl Drop for FlightGuard {
                fn drop(&mut self) {
                    let (lock, cv) = &self.0.in_flight_callbacks;
                    let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *count = count.saturating_sub(1);
                    cv.notify_all();
                }
            }
            let _guard = FlightGuard(Arc::clone(&cb_inner));
            for (idx, item) in batch.into_iter().enumerate() {
                if idx > 0
                    && delay_between_ms > 0
                    && !interruptible_sleep(&cb_inner, Duration::from_millis(delay_between_ms))
                {
                    break;
                }
                let _ = deliver_rendered_callback(&cb_inner, &item);
            }
        });

    match spawned {
        Ok(handle) => {
            let mut workers = inner
                .worker_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            workers.retain(|h| !h.is_finished());
            workers.push(handle);
        }
        Err(_) => {
            let (lock, cv) = &inner.in_flight_callbacks;
            let mut count = lock.lock().unwrap_or_else(|e| e.into_inner());
            *count = count.saturating_sub(1);
            cv.notify_all();
        }
    }
}

/// Sleeps for `dur` unless shutdown is signaled; returns `true` if the full duration elapsed.
pub(super) fn interruptible_sleep(inner: &ChaosServerInner, dur: Duration) -> bool {
    let (lock, cv) = &inner.shutdown_signal;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if *guard {
        return false;
    }
    let deadline = Instant::now() + dur;
    let mut current = guard;
    while !*current {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return true;
        };
        if remaining.is_zero() {
            return true;
        }
        let (next_guard, timeout_res) = cv
            .wait_timeout(current, remaining)
            .unwrap_or_else(|e| e.into_inner());
        current = next_guard;
        if timeout_res.timed_out() {
            return !*current;
        }
    }
    false
}

fn select_fault_for_path(rules: &mut [ActiveFaultRule], path: &str) -> ChaosFault {
    // Prefer the most specific matching rule (explicit `route_path` first, then global `None`).
    let rule_idx = rules
        .iter()
        .position(|r| {
            r.route_path
                .as_deref()
                .is_some_and(|pat| path_matches_pattern(pat, path))
        })
        .or_else(|| rules.iter().position(|r| r.route_path.is_none()));

    let Some(idx) = rule_idx else {
        return ChaosFault::Normal;
    };
    let rule = &mut rules[idx];
    let call_num = rule.matched_calls;
    rule.matched_calls = rule.matched_calls.saturating_add(1);

    if call_num < rule.skip_calls {
        return ChaosFault::Normal;
    }
    let active_idx = call_num - rule.skip_calls;
    if let Some(limit) = rule.for_calls
        && active_idx >= limit
    {
        return ChaosFault::Normal;
    }
    rule.fault.clone()
}

fn find_matching_route<'a>(
    routes: &'a [ChaosRoute],
    method: &str,
    path: &str,
) -> Option<&'a ChaosRoute> {
    routes.iter().find(|r| {
        let method_ok = r
            .method
            .is_none_or(|m| method_name(m).eq_ignore_ascii_case(method));
        method_ok && path_matches_pattern(&r.path, path)
    })
}

pub(super) fn path_matches_pattern(pattern: &str, path: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix('*') {
        path.starts_with(prefix)
    } else {
        path == pattern
    }
}

fn strip_query(target: &str) -> &str {
    target.split_once('?').map_or(target, |(p, _)| p)
}

fn build_route_response(
    route: Option<&ChaosRoute>,
    req_path: &str,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    match route {
        Some(r) => {
            let (headers, body) =
                build_body_and_headers(r.body.as_ref(), r.body_text.as_deref(), &r.headers);
            (r.status, headers, body)
        }
        None => {
            let fallback = json!({ "error": "not_found", "path": req_path });
            let (headers, body) = build_body_and_headers(Some(&fallback), None, &BTreeMap::new());
            (404, headers, body)
        }
    }
}

fn build_body_and_headers(
    body: Option<&Value>,
    body_text: Option<&str>,
    extra_headers: &BTreeMap<String, String>,
) -> (Vec<(String, String)>, Vec<u8>) {
    let mut headers: Vec<(String, String)> = extra_headers
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let has_ct = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));

    let bytes = if let Some(val) = body {
        if !has_ct {
            headers.push(("Content-Type".into(), "application/json".into()));
        }
        serde_json::to_vec(val).unwrap_or_default()
    } else if let Some(text) = body_text {
        if !has_ct {
            headers.push(("Content-Type".into(), "text/plain; charset=utf-8".into()));
        }
        text.as_bytes().to_vec()
    } else {
        Vec::new()
    };
    (headers, bytes)
}

pub(crate) fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
) -> std::io::Result<()> {
    let reason = status_reason(status);
    let mut head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

pub(crate) fn read_http_request<R: BufRead>(reader: &mut R) -> Option<ParsedHttpRequest> {
    let mut total_header_bytes = 0usize;
    let req_line = read_bounded_line(reader, MAX_REQUEST_HEADER_BYTES)?;
    total_header_bytes += req_line.len();
    let trimmed = req_line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let method = parts.next()?.to_ascii_uppercase();
    let path = parts.next()?.to_string();

    let mut headers = BTreeMap::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;

    loop {
        let remaining = MAX_REQUEST_HEADER_BYTES.saturating_sub(total_header_bytes);
        if remaining == 0 {
            return None;
        }
        let line = read_bounded_line(reader, remaining)?;
        total_header_bytes += line.len();
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse::<usize>().ok();
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers
                .entry(key)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(&val);
                })
                .or_insert(val);
        }
    }

    let raw_body = if chunked {
        read_chunked_body(reader, MAX_REQUEST_BODY_BYTES)?
    } else if let Some(len) = content_length {
        if len > MAX_REQUEST_BODY_BYTES {
            return None;
        }
        let mut buf = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut buf).ok()?;
        }
        buf
    } else {
        Vec::new()
    };

    let body = if raw_body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&raw_body) {
            Ok(v) => v,
            Err(_) => Value::String(String::from_utf8_lossy(&raw_body).into_owned()),
        }
    };

    Some(ParsedHttpRequest {
        method,
        path,
        headers,
        body,
    })
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> Option<String> {
    let mut buf = Vec::new();
    let n = reader
        .take(max_bytes as u64)
        .read_until(b'\n', &mut buf)
        .ok()?;
    if n == 0 {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn read_chunked_body<R: BufRead>(reader: &mut R, max_bytes: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let size_line = read_bounded_line(reader, 1024)?;
        let size_hex = size_line.trim().split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(size_hex, 16).ok()?;
        if chunk_len == 0 {
            // Drain trailing headers until empty line.
            while let Some(line) = read_bounded_line(reader, 4096) {
                if line == "\r\n" || line == "\n" {
                    break;
                }
            }
            break;
        }
        if out.len().saturating_add(chunk_len) > max_bytes {
            return None;
        }
        let start = out.len();
        out.resize(start + chunk_len, 0);
        reader.read_exact(&mut out[start..]).ok()?;
        // Consume CRLF after chunk payload.
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).ok()?;
    }
    Some(out)
}
