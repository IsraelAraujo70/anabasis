use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::chaos::{ChaosCallback, ChaosFault};
use crate::config::ClockKind;
use crate::env_guard;
use crate::json_match::{
    check_with, extract_saves, interpolate, interpolate_conditions, interpolate_json,
};
use crate::redact::{self, REDACTED};
use crate::spec::{ChaosAction, ChaosStep, ClockAction, ClockStep, Condition, HttpMethod};

use super::http::{PreparedBody, PreparedRequest, send_http};
use super::{ExecCtx, StepOutcome, describe_ok, method_name};

// -----------------------------------------------------------------------------
// Chaos (`type: chaos`) and Virtual Clock (`type: clock`)
// -----------------------------------------------------------------------------

static CALLBACK_VAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([A-Za-z_][A-Za-z0-9_]*)\}\}").unwrap());

fn interpolate_callback_str(input: &str, vars: &BTreeMap<String, String>) -> Result<String> {
    let mut missing = None;
    let out = CALLBACK_VAR_RE.replace_all(input, |caps: &regex::Captures| {
        let name = &caps[1];
        if name == "call_index" {
            return caps[0].to_string();
        }
        match vars.get(name) {
            Some(v) => v.clone(),
            None => {
                missing.get_or_insert_with(|| name.to_string());
                String::new()
            }
        }
    });
    if let Some(name) = missing {
        bail!("variable {{{{{name}}}}} used before being saved");
    }
    Ok(out.into_owned())
}

fn interpolate_callback_json(val: &Value, vars: &BTreeMap<String, String>) -> Result<Value> {
    Ok(match val {
        Value::String(s) => Value::String(interpolate_callback_str(s, vars)?),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| interpolate_callback_json(v, vars))
                .collect::<Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    Ok((
                        interpolate_callback_str(k, vars)?,
                        interpolate_callback_json(v, vars)?,
                    ))
                })
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

fn interpolate_callback(
    cb: &ChaosCallback,
    vars: &BTreeMap<String, String>,
) -> Result<ChaosCallback> {
    let path = interpolate_callback_str(&cb.path, vars)?;
    let mut headers = BTreeMap::new();
    for (k, v) in &cb.headers {
        headers.insert(k.clone(), interpolate_callback_str(v, vars)?);
    }
    let body = cb
        .body
        .as_ref()
        .map(|v| interpolate_callback_json(v, vars))
        .transpose()?;
    let body_text = cb
        .body_text
        .as_ref()
        .map(|s| interpolate_callback_str(s, vars))
        .transpose()?;
    Ok(ChaosCallback {
        service: cb.service.clone(),
        method: cb.method,
        path,
        headers,
        body,
        body_text,
    })
}

fn interpolate_fault(fault: &ChaosFault, vars: &BTreeMap<String, String>) -> Result<ChaosFault> {
    Ok(match fault {
        ChaosFault::Normal => ChaosFault::Normal,
        ChaosFault::Drop => ChaosFault::Drop,
        ChaosFault::Status {
            status,
            body,
            body_text,
            headers,
        } => {
            let mut interp_headers = BTreeMap::new();
            for (k, v) in headers {
                interp_headers.insert(k.clone(), interpolate(v, vars)?);
            }
            ChaosFault::Status {
                status: *status,
                body: body
                    .as_ref()
                    .map(|v| interpolate_json(v, vars))
                    .transpose()?,
                body_text: body_text
                    .as_ref()
                    .map(|s| interpolate(s, vars))
                    .transpose()?,
                headers: interp_headers,
            }
        }
        ChaosFault::Delay { delay_ms, inner } => ChaosFault::Delay {
            delay_ms: *delay_ms,
            inner: inner
                .as_ref()
                .map(|f| interpolate_fault(f, vars).map(Box::new))
                .transpose()?,
        },
        ChaosFault::TimeoutAfterAccept { hold_ms, callback } => ChaosFault::TimeoutAfterAccept {
            hold_ms: *hold_ms,
            callback: callback
                .as_ref()
                .map(|cb| interpolate_callback(cb, vars))
                .transpose()?,
        },
        ChaosFault::Duplicate {
            times,
            delay_between_ms,
            callback,
        } => ChaosFault::Duplicate {
            times: *times,
            delay_between_ms: *delay_between_ms,
            callback: interpolate_callback(callback, vars)?,
        },
        ChaosFault::Reorder {
            buffer_size,
            order,
            callback,
        } => ChaosFault::Reorder {
            buffer_size: *buffer_size,
            order: order.clone(),
            callback: callback
                .as_ref()
                .map(|cb| interpolate_callback(cb, vars))
                .transpose()?,
        },
    })
}

