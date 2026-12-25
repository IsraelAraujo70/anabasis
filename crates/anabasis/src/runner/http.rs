use std::collections::BTreeMap;
use std::io::Read;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

use crate::env_guard;
use crate::interleave::{BurstReport, InterleaveSpec, PgProxy, StepBurst};
use crate::json_match::{
    self, check_with, extract_saves, interpolate, interpolate_conditions, interpolate_json,
};
use crate::redact::{MAX_SHOWN, REDACTED, is_secret_field, marked};
use crate::spec::{
    Condition, HttpConcurrentStep, HttpRequest, HttpStep, MAX_BODY_TEXT_BYTES, RawExpect, SaveSpec,
};

use super::encoding::{build_multipart, parse_sri, resolve_basic_auth, sri_digest};
use super::pace::paced;
use super::template::{LoginFailure, LoginKind, resolve_persona_headers};
use super::{
    ExecCtx, MAX_RESPONSE_BYTES, StepOutcome, describe_ok, describe_status_expect, method_name,
};

// -----------------------------------------------------------------------------
// HTTP & HTTP Concurrent
// -----------------------------------------------------------------------------

pub(super) struct PreparedRequest {
    pub(super) url: String,
    pub(super) method: &'static str,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: PreparedBody,
    pub(super) sent_evidence: Value,
}

impl PreparedRequest {
    /// Where it goes, for [`paced`].
    pub(super) fn target(&self) -> (&str, &str) {
        (self.method, &self.url)
    }
}

pub(super) enum PreparedBody {
    None,
    Json(Value),
    Bytes { content_type: String, data: Vec<u8> },
}

pub(super) struct HttpResponse {
    pub(super) status: u16,
    pub(super) body: Value,
    pub(super) is_json: bool,
    pub(super) headers: Map<String, Value>,
    pub(super) bytes: Vec<u8>,
}

impl HttpResponse {
    pub(super) fn body_for_evidence(&self) -> Value {
        if self.is_json {
            return self.body.clone();
        }
        let preview = match std::str::from_utf8(&self.bytes) {
            Ok(text) => json!(marked(text, MAX_SHOWN)),
            Err(_) => json!(format!(
                "hex:{}",
                self.bytes
                    .iter()
                    .take(16)
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            )),
        };
        json!({
            "bytes": self.bytes.len(),
            "content_type": self.headers.get("content-type"),
            "preview": preview,
        })
    }
}

