use std::io::Read;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail};
use regex::Regex;
use serde_json::Value;

use crate::env_guard;
use crate::json_match;
use crate::runner::method_name;

use super::MAX_CALLBACK_RESPONSE_BYTES;
use super::controller::{ChaosServerInner, RenderedCallback};
use anabasis_core::chaos::{CallbackDeliveryRecord, ChaosCallback, DeliverySummary};

static REQUEST_BODY_PLACEHOLDER_RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
    Regex::new(r"\{\{request\.body(?:\.([A-Za-z0-9_.-]+))?\}\}").unwrap()
});
static CALL_INDEX_PLACEHOLDER: &str = "{{call_index}}";

// -----------------------------------------------------------------------------
// Callback template rendering & loopback HTTP delivery
// -----------------------------------------------------------------------------

pub(super) fn render_callback(
    cb: &ChaosCallback,
    request_body: &Value,
    call_index: usize,
) -> Result<RenderedCallback> {
    let path = render_callback_str(&cb.path, request_body, call_index)?;
    if !path.starts_with('/') || path.bytes().any(|b| b <= 0x1F || b == 0x7F) {
        // Not the path itself: it may have a credential of the request.
        bail!("rendered callback path must start with '/' and contain no control chars");
    }

    let mut headers = Vec::with_capacity(cb.headers.len());
    for (k, v) in &cb.headers {
        let rendered_val = render_callback_str(v, request_body, call_index)?;
        headers.push((k.clone(), rendered_val));
    }

    let has_ct = headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"));

    let (body_bytes, content_type) = match (&cb.body, &cb.body_text) {
        (Some(val), None) => {
            let rendered_val = render_callback_json(val, request_body, call_index)?;
            let ct = (!has_ct).then(|| "application/json".to_string());
            (Some(serde_json::to_vec(&rendered_val)?), ct)
        }
        (None, Some(text)) => {
            let rendered_text = render_callback_str(text, request_body, call_index)?;
            let ct = (!has_ct).then(|| "text/plain; charset=utf-8".to_string());
            (Some(rendered_text.into_bytes()), ct)
        }
        (None, None) => (None, None),
        (Some(_), Some(_)) => bail!("callback body and body_text are mutually exclusive"),
    };

    Ok(RenderedCallback {
        service: cb.service.clone(),
        method: cb.method,
        path,
        headers,
        body_bytes,
        content_type,
    })
}

fn render_callback_str(input: &str, request_body: &Value, call_index: usize) -> Result<String> {
    let with_idx = input.replace(CALL_INDEX_PLACEHOLDER, &call_index.to_string());
    let mut missing: Option<String> = None;
    let rendered = REQUEST_BODY_PLACEHOLDER_RE.replace_all(&with_idx, |caps: &regex::Captures| {
        let subpath = caps.get(1).map_or("", |m| m.as_str());
        match json_match::lookup(request_body, subpath) {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => {
                missing.get_or_insert_with(|| {
                    if subpath.is_empty() {
                        "request.body".to_string()
                    } else {
                        format!("request.body.{subpath}")
                    }
                });
                String::new()
            }
        }
    });
    if let Some(path) = missing {
        bail!("callback placeholder '{{{{{path}}}}}' not found in incoming request body");
    }
    Ok(rendered.into_owned())
}

fn render_callback_json(val: &Value, request_body: &Value, call_index: usize) -> Result<Value> {
    Ok(match val {
        Value::String(s) => Value::String(render_callback_str(s, request_body, call_index)?),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| render_callback_json(v, request_body, call_index))
                .collect::<Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    Ok((
                        render_callback_str(k, request_body, call_index)?,
                        render_callback_json(v, request_body, call_index)?,
                    ))
                })
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

pub(super) fn deliver_rendered_callback(
    inner: &ChaosServerInner,
    cb: &RenderedCallback,
) -> CallbackDeliveryRecord {
    let method_str = method_name(cb.method).to_string();
    let base_url = {
        let guard = inner.service_urls.read().unwrap_or_else(|e| e.into_inner());
        guard.get(&cb.service).cloned()
    };
    let Some(base_url) = base_url else {
        return CallbackDeliveryRecord {
            service: cb.service.clone(),
            method: method_str,
            path: cb.path.clone(),
            status: None,
            error: Some(format!(
                "callback target service '{}' is not active in run target",
                cb.service
            )),
            body: Value::Null,
        };
    };

    if !inner.allow_non_loopback_services && !env_guard::is_loopback_url(&base_url) {
        return CallbackDeliveryRecord {
            service: cb.service.clone(),
            method: method_str,
            path: cb.path.clone(),
            status: None,
            error: Some(format!(
                "callback target service '{}' URL '{}' is outside loopback",
                cb.service, base_url
            )),
            body: Value::Null,
        };
    }

    let url = format!("{}{}", base_url.trim_end_matches('/'), cb.path);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .redirects(0)
        .build();
    let mut req = agent.request(&method_str, &url);
    for (k, v) in &cb.headers {
        req = req.set(k, v);
    }
    if let Some(ct) = &cb.content_type {
        req = req.set("content-type", ct);
    }

    let response = match &cb.body_bytes {
        Some(bytes) => req.send_bytes(bytes),
        None => req.call(),
    };

    match response {
        Ok(resp) | Err(ureq::Error::Status(_, resp)) => {
            let status = resp.status();
            let mut bytes = Vec::new();
            let _ = resp
                .into_reader()
                .take(MAX_CALLBACK_RESPONSE_BYTES)
                .read_to_end(&mut bytes);
            let body = if bytes.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice::<Value>(&bytes)
                    .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
            };
            CallbackDeliveryRecord {
                service: cb.service.clone(),
                method: method_str,
                path: cb.path.clone(),
                status: Some(status),
                error: None,
                body,
            }
        }
        Err(e) => CallbackDeliveryRecord {
            service: cb.service.clone(),
            method: method_str,
            path: cb.path.clone(),
            status: None,
            error: Some(format!("callback delivery to {url} failed: {e}")),
            body: Value::Null,
        },
    }
}

pub(super) fn summarize_deliveries(
    deliveries: Vec<CallbackDeliveryRecord>,
    buffered: usize,
) -> DeliverySummary {
    let failed = deliveries.iter().filter(|d| d.error.is_some()).count();
    let delivered = deliveries.len().saturating_sub(failed);
    DeliverySummary {
        delivered,
        failed,
        buffered,
        deliveries,
    }
}

pub(super) fn apply_reorder<T>(mut items: Vec<T>, order: Option<&[usize]>) -> Vec<T> {
    if let Some(ord) = order
        && ord.len() == items.len()
    {
        let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
        let mut out = Vec::with_capacity(ord.len());
        for &idx in ord {
            if let Some(item) = slots.get_mut(idx).and_then(Option::take) {
                out.push(item);
            }
        }
        return out;
    }
    items.reverse();
    items
}

pub(super) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