fn evaluate_chaos_expect_and_save(
    ctx: &mut ExecCtx<'_>,
    c: &ChaosStep,
    sent: Value,
    raw_output: Value,
    received_evidence: Value,
    default_detail: String,
) -> (StepOutcome, Value, Value, Value) {
    let conds = match interpolate_conditions(&c.expect, &ctx.vars) {
        Ok(list) => list,
        Err(e) => {
            return (
                StepOutcome::Error(format!("chaos expect: {e:#}")),
                sent,
                received_evidence,
                raw_output,
            );
        }
    };

    match check_with(&raw_output, &conds, false) {
        Err(e) => (
            StepOutcome::Error(format!("{e:#}")),
            sent,
            received_evidence,
            raw_output,
        ),
        Ok(Some(mismatch)) => (
            StepOutcome::Mismatch(mismatch),
            sent,
            received_evidence,
            raw_output,
        ),
        Ok(None) => match extract_saves(&raw_output, &c.save, &mut ctx.vars) {
            Ok(extracted) => {
                for secret in extracted.secrets {
                    ctx.record_secret(secret);
                }
                let cond_detail = describe_ok(None, &conds, false);
                let detail = if cond_detail.is_empty() {
                    default_detail
                } else {
                    cond_detail
                };
                (
                    StepOutcome::Match(detail),
                    sent,
                    received_evidence,
                    raw_output,
                )
            }
            Err(e) => (
                StepOutcome::Mismatch(format!("{e:#}")),
                sent,
                received_evidence,
                raw_output,
            ),
        },
    }
}