pub(super) fn prepare_http_request(
    ctx: &mut ExecCtx<'_>,
    req: &HttpRequest,
) -> std::result::Result<PreparedRequest, (String, Value)> {
    let err = |e: anyhow::Error| (format!("{e:#}"), Value::Null);
    ctx.persona_failure = None;

    let path = interpolate(&req.path, &ctx.vars).map_err(err)?;
    if !path.starts_with('/') || path.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        return Err((
            format!(
                "interpolated path '{path}' must start with '/' and contain no control characters"
            ),
            Value::Null,
        ));
    }

    let base_url = match (&req.service, &req.provider) {
        (Some(svc), None) => match ctx.target.services.get(svc) {
            Some(s) => s.base_url.trim_end_matches('/').to_string(),
            None => {
                return Err((
                    format!("service '{svc}' is not active in run target"),
                    Value::Null,
                ));
            }
        },
        (None, Some(prov)) => {
            if let Some(p) = ctx.target.providers.iter().find(|p| &p.name == prov) {
                p.url.trim_end_matches('/').to_string()
            } else if let Some(cp) = ctx.target.chaos_providers.get(prov) {
                cp.url().trim_end_matches('/').to_string()
            } else {
                return Err((format!("provider '{prov}' is not running"), Value::Null));
            }
        }
        _ => {
            return Err((
                "http request must specify exactly one of service or provider".into(),
                Value::Null,
            ));
        }
    };

    let body_json = req
        .body
        .as_ref()
        .map(|b| interpolate_json(b, &ctx.vars))
        .transpose()
        .map_err(err)?;

    let mut headers = Vec::new();
    let mut evidence_headers = Map::new();
    for (name, raw_val) in &req.headers {
        let val = interpolate(raw_val, &ctx.vars).map_err(err)?;
        if val.is_empty()
            || val.len() > env_guard::MAX_HEADER_VALUE_LEN
            || !val.chars().all(|c| (' '..='~').contains(&c))
        {
            return Err((
                format!(
                    "header '{name}': interpolated value must be 1..={} printable ASCII characters",
                    env_guard::MAX_HEADER_VALUE_LEN
                ),
                Value::Null,
            ));
        }
        let display = if env_guard::is_secret_header(name) {
            REDACTED.to_string()
        } else {
            val.clone()
        };
        evidence_headers.insert(name.clone(), json!(display));
        headers.push((name.clone(), val));
    }

    if let Some(basic) = &req.basic {
        let (username, password, encoded) = resolve_basic_auth(ctx, basic).map_err(err)?;
        let _ = username;
        ctx.record_secret(password);
        ctx.record_secret(encoded.clone());
        let header_val = format!("Basic {encoded}");
        ctx.record_secret(header_val.clone());
        evidence_headers.insert("authorization".into(), json!(format!("Basic {REDACTED}")));
        headers.push(("authorization".into(), header_val));
    }

    let (prepared_body, evidence_body) = match (&req.multipart, body_json, &req.body_text) {
        (Some(parts), _, _) => {
            let (content_type, data, shown) = build_multipart(ctx, parts).map_err(err)?;
            (
                PreparedBody::Bytes { content_type, data },
                json!({ "multipart": shown }),
            )
        }
        (None, Some(json_val), _) => (PreparedBody::Json(json_val.clone()), json_val),
        (None, None, Some(raw_text)) => {
            let text = interpolate(raw_text, &ctx.vars).map_err(err)?;
            if text.is_empty() || text.len() > MAX_BODY_TEXT_BYTES {
                return Err(err(anyhow::anyhow!(
                    "body_text has {} bytes after interpolation (expected 1..={MAX_BODY_TEXT_BYTES})",
                    text.len()
                )));
            }
            let content_type = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| "application/json".to_string());
            let shown = match serde_json::from_str::<Value>(&text) {
                Ok(v) => json!({ "text": v }),
                Err(_) => json!({ "text": marked(&text, MAX_SHOWN) }),
            };
            (
                PreparedBody::Bytes {
                    content_type,
                    data: text.into_bytes(),
                },
                shown,
            )
        }
        (None, None, None) => (PreparedBody::None, Value::Null),
    };

    let sent_evidence = json!({
        "service": req.service,
        "provider": req.provider,
        "method": method_name(req.method),
        "path": path,
        "persona": req.persona,
        "headers": evidence_headers,
        "body": evidence_body,
    });

    if let Some(persona) = &req.persona {
        match resolve_persona_headers(ctx, persona) {
            Ok(auth_headers) => headers.extend(auth_headers),
            Err(e) => {
                ctx.persona_failure = e.downcast_ref::<LoginFailure>().map(|f| f.kind);
                return Err((format!("persona '{persona}' auth: {e:#}"), sent_evidence));
            }
        }
    }

    Ok(PreparedRequest {
        url: format!("{base_url}{path}"),
        method: method_name(req.method),
        headers,
        body: prepared_body,
        sent_evidence,
    })
}