pub(super) fn step_chaos(
    ctx: &mut ExecCtx<'_>,
    c: &ChaosStep,
) -> (StepOutcome, Value, Value, Value) {
    let Some(handle) = ctx.target.chaos_providers.get(&c.provider).cloned() else {
        return (
            StepOutcome::Error(format!("chaos provider '{}' is not running", c.provider)),
            json!({ "provider": c.provider, "action": c.action }),
            Value::Null,
            Value::Null,
        );
    };

    match c.action {
        ChaosAction::SetFault => {
            let Some(raw_fault) = &c.fault else {
                return (
                    StepOutcome::Error("chaos set_fault missing fault rule".into()),
                    json!({ "provider": c.provider, "action": "set_fault" }),
                    Value::Null,
                    Value::Null,
                );
            };
            let fault = match interpolate_fault(raw_fault, &ctx.vars) {
                Ok(f) => f,
                Err(e) => {
                    return (
                        StepOutcome::Error(format!("chaos set_fault: {e:#}")),
                        json!({ "provider": c.provider, "action": "set_fault" }),
                        Value::Null,
                        Value::Null,
                    );
                }
            };
            let route_path = match c
                .route_path
                .as_deref()
                .map(|p| interpolate(p, &ctx.vars))
                .transpose()
            {
                Ok(p) => p,
                Err(e) => {
                    return (
                        StepOutcome::Error(format!("chaos route_path: {e:#}")),
                        json!({ "provider": c.provider, "action": "set_fault" }),
                        Value::Null,
                        Value::Null,
                    );
                }
            };
            let fault_kind = fault.kind_name();
            let sent = json!({
                "provider": c.provider,
                "action": "set_fault",
                "fault": fault_kind,
                "route_path": route_path,
                "skip_calls": c.skip_calls,
                "for_calls": c.for_calls,
            });
            match handle.set_fault(fault, route_path, c.skip_calls, c.for_calls) {
                Ok(()) => {
                    let received = json!({ "provider": c.provider, "fault": fault_kind });
                    (
                        StepOutcome::Match(format!("{}: set fault {fault_kind}", c.provider)),
                        sent,
                        received.clone(),
                        received,
                    )
                }
                Err(e) => (
                    StepOutcome::Error(format!("chaos set_fault: {e:#}")),
                    sent,
                    Value::Null,
                    Value::Null,
                ),
            }
        }
        ChaosAction::Reset => {
            let sent = json!({
                "provider": c.provider,
                "action": "reset",
                "clear_calls": c.clear_calls,
            });
            handle.reset(c.clear_calls);
            let received =
                json!({ "provider": c.provider, "reset": true, "clear_calls": c.clear_calls });
            (
                StepOutcome::Match(format!("{}: reset to normal", c.provider)),
                sent,
                received.clone(),
                received,
            )
        }
        ChaosAction::Flush => {
            let sent = json!({ "provider": c.provider, "action": "flush" });
            match handle.flush() {
                Ok(summary) => {
                    let raw = serde_json::to_value(&summary).unwrap_or(Value::Null);
                    let redacted = redact::value(&raw, &ctx.secrets);
                    if summary.failed > 0 && !expects_delivery_error(&c.expect) {
                        let first_err = summary
                            .deliveries
                            .iter()
                            .find_map(|d| d.error.as_deref())
                            .unwrap_or("callback delivery failed");
                        return (
                            StepOutcome::Error(format!("chaos flush: {first_err}")),
                            sent,
                            redacted,
                            raw,
                        );
                    }
                    let default_detail =
                        format!("{}: flushed {} callback(s)", c.provider, summary.delivered);
                    evaluate_chaos_expect_and_save(ctx, c, sent, raw, redacted, default_detail)
                }
                Err(e) => (
                    StepOutcome::Error(format!("chaos flush: {e:#}")),
                    sent,
                    Value::Null,
                    Value::Null,
                ),
            }
        }
        ChaosAction::Deliver => {
            let raw_callbacks: Vec<&ChaosCallback> = if let Some(cb) = &c.callback {
                vec![cb]
            } else {
                c.callbacks.iter().collect()
            };
            let mut interpolated = Vec::with_capacity(raw_callbacks.len());
            for cb in raw_callbacks {
                match interpolate_callback(cb, &ctx.vars) {
                    Ok(icb) => interpolated.push(icb),
                    Err(e) => {
                        return (
                            StepOutcome::Error(format!("chaos deliver callback: {e:#}")),
                            json!({ "provider": c.provider, "action": "deliver" }),
                            Value::Null,
                            Value::Null,
                        );
                    }
                }
            }
            let sent = json!({
                "provider": c.provider,
                "action": "deliver",
                "callbacks": interpolated.len(),
                "duplicate": c.duplicate,
                "delay_between_ms": c.delay_between_ms,
                "reorder": c.reorder,
                "order": c.order,
            });
            match handle.deliver(
                &interpolated,
                c.duplicate,
                c.delay_between_ms,
                c.reorder,
                c.order.as_deref(),
            ) {
                Ok(summary) => {
                    let raw = serde_json::to_value(&summary).unwrap_or(Value::Null);
                    let redacted = redact::value(&raw, &ctx.secrets);
                    if summary.failed > 0 && !expects_delivery_error(&c.expect) {
                        let first_err = summary
                            .deliveries
                            .iter()
                            .find_map(|d| d.error.as_deref())
                            .unwrap_or("callback delivery failed");
                        return (
                            StepOutcome::Error(format!("chaos deliver: {first_err}")),
                            sent,
                            redacted,
                            raw,
                        );
                    }
                    let default_detail = format!(
                        "{}: delivered {} callback(s) (buffered {})",
                        c.provider, summary.delivered, summary.buffered
                    );
                    evaluate_chaos_expect_and_save(ctx, c, sent, raw, redacted, default_detail)
                }
                Err(e) => (
                    StepOutcome::Error(format!("chaos deliver: {e:#}")),
                    sent,
                    Value::Null,
                    Value::Null,
                ),
            }
        }
        ChaosAction::Inspect => {
            let sent = json!({ "provider": c.provider, "action": "inspect" });
            let raw = handle.inspect_raw();
            let redacted = redact::value(&raw, &ctx.secrets);
            let count = raw.get("count").and_then(Value::as_u64).unwrap_or(0);
            let default_detail = format!("{}: {count} recorded call(s)", c.provider);
            evaluate_chaos_expect_and_save(ctx, c, sent, raw, redacted, default_detail)
        }
    }
}