pub(super) fn send_http(
    agent: &ureq::Agent,
    prepared: &PreparedRequest,
) -> std::result::Result<HttpResponse, String> {
    let mut req = agent.request(prepared.method, &prepared.url);
    for (k, v) in &prepared.headers {
        req = req.set(k, v);
    }
    let response = match &prepared.body {
        PreparedBody::None => req.call(),
        PreparedBody::Json(val) => req.send_json(val),
        PreparedBody::Bytes { content_type, data } => {
            req.set("content-type", content_type).send_bytes(data)
        }
    };
    let response = match response {
        Ok(r) | Err(ureq::Error::Status(_, r)) => r,
        Err(e) => return Err(format!("request to {} failed: {e}", prepared.url)),
    };

    let status = response.status();
    let mut headers = Map::new();
    for name in response.headers_names() {
        let vals: Vec<&str> = response.all(&name);
        headers.insert(name.to_ascii_lowercase(), json!(vals.join(", ")));
    }

    let mut bytes = Vec::new();
    let reader: Box<dyn Read + Send + Sync> = response.into_reader();
    reader
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| {
            format!(
                "failed to read complete response body from {}: {e}",
                prepared.url
            )
        })?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(format!(
            "response body from {} exceeded {MAX_RESPONSE_BYTES} byte cap",
            prepared.url
        ));
    }

    let (body, is_json) = match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) => (v, true),
        Err(_) => (
            Value::String(String::from_utf8_lossy(&bytes).into_owned()),
            false,
        ),
    };

    Ok(HttpResponse {
        status,
        body,
        is_json,
        headers,
        bytes,
    })
}

fn check_raw_expect(bytes: &[u8], raw: &RawExpect) -> Option<String> {
    if let Some(min) = raw.min_bytes
        && (bytes.len() as u64) < min
    {
        return Some(format!(
            "raw body has {} bytes, expected at least {min}",
            bytes.len()
        ));
    }
    if let Some(prefix) = &raw.starts_with
        && !bytes.starts_with(prefix.as_bytes())
    {
        let preview = marked(
            &format!("{:?}", String::from_utf8_lossy(bytes)),
            prefix.chars().count() + 1,
        );
        return Some(format!(
            "raw body starts with {preview}, expected {prefix:?}"
        ));
    }
    None
}

/// A request that could not be prepared is the spec's fault (undefined variable, bad path)
/// unless it was a persona login that failed against the service itself.
pub(super) fn prepare_failure_outcome(ctx: &mut ExecCtx<'_>, detail: String) -> StepOutcome {
    match ctx.persona_failure.take() {
        Some(LoginKind::Transport) => StepOutcome::Error(detail),
        Some(LoginKind::ServerError) => StepOutcome::ServerError(detail),
        None => StepOutcome::SpecError(detail),
    }
}

pub(super) fn step_http(ctx: &mut ExecCtx<'_>, h: &HttpStep) -> (StepOutcome, Value, Value, Value) {
    ctx.target.request_sent();
    let prepared = match prepare_http_request(ctx, &h.as_request()) {
        Ok(p) => p,
        Err((e, sent)) => {
            return (
                prepare_failure_outcome(ctx, e),
                sent,
                Value::Null,
                Value::Null,
            );
        }
    };
    if ctx.config.http_delay_ms > 0 {
        sleep(Duration::from_millis(ctx.config.http_delay_ms));
    }
    let sent = paced(
        ctx.config.http_rate_limit.as_ref(),
        &[prepared.target()],
        || send_http(&ctx.agent, &prepared),
    );
    let response = match sent {
        Ok(r) => r,
        Err(e) => {
            return (
                StepOutcome::Error(e),
                prepared.sent_evidence,
                Value::Null,
                Value::Null,
            );
        }
    };

    let sent = prepared.sent_evidence;
    let status = response.status;
    let mut received = json!({
        "status": status,
        "body": response.body_for_evidence(),
    });
    if !h.expect.headers.is_empty() {
        let checked_headers: Map<String, Value> = h
            .expect
            .headers
            .iter()
            .map(|c| {
                (
                    c.path.clone(),
                    response
                        .headers
                        .get(&c.path)
                        .cloned()
                        .unwrap_or(Value::Null),
                )
            })
            .collect();
        received["headers"] = Value::Object(checked_headers);
    }

    let raw_output = response.body.clone();

    // Interpolate ALL conditions and integrity expectations BEFORE evaluating status
    // so an undefined {{var}} always yields Inconclusive regardless of status.
    let cond_body = match interpolate_conditions(&h.expect.body, &ctx.vars) {
        Ok(c) => c,
        Err(e) => {
            return (
                StepOutcome::SpecError(format!("condition: {e:#}")),
                sent,
                received,
                raw_output,
            );
        }
    };
    let cond_headers = match interpolate_conditions(&h.expect.headers, &ctx.vars) {
        Ok(c) => c,
        Err(e) => {
            return (
                StepOutcome::SpecError(format!("header condition: {e:#}")),
                sent,
                received,
                raw_output,
            );
        }
    };
    let expected_integrity = match h.expect.raw.as_ref().and_then(|r| r.integrity.as_deref()) {
        None => None,
        Some(raw_i) => match interpolate(raw_i, &ctx.vars) {
            Ok(interpolated) => match parse_sri(&interpolated) {
                Some(alg) => Some((alg, interpolated)),
                None => {
                    return (
                        StepOutcome::SpecError(
                            "expect.raw.integrity after interpolation is not a valid SRI hash"
                                .into(),
                        ),
                        sent,
                        received,
                        raw_output,
                    );
                }
            },
            Err(e) => {
                return (
                    StepOutcome::SpecError(format!("expect.raw.integrity: {e:#}")),
                    sent,
                    received,
                    raw_output,
                );
            }
        },
    };

    // Evaluation order: status -> headers -> raw -> body.
    if !h.expect.status.accepts(status) {
        let msg = response
            .body
            .get("message")
            .map(|m| format!(" ({})", marked(&m.to_string(), MAX_SHOWN)))
            .unwrap_or_default();
        return (
            StepOutcome::Mismatch(format!(
                "expected status {}, got {status}{msg}",
                describe_status_expect(&h.expect.status)
            )),
            sent,
            received,
            raw_output,
        );
    }

    match check_with(&Value::Object(response.headers), &cond_headers, false) {
        Err(e) => {
            return (
                StepOutcome::Error(format!("{e:#}")),
                sent,
                received,
                raw_output,
            );
        }
        Ok(Some(d)) => {
            return (
                StepOutcome::Mismatch(format!("header {d}")),
                sent,
                received,
                raw_output,
            );
        }
        Ok(None) => {}
    }

    if let Some(d) = h
        .expect
        .raw
        .as_ref()
        .and_then(|r| check_raw_expect(&response.bytes, r))
    {
        return (StepOutcome::Mismatch(d), sent, received, raw_output);
    }

    if let Some((alg, expected_sri)) = &expected_integrity {
        let actual_sri = sri_digest(*alg, &response.bytes);
        if actual_sri != *expected_sri {
            return (
                StepOutcome::Mismatch(format!(
                    "expected body integrity {expected_sri}, got {actual_sri} ({} bytes)",
                    response.bytes.len()
                )),
                sent,
                received,
                raw_output,
            );
        }
    }

    match check_with(&response.body, &cond_body, false) {
        Err(e) => {
            return (
                StepOutcome::Error(format!("{e:#}")),
                sent,
                received,
                raw_output,
            );
        }
        Ok(Some(d)) => return (StepOutcome::Mismatch(d), sent, received, raw_output),
        Ok(None) => {}
    }

    // Extract saves: SRI integrity from raw bytes, path/regex from parsed body.
    let (byte_saves, body_saves): (BTreeMap<_, _>, BTreeMap<_, _>) = h
        .save
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .partition(|(_, v)| matches!(v, SaveSpec::Integrity(_)));

    match extract_saves(&response.body, &body_saves, &mut ctx.vars) {
        Ok(extracted) => {
            for secret in extracted.secrets {
                ctx.record_secret(secret);
            }
            for (name, save_spec) in byte_saves {
                if let SaveSpec::Integrity(spec) = save_spec {
                    let digest = sri_digest(spec.integrity, &response.bytes);
                    if is_secret_field(&name) {
                        ctx.record_secret(digest.clone());
                    }
                    ctx.vars.insert(name, digest);
                }
            }
            let mut detail = describe_ok(Some(status), &cond_body, false);
            for c in &cond_headers {
                detail.push_str(&format!(", header {}", json_match::describe(c)));
            }
            if let Some(raw) = &h.expect.raw {
                detail.push_str(&format!(", raw {} bytes", response.bytes.len()));
                if let Some(prefix) = &raw.starts_with {
                    detail.push_str(&format!(" starting with {prefix:?}"));
                }
            }
            if let Some((_, expected_sri)) = &expected_integrity {
                detail.push_str(&format!(", integrity {expected_sri}"));
            }
            (StepOutcome::Match(detail), sent, received, raw_output)
        }
        Err(e) => (
            StepOutcome::Mismatch(format!("{e:#}")),
            sent,
            received,
            raw_output,
        ),
    }
}