fn expects_delivery_error(conds: &[Condition]) -> bool {
    conds
        .iter()
        .any(|c| c.path == "failed" || c.path.ends_with(".error"))
}

pub(super) fn step_clock(
    ctx: &mut ExecCtx<'_>,
    c: &ClockStep,
) -> (StepOutcome, Value, Value, Value) {
    let Some(clock_cfg) = ctx.config.clock.as_ref() else {
        return (
            StepOutcome::Error("clock step requires 'clock' configuration in anabasis.yaml".into()),
            json!({ "action": c.action }),
            Value::Null,
            Value::Null,
        );
    };

    match clock_cfg.kind {
        ClockKind::File => step_clock_file(ctx, c, clock_cfg),
        ClockKind::Http => step_clock_http(ctx, c, clock_cfg),
    }
}

fn step_clock_file(
    ctx: &mut ExecCtx<'_>,
    c: &ClockStep,
    clock_cfg: &crate::config::ClockConfig,
) -> (StepOutcome, Value, Value, Value) {
    let Some(rel_path) = clock_cfg.path.as_deref() else {
        return (
            StepOutcome::Error("clock (kind: file) requires 'path'".into()),
            json!({ "kind": "file", "action": c.action }),
            Value::Null,
            Value::Null,
        );
    };
    let sent = json!({
        "kind": "file",
        "path": rel_path,
        "action": c.action,
    });

    let wall_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64;

    let (now_ms, offset_s, summary_text) = match c.action {
        ClockAction::Advance { seconds } => {
            let Some(delta_ms) = seconds.checked_mul(1000) else {
                return (
                    StepOutcome::Error("clock advance seconds overflow".into()),
                    sent,
                    Value::Null,
                    Value::Null,
                );
            };
            ctx.clock_offset_s = ctx.clock_offset_s.saturating_add(seconds);
            let now = match ctx.clock_fixed_ms {
                Some(fixed) => {
                    let next = fixed.saturating_add(delta_ms);
                    ctx.clock_fixed_ms = Some(next);
                    next
                }
                None => wall_ms.saturating_add(ctx.clock_offset_s.saturating_mul(1000)),
            };
            (now, ctx.clock_offset_s, format!("clock advance {seconds}s"))
        }
        ClockAction::Set { epoch_ms } => {
            ctx.clock_fixed_ms = Some(epoch_ms);
            ctx.clock_offset_s = (epoch_ms - wall_ms) / 1000;
            (
                epoch_ms,
                ctx.clock_offset_s,
                format!("clock set {epoch_ms}"),
            )
        }
        ClockAction::Reset => {
            ctx.clock_fixed_ms = None;
            ctx.clock_offset_s = 0;
            (wall_ms, 0, "clock reset".to_string())
        }
    };

    let payload = json!({
        "now_ms": now_ms,
        "offset_s": offset_s,
    });

    match write_clock_file_atomic(&ctx.target.root_dir, rel_path, &payload) {
        Ok(()) => (
            StepOutcome::Match(summary_text),
            sent,
            payload.clone(),
            payload,
        ),
        Err(e) => (
            StepOutcome::Error(format!("clock file write: {e:#}")),
            sent,
            Value::Null,
            Value::Null,
        ),
    }
}

fn write_clock_file_atomic(root_dir: &Path, rel_path: &str, payload: &Value) -> Result<()> {
    let base_canon = root_dir
        .canonicalize()
        .with_context(|| format!("failed to canonicalize root_dir {}", root_dir.display()))?;
    let target = base_canon.join(rel_path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create clock parent dir {}", parent.display()))?;
        let parent_canon = parent.canonicalize()?;
        if !parent_canon.starts_with(&base_canon) {
            bail!("clock.path '{rel_path}' resolves outside root directory");
        }
    }
    if let Ok(meta) = std::fs::symlink_metadata(&target)
        && meta.file_type().is_symlink()
    {
        bail!("clock.path '{rel_path}' cannot be a symlink");
    }

    let mut tmp_name = target.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = target.with_file_name(tmp_name);
    let content = format!("{}\n", serde_json::to_string_pretty(payload)?);
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp_path)
            .with_context(|| format!("failed to create temp clock file {}", tmp_path.display()))?;
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp_path, &target)
        .with_context(|| format!("failed to replace clock file {}", target.display()))?;
    Ok(())
}