type ConcurrentShot = (std::result::Result<HttpResponse, String>, u128, u128);

struct PrevalidatedConcurrent<'a> {
    each_body: Vec<Condition>,
    groups: &'a [crate::spec::ResponseGroup],
}

/// Validates every variable reference across `expect.body` and `expect.responses`
/// BEFORE firing any concurrent request. Variables saved by an earlier group
/// are visible to subsequent groups in the same step.
fn prevalidate_concurrent<'a>(
    ctx: &ExecCtx<'_>,
    s: &'a HttpConcurrentStep,
) -> Result<PrevalidatedConcurrent<'a>> {
    let each_body = interpolate_conditions(&s.expect.body, &ctx.vars).context("expect.body")?;
    let mut simulated_vars = ctx.vars.clone();
    for (idx, group) in s.expect.responses.iter().enumerate() {
        interpolate_conditions(&group.body, &simulated_vars)
            .with_context(|| format!("expect.responses[{idx}].body"))?;
        for var_name in group.save.keys() {
            simulated_vars
                .entry(var_name.clone())
                .or_insert_with(|| "placeholder-not-yet-extracted".to_string());
        }
    }
    Ok(PrevalidatedConcurrent {
        each_body,
        groups: &s.expect.responses,
    })
}

pub(super) fn step_http_concurrent(
    ctx: &mut ExecCtx<'_>,
    s: &HttpConcurrentStep,
) -> (StepOutcome, Value, Value, Value) {
    ctx.target.request_sent();
    let prevalidated = match prevalidate_concurrent(ctx, s) {
        Ok(p) => p,
        Err(e) => {
            return (
                StepOutcome::Error(format!("{e:#}")),
                Value::Null,
                Value::Null,
                Value::Null,
            );
        }
    };

    let mut prepared = Vec::with_capacity(s.requests.len());
    for (idx, req) in s.requests.iter().enumerate() {
        match prepare_http_request(ctx, req) {
            Ok(p) => prepared.push(p),
            Err((e, _)) => {
                return (
                    prepare_failure_outcome(ctx, format!("request {}: {e}", idx + 1)),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                );
            }
        }
    }

    let sent = Value::Array(prepared.iter().map(|p| p.sent_evidence.clone()).collect());
    if ctx.config.http_delay_ms > 0 {
        sleep(Duration::from_millis(ctx.config.http_delay_ms));
    }

    let limit = ctx.config.http_rate_limit.as_ref();
    let targets: Vec<_> = prepared.iter().map(PreparedRequest::target).collect();
    if let Some(interleave) = &s.interleave {
        let Some(proxy) = &ctx.target.pg_proxy else {
            let why = "interleave: no Postgres proxy was started".to_string();
            return (StepOutcome::Error(why), sent, Value::Null, Value::Null);
        };
        let (shots, report) = paced(limit, &targets, || {
            send_interleaved(ctx, &prepared, proxy, interleave)
        });
        let answers = check_shots(ctx, s, &prevalidated, sent, shots);
        ctx.bursts.push(StepBurst {
            step: s.name.clone(),
            report: report.clone(),
        });
        return (
            with_order(answers.0, &report),
            answers.1,
            answers.2,
            answers.3,
        );
    }

    let barrier = std::sync::Barrier::new(prepared.len());
    let shots: Vec<ConcurrentShot> = paced(limit, &targets, || {
        let launch = Instant::now();
        std::thread::scope(|scope| {
            let handles: Vec<_> = prepared
                .iter()
                .map(|req| {
                    let (agent, barrier) = (&ctx.agent, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        let sent_ms = launch.elapsed().as_millis();
                        let resp = send_http(agent, req);
                        let recv_ms = launch.elapsed().as_millis();
                        (resp, sent_ms, recv_ms)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("concurrent http worker panicked"))
                .collect()
        })
    });
    check_shots(ctx, s, &prevalidated, sent, shots)
}

/// Sends the requests one after the other, each one once the one before is at the database, and
/// lets their commands go in the order of the schedule.
fn send_interleaved(
    ctx: &ExecCtx<'_>,
    prepared: &[PreparedRequest],
    proxy: &PgProxy,
    interleave: &InterleaveSpec,
) -> (Vec<ConcurrentShot>, BurstReport) {
    let burst = proxy.begin(prepared.len());
    let launch = Instant::now();
    std::thread::scope(|scope| {
        let handles: Vec<_> = (1..)
            .zip(prepared)
            .map(|(k, req)| {
                let (agent, burst) = (&ctx.agent, &burst);
                scope.spawn(move || {
                    burst.wait_launch(k);
                    let sent_ms = launch.elapsed().as_millis();
                    let resp = send_http(agent, req);
                    let recv_ms = launch.elapsed().as_millis();
                    burst.finished(k);
                    (resp, sent_ms, recv_ms)
                })
            })
            .collect();
        let database_url = ctx.target.database_url.as_deref().unwrap_or_default();
        let report = burst.drive(interleave.plan(), database_url);
        let join = |h: std::thread::ScopedJoinHandle<'_, ConcurrentShot>| {
            h.join().expect("concurrent http worker panicked")
        };
        (handles.into_iter().map(join).collect(), report)
    })
}

/// Adds the order to what the step says. An answer that the hold may have caused counts for
/// nothing.
fn with_order(outcome: StepOutcome, report: &BurstReport) -> StepOutcome {
    let order = report.describe_order();
    match (outcome, &report.uncontrolled) {
        (StepOutcome::Match(d) | StepOutcome::Mismatch(d), Some(why)) if report.disturbed => {
            StepOutcome::Error(format!("the order was not controlled: {why} ({d})"))
        }
        (StepOutcome::Match(d), None) => StepOutcome::Match(format!("{d}; order {order}")),
        (StepOutcome::Mismatch(d), None) => StepOutcome::Mismatch(format!("{d}; order {order}")),
        (StepOutcome::Match(d), Some(why)) => {
            StepOutcome::Match(format!("{d}; order not controlled: {why}"))
        }
        (StepOutcome::Mismatch(d), Some(why)) => {
            StepOutcome::Mismatch(format!("{d}; order not controlled: {why}"))
        }
        (error, _) => error,
    }
}

/// Checks the answers of a concurrent step.
fn check_shots(
    ctx: &mut ExecCtx<'_>,
    s: &HttpConcurrentStep,
    prevalidated: &PrevalidatedConcurrent<'_>,
    sent: Value,
    shots: Vec<ConcurrentShot>,
) -> (StepOutcome, Value, Value, Value) {
    let received = Value::Array(
        shots
            .iter()
            .map(|(res, sent_ms, recv_ms)| match res {
                Ok(r) => json!({
                    "status": r.status,
                    "body": r.body_for_evidence(),
                    "sent_ms": sent_ms,
                    "received_ms": recv_ms,
                }),
                Err(e) => json!({
                    "error": e,
                    "sent_ms": sent_ms,
                    "received_ms": recv_ms,
                }),
            })
            .collect(),
    );

    let mut responses = Vec::with_capacity(shots.len());
    for (idx, (res, _, _)) in shots.iter().enumerate() {
        match res {
            Ok(r) => responses.push(r),
            Err(e) => {
                return (
                    StepOutcome::Error(format!("request {}: {e}", idx + 1)),
                    sent,
                    received,
                    Value::Null,
                );
            }
        }
    }

    let raw_output = Value::Array(
        responses
            .iter()
            .map(|r| json!({ "status": r.status, "body": r.body }))
            .collect(),
    );

    let statuses: Vec<u16> = responses.iter().map(|r| r.status).collect();
    let status_list = statuses
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(", ");

    if let Some(bad) = statuses.iter().find(|st| !s.expect.status.accepts(**st)) {
        return (
            StepOutcome::Mismatch(format!(
                "expected status {} on every response, got {bad} (statuses: {status_list})",
                describe_status_expect(&s.expect.status)
            )),
            sent,
            received,
            raw_output,
        );
    }

    for (status_code, expected_count) in &s.expect.counts {
        let actual_count = statuses.iter().filter(|st| *st == status_code).count();
        if actual_count != *expected_count {
            return (
                StepOutcome::Mismatch(format!(
                    "expected {expected_count} responses with status {status_code}, got {actual_count} (statuses: {status_list})"
                )),
                sent,
                received,
                raw_output,
            );
        }
    }

    match check_concurrent_bodies(ctx, prevalidated, &responses, &status_list) {
        Err(e) => (
            StepOutcome::Error(format!("{e:#}")),
            sent,
            received,
            raw_output,
        ),
        Ok(Err(mismatch)) => (StepOutcome::Mismatch(mismatch), sent, received, raw_output),
        Ok(Ok(extra)) => (
            StepOutcome::Match(format!(
                "{} concurrent responses: {status_list}{extra}",
                statuses.len()
            )),
            sent,
            received,
            raw_output,
        ),
    }
}

fn check_concurrent_bodies(
    ctx: &mut ExecCtx<'_>,
    prevalidated: &PrevalidatedConcurrent<'_>,
    responses: &[&HttpResponse],
    status_list: &str,
) -> Result<std::result::Result<String, String>> {
    let mut extra = String::new();
    for (idx, resp) in responses.iter().enumerate() {
        if let Some(d) = check_with(&resp.body, &prevalidated.each_body, false)? {
            return Ok(Err(format!("response {} ({}): {d}", idx + 1, resp.status)));
        }
    }
    if !prevalidated.each_body.is_empty() {
        extra.push_str(&format!(
            "; each: {}",
            describe_ok(None, &prevalidated.each_body, false)
        ));
    }

    for group in prevalidated.groups {
        let conds = interpolate_conditions(&group.body, &ctx.vars).context("group condition")?;
        let mut matched = Vec::new();
        for resp in responses {
            if group
                .status
                .as_ref()
                .is_none_or(|st| st.accepts(resp.status))
                && check_with(&resp.body, &conds, false)?.is_none()
            {
                matched.push(*resp);
            }
        }
        let label = match &group.status {
            Some(st) => format!(
                "with status {} and {}",
                describe_status_expect(st),
                describe_ok(None, &conds, false)
            ),
            None => format!("with {}", describe_ok(None, &conds, false)),
        };
        if matched.len() != group.count {
            return Ok(Err(format!(
                "expected {} responses {label}, got {} (statuses: {status_list})",
                group.count,
                matched.len()
            )));
        }
        extra.push_str(&format!("; {} {label}", matched.len()));
        if !group.save.is_empty() {
            match extract_saves(&matched[0].body, &group.save, &mut ctx.vars) {
                Ok(extracted) => {
                    for secret in extracted.secrets {
                        ctx.record_secret(secret);
                    }
                    let saved_names: Vec<&str> = group.save.keys().map(String::as_str).collect();
                    extra.push_str(&format!(" (saved {})", saved_names.join(", ")));
                }
                Err(e) => return Ok(Err(format!("group {label}: {e:#}"))),
            }
        }
    }
    Ok(Ok(extra))
}