fn step_clock_http(
    ctx: &mut ExecCtx<'_>,
    c: &ClockStep,
    clock_cfg: &crate::config::ClockConfig,
) -> (StepOutcome, Value, Value, Value) {
    let base_url = match (&clock_cfg.service, &clock_cfg.url) {
        (Some(svc), None) => match ctx.target.services.get(svc) {
            Some(s) => s.base_url.trim_end_matches('/').to_string(),
            None => {
                return (
                    StepOutcome::Error(format!(
                        "clock service '{svc}' is not active in run target"
                    )),
                    json!({ "kind": "http", "service": svc, "action": c.action }),
                    Value::Null,
                    Value::Null,
                );
            }
        },
        (None, Some(url)) => url.trim_end_matches('/').to_string(),
        _ => {
            return (
                StepOutcome::Error(
                    "clock (kind: http) requires exactly one of service or url".into(),
                ),
                json!({ "kind": "http", "action": c.action }),
                Value::Null,
                Value::Null,
            );
        }
    };

    let path = clock_cfg.http_path();
    let url = format!("{base_url}{path}");
    let (method, body, summary_text) = match c.action {
        ClockAction::Advance { seconds } => (
            method_name(clock_cfg.method),
            Some(json!({ "action": "advance", "seconds": seconds })),
            format!("clock advance {seconds}s"),
        ),
        ClockAction::Set { epoch_ms } => (
            method_name(clock_cfg.method),
            Some(json!({ "action": "set", "epoch_ms": epoch_ms })),
            format!("clock set {epoch_ms}"),
        ),
        ClockAction::Reset => {
            let m = method_name(clock_cfg.reset_method);
            let b = match clock_cfg.reset_method {
                HttpMethod::Delete | HttpMethod::Get | HttpMethod::Options => None,
                HttpMethod::Post | HttpMethod::Put | HttpMethod::Patch => {
                    Some(json!({ "action": "reset" }))
                }
            };
            (m, b, "clock reset".to_string())
        }
    };

    let mut headers = Vec::new();
    let mut evidence_headers = Map::new();
    if let Some(h) = &clock_cfg.header {
        let display = if env_guard::is_secret_header(&h.name) {
            ctx.record_secret(h.value.clone());
            REDACTED.to_string()
        } else {
            h.value.clone()
        };
        evidence_headers.insert(h.name.clone(), json!(display));
        headers.push((h.name.clone(), h.value.clone()));
    }
    for (k, v) in &clock_cfg.headers {
        let display = if env_guard::is_secret_header(k) {
            ctx.record_secret(v.clone());
            REDACTED.to_string()
        } else {
            v.clone()
        };
        evidence_headers.insert(k.clone(), json!(display));
        headers.push((k.clone(), v.clone()));
    }

    let sent = json!({
        "kind": "http",
        "service": clock_cfg.service,
        "method": method,
        "path": path,
        "headers": evidence_headers,
        "action": c.action,
        "body": body,
    });

    let prepared = PreparedRequest {
        url,
        method,
        headers,
        body: match body {
            Some(v) => PreparedBody::Json(v),
            None => PreparedBody::None,
        },
        sent_evidence: sent.clone(),
    };

    match send_http(&ctx.agent, &prepared) {
        Ok(resp) => {
            let received = json!({
                "status": resp.status,
                "body": resp.body_for_evidence(),
            });
            if (200..=299).contains(&resp.status) {
                (
                    StepOutcome::Match(format!("{summary_text} (status {})", resp.status)),
                    sent,
                    received,
                    resp.body,
                )
            } else {
                (
                    StepOutcome::Error(format!(
                        "clock endpoint {method} {path} returned HTTP {}",
                        resp.status
                    )),
                    sent,
                    received,
                    resp.body,
                )
            }
        }
        Err(e) => (
            StepOutcome::Error(format!("clock http error: {e}")),
            sent,
            Value::Null,
            Value::Null,
        ),
    }
}
