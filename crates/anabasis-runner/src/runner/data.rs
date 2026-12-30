use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::aws;
use crate::cause::Cause;
use crate::env_guard;
use crate::flow::look::Select;
use crate::json_match::{
    check_with, extract_saves, interpolate, interpolate_conditions, interpolate_json,
};
use crate::mysql_db;
use crate::redact::{marked, redact_value};
use crate::redis;
use crate::spec::{
    ChaosAction, DynamodbStep, LogStep, RedisStep, RedisWriteStep, SleepStep, SqlStep,
    SqlWriteStep, SqsStep, Step, WaitUntilStep,
};

use super::chaos_clock::step_chaos;
use super::http::step_http;
use super::template::{
    interpolate_conditions_runtime, interpolate_runtime, interpolate_runtime_json,
};
use super::{ExecCtx, StepOutcome, describe_ok, step_kind};

// -----------------------------------------------------------------------------
// SQL & SQL Write
// -----------------------------------------------------------------------------

fn connect_postgres(dsn: Option<&str>) -> Result<postgres::Client> {
    let url = dsn.ok_or_else(|| {
        anyhow::anyhow!("SQL step requires database configuration in anabasis.yaml")
    })?;
    postgres::Client::connect(url, postgres::NoTls)
        .context("failed to connect to Postgres database")
}

/// The address, when it is of a MySQL.
fn mysql_url(dsn: Option<&str>) -> Option<&str> {
    dsn.filter(|url| mysql_db::is_mysql(url))
}

pub(super) fn execute_sql_fixture(dsn: Option<&str>, sql: &str) -> Result<()> {
    if let Some(url) = mysql_url(dsn) {
        return mysql_db::run_script(url, sql);
    }
    let mut client = connect_postgres(dsn)?;
    let mut tx = client.transaction()?;
    tx.batch_execute(sql)?;
    tx.commit()?;
    Ok(())
}

/// A text for a parameter of any type, which Postgres reads as it reads a literal.
#[derive(Debug)]
pub(super) struct AnyText<'a>(pub &'a str);

impl postgres::types::ToSql for AnyText<'_> {
    fn to_sql(
        &self,
        _: &postgres::types::Type,
        out: &mut postgres::types::private::BytesMut,
    ) -> std::result::Result<postgres::types::IsNull, Box<dyn std::error::Error + Sync + Send>>
    {
        out.extend_from_slice(self.0.as_bytes());
        Ok(postgres::types::IsNull::No)
    }

    fn accepts(_: &postgres::types::Type) -> bool {
        true
    }

    fn encode_format(&self, _: &postgres::types::Type) -> postgres::types::Format {
        postgres::types::Format::Text
    }

    postgres::types::to_sql_checked!();
}

/// One statement that changes something, and how many rows it did.
pub(super) fn write_sql(
    dsn: Option<&str>,
    query: &str,
    given: &[String],
    within: Duration,
) -> Result<u64> {
    if let Some(url) = mysql_url(dsn) {
        return mysql_db::write(url, query, given, Some(within));
    }
    let mut client = connect_postgres(dsn)?;
    let mut tx = client.transaction()?;
    let limit = format!("SET LOCAL statement_timeout = {}", within.as_millis());
    tx.batch_execute(&limit)?;
    let given: Vec<_> = given.iter().map(|t| AnyText(t)).collect();
    let given: Vec<_> = (given.iter())
        .map(|t| t as &(dyn postgres::types::ToSql + Sync))
        .collect();
    let rows = tx.execute(query, &given)?;
    tx.commit()?;
    Ok(rows)
}

pub(super) fn query_sql_json(dsn: Option<&str>, query: &str) -> Result<Value> {
    query_sql_json_with(dsn, query, &[])
}

/// The same, with these texts for `$1`, `$2`... (`?` in MySQL)
pub(super) fn query_sql_json_with(
    dsn: Option<&str>,
    query: &str,
    given: &[String],
) -> Result<Value> {
    if let Some(url) = mysql_url(dsn) {
        return mysql_db::query(url, query, given);
    }
    let mut client = connect_postgres(dsn)?;
    let mut tx = client.build_transaction().read_only(true).start()?;
    let wrapped = format!(
        "SELECT coalesce(json_agg(t), '[]'::json)::text FROM ({}) t",
        query.trim().trim_end_matches(';').trim()
    );
    let given: Vec<_> = given.iter().map(|t| AnyText(t)).collect();
    let given: Vec<_> = (given.iter())
        .map(|t| t as &(dyn postgres::types::ToSql + Sync))
        .collect();
    let row = tx.query_one(wrapped.as_str(), &given)?;
    let json_text: String = row.get(0);
    tx.rollback()?;
    Ok(serde_json::from_str(&json_text)?)
}

/// The row that each of these finds in MySQL, by name.
pub(super) fn query_sql_each(dsn: Option<&str>, selects: &[Select]) -> Result<Value> {
    let url = mysql_url(dsn).context("the database is not a MySQL")?;
    let readings: Vec<_> = (selects.iter())
        .map(|s| mysql_db::Reading {
            name: &s.name,
            query: &s.query,
            ids: &s.ids,
        })
        .collect();
    mysql_db::query_each(url, &readings)
}

/// A database that answered with a syntax/data/integrity error blames the spec; a failure to
/// reach it blames the environment.
fn sql_error_outcome(err: &anyhow::Error, detail: String) -> StepOutcome {
    match Cause::of_error(err) {
        Cause::Spec => StepOutcome::SpecError(detail),
        _ => StepOutcome::Error(detail),
    }
}

pub(super) fn step_sql(ctx: &mut ExecCtx<'_>, s: &SqlStep) -> (StepOutcome, Value, Value, Value) {
    let query = match interpolate(&s.query, &ctx.vars) {
        Ok(q) => q,
        Err(e) => {
            return (
                StepOutcome::SpecError(format!("{e:#}")),
                Value::Null,
                Value::Null,
                Value::Null,
            );
        }
    };
    let conds = match interpolate_conditions(&s.expect, &ctx.vars) {
        Ok(c) => c,
        Err(e) => {
            return (
                StepOutcome::SpecError(format!("condition: {e:#}")),
                Value::Null,
                Value::Null,
                Value::Null,
            );
        }
    };
    let sent = json!({ "query": query });
    let rows = match query_sql_json(ctx.target.database_url.as_deref(), &query) {
        Ok(v) => v,
        Err(e) => {
            return (
                sql_error_outcome(&e, format!("sql: {e:#}")),
                sent,
                Value::Null,
                Value::Null,
            );
        }
    };
    let received = json!({ "rows": rows });
    match check_with(&rows, &conds, false) {
        Err(e) => (
            StepOutcome::SpecError(format!("{e:#}")),
            sent,
            received,
            rows,
        ),
        Ok(Some(d)) => (StepOutcome::Mismatch(d), sent, received, rows),
        Ok(None) => match extract_saves(&rows, &s.save, &mut ctx.vars) {
            Ok(extracted) => {
                for secret in extracted.secrets {
                    ctx.record_secret(secret);
                }
                let mut detail = describe_ok(None, &conds, false);
                if detail.is_empty() {
                    detail = format!("{} rows", rows.as_array().map_or(0, Vec::len));
                }
                (StepOutcome::Match(detail), sent, received, rows)
            }
            Err(e) => (
                StepOutcome::Mismatch(format!("{e:#}")),
                sent,
                received,
                rows,
            ),
        },
    }
}

pub(super) fn step_sql_write(
    ctx: &mut ExecCtx<'_>,
    s: &SqlWriteStep,
) -> (StepOutcome, Value, Value, Value) {
    let statement = match interpolate(&s.statement, &ctx.vars) {
        Ok(st) => st,
        Err(e) => {
            return (
                StepOutcome::SpecError(format!("{e:#}")),
                Value::Null,
                Value::Null,
                Value::Null,
            );
        }
    };
    let sent = json!({ "statement": statement, "rows": s.rows });
    let affected = (|| -> Result<u64> {
        if let Some(url) = mysql_url(ctx.target.database_url.as_deref()) {
            return mysql_db::write(url, &statement, &[], None);
        }
        let mut client = connect_postgres(ctx.target.database_url.as_deref())?;
        let mut tx = client.transaction()?;
        let n = tx.execute(statement.as_str(), &[])?;
        tx.commit()?;
        Ok(n)
    })();
    match affected {
        Err(e) => (
            sql_error_outcome(&e, format!("sql_write: {e:#}")),
            sent,
            Value::Null,
            Value::Null,
        ),
        Ok(n) => {
            let received = json!({ "rows": n });
            match s.rows {
                Some(expected) if expected != n => (
                    StepOutcome::Mismatch(format!("expected {expected} affected rows, got {n}")),
                    sent,
                    received.clone(),
                    received,
                ),
                _ => (
                    StepOutcome::Match(format!("{n} affected rows")),
                    sent,
                    received.clone(),
                    received,
                ),
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Redis & Redis Write
// -----------------------------------------------------------------------------

pub(super) fn step_redis(
    ctx: &mut ExecCtx<'_>,
    r: &RedisStep,
) -> (StepOutcome, Value, Value, Value) {
    let err = |e: anyhow::Error, sent: Value| {
        (
            StepOutcome::Error(format!("{e:#}")),
            sent,
            Value::Null,
            Value::Null,
        )
    };
    let spec_err = |e: anyhow::Error, sent: Value| {
        (
            StepOutcome::SpecError(format!("{e:#}")),
            sent,
            Value::Null,
            Value::Null,
        )
    };
    let Some(endpoint) = &ctx.target.redis else {
        return spec_err(
            anyhow::anyhow!("redis step requires redis configuration in anabasis.yaml"),
            Value::Null,
        );
    };

    enum RedisReadKind<'a> {
        Key(&'a str),
        Keys(&'a str),
        Queue(&'a str),
    }

    let kind = match (&r.key, &r.keys, &r.queue) {
        (Some(k), None, None) => RedisReadKind::Key(k),
        (None, Some(p), None) => RedisReadKind::Keys(p),
        (None, None, Some(q)) => RedisReadKind::Queue(q),
        _ => {
            return spec_err(
                anyhow::anyhow!("redis step requires exactly one of key, keys, or queue"),
                Value::Null,
            );
        }
    };

    let (label, raw_target, allow_wildcard) = match kind {
        RedisReadKind::Key(k) => ("key", k, false),
        RedisReadKind::Keys(p) => ("keys", p, true),
        RedisReadKind::Queue(q) => ("queue", q, false),
    };

    let target_str = match interpolate(raw_target, &ctx.vars) {
        Ok(s) => s,
        Err(e) => return spec_err(e, Value::Null),
    };
    let sent = json!({ label: target_str, "filter_count": r.filter.len() });

    if label != "queue" && !env_guard::is_valid_redis_key(&target_str, allow_wildcard) {
        return spec_err(
            anyhow::anyhow!("{label} '{target_str}' after interpolation is not a valid Redis key"),
            sent,
        );
    }

    let (filter, conds) = match (
        interpolate_conditions(&r.filter, &ctx.vars),
        interpolate_conditions(&r.expect, &ctx.vars),
    ) {
        (Ok(f), Ok(c)) => (f, c),
        (Err(e), _) | (_, Err(e)) => return spec_err(e.context("condition"), sent),
    };

    let raw_val = match match kind {
        RedisReadKind::Key(_) => endpoint.read_key(&target_str),
        RedisReadKind::Keys(_) => endpoint.read_keys(&target_str),
        RedisReadKind::Queue(_) => endpoint.read_queue(&target_str, &filter),
    } {
        Ok(v) => v,
        Err(e) => return err(e.context("redis"), sent),
    };

    // Never expose raw Redis values in evidence — only shape.
    let received = redis::shape_for_evidence(&raw_val);

    match check_with(&raw_val, &conds, true) {
        Err(e) => (
            StepOutcome::SpecError(format!("{e:#}")),
            sent,
            received,
            raw_val,
        ),
        Ok(Some(d)) => (StepOutcome::Mismatch(d), sent, received, raw_val),
        Ok(None) => match extract_saves(&raw_val, &r.save, &mut ctx.vars) {
            Ok(extracted) => {
                // Every value saved from Redis becomes a runtime secret!
                for secret in extracted.all {
                    ctx.record_secret(secret);
                }
                let mut detail = describe_ok(None, &conds, true);
                if !r.save.is_empty() {
                    let names: Vec<&str> = r.save.keys().map(String::as_str).collect();
                    detail = [detail, format!("saved {}", names.join(", "))]
                        .into_iter()
                        .filter(|p| !p.is_empty())
                        .collect::<Vec<_>>()
                        .join("; ");
                }
                (StepOutcome::Match(detail), sent, received, raw_val)
            }
            Err(e) => (
                StepOutcome::Mismatch(format!("{e:#}")),
                sent,
                received,
                raw_val,
            ),
        },
    }
}

pub(super) fn step_redis_write(
    ctx: &mut ExecCtx<'_>,
    e: &RedisWriteStep,
) -> (StepOutcome, Value, Value, Value) {
    let res = (|| -> Result<(Value, Value, Option<u64>)> {
        let Some(endpoint) = &ctx.target.redis else {
            bail!("redis_write step requires redis configuration in anabasis.yaml");
        };

        let resolve_key = |raw: &str, allow_wildcard: bool| -> Result<String> {
            let interpolated = interpolate(raw, &ctx.vars)?;
            if !env_guard::is_valid_redis_key(&interpolated, allow_wildcard) {
                bail!("'{interpolated}' after interpolation is not a valid Redis key");
            }
            Ok(interpolated)
        };
        let resolve_val = |raw: &Value| -> Result<String> {
            let text = env_guard::redis_value_text(&interpolate_json(raw, &ctx.vars)?);
            env_guard::validate_redis_value(&text)?;
            Ok(text)
        };

        if let Some(keys) = &e.delete {
            let resolved: Vec<String> = keys
                .iter()
                .map(|k| resolve_key(k, false))
                .collect::<Result<_>>()?;
            let deleted = endpoint.del(&resolved)?;
            return Ok((
                json!({ "delete": resolved }),
                json!({ "deleted": deleted }),
                Some(deleted),
            ));
        }

        if let Some(pat) = &e.delete_pattern {
            let resolved = resolve_key(pat, true)?;
            if !env_guard::is_valid_delete_pattern(&resolved) {
                bail!(
                    "delete_pattern '{resolved}' after interpolation must contain '*' with a non-empty fixed prefix"
                );
            }
            let (matched, deleted) = endpoint.del_pattern(&resolved)?;
            return Ok((
                json!({ "delete_pattern": resolved }),
                json!({ "keys": matched, "deleted": deleted }),
                Some(deleted),
            ));
        }

        if let Some(set) = &e.set {
            let key = resolve_key(&set.key, false)?;
            let val = resolve_val(&set.value)?;
            endpoint.set_px(&key, &val, set.ttl_ms)?;
            return Ok((
                json!({ "set": key, "bytes": val.len(), "ttl_ms": set.ttl_ms }),
                json!({ "reply": "OK" }),
                None,
            ));
        }

        if let Some(hset) = &e.hset {
            let key = resolve_key(&hset.key, false)?;
            let field = resolve_key(&hset.field, false)?;
            let val = resolve_val(&hset.value)?;
            let created = endpoint.hset(&key, &field, &val)?;
            return Ok((
                json!({ "hset": key, "field": field, "bytes": val.len() }),
                json!({ "created": created }),
                None,
            ));
        }

        bail!("redis_write step requires one of delete, delete_pattern, set, or hset")
    })();

    match res {
        Err(err) => (
            StepOutcome::Error(format!("redis: {err:#}")),
            Value::Null,
            Value::Null,
            Value::Null,
        ),
        Ok((sent, received, deleted)) => match (e.deleted, deleted) {
            (Some(expected), Some(actual)) if expected != actual => (
                StepOutcome::Mismatch(format!(
                    "expected to delete {expected} keys, deleted {actual}"
                )),
                sent,
                received.clone(),
                received,
            ),
            (_, Some(actual)) => (
                StepOutcome::Match(format!("deleted {actual} keys")),
                sent,
                received.clone(),
                received,
            ),
            (_, None) => (
                StepOutcome::Match("written".to_string()),
                sent,
                received.clone(),
                received,
            ),
        },
    }
}

// -----------------------------------------------------------------------------
// Log, Sleep, WaitUntil
// -----------------------------------------------------------------------------

pub(super) fn step_log(ctx: &mut ExecCtx<'_>, l: &LogStep) -> (StepOutcome, Value, Value, Value) {
    let Some(log_path) = ctx
        .target
        .services
        .get(&l.service)
        .and_then(|s| s.log_file.as_ref())
    else {
        return (
            StepOutcome::Error(format!("service '{}' has no resolved log_file", l.service)),
            Value::Null,
            Value::Null,
            Value::Null,
        );
    };

    let (raw_needle, want_present) = match (&l.contains, &l.not_contains) {
        (Some(t), None) => (t.as_str(), true),
        (None, Some(t)) => (t.as_str(), false),
        _ => {
            return (
                StepOutcome::Error(
                    "log step requires exactly one of contains or not_contains".into(),
                ),
                Value::Null,
                Value::Null,
                Value::Null,
            );
        }
    };

    let needle = match interpolate(raw_needle, &ctx.vars) {
        Ok(n) => n,
        Err(e) => {
            return (
                StepOutcome::Error(format!("{e:#}")),
                Value::Null,
                Value::Null,
                Value::Null,
            );
        }
    };
    if needle.is_empty() {
        return (
            StepOutcome::Error("log needle is empty after variable interpolation".into()),
            Value::Null,
            Value::Null,
            Value::Null,
        );
    }

    let sent = json!({
        "service": l.service,
        "file": log_path,
        if want_present { "contains" } else { "not_contains" }: needle,
    });

    let raw_bytes = match std::fs::read(log_path) {
        Ok(b) => b,
        Err(e) => {
            return (
                StepOutcome::Error(format!("failed to read log {}: {e}", log_path.display())),
                sent,
                Value::Null,
                Value::Null,
            );
        }
    };

    let text = String::from_utf8_lossy(&raw_bytes);
    let matching: Vec<&str> = text.lines().filter(|line| line.contains(&needle)).collect();
    let sample: Vec<String> = matching
        .iter()
        .take(5)
        .map(|line| sanitize_log_line(line))
        .collect();
    let received = json!({
        "bytes": raw_bytes.len(),
        "lines": text.lines().count(),
        "matching_lines": matching.len(),
        "sample": sample,
    });
    let first_sample = sample.first().cloned().unwrap_or_default();

    let outcome = match (want_present, matching.is_empty()) {
        (true, false) => StepOutcome::Match(format!(
            "log of '{}' contains {needle:?} ({} lines)",
            l.service,
            matching.len()
        )),
        (true, true) => StepOutcome::Mismatch(format!(
            "log of '{}' does not contain {needle:?}",
            l.service
        )),
        (false, true) => StepOutcome::Match(format!(
            "log of '{}' does not contain {needle:?}",
            l.service
        )),
        (false, false) => StepOutcome::Mismatch(format!(
            "log of '{}' contains {needle:?} in {} lines; first: {first_sample}",
            l.service,
            matching.len()
        )),
    };
    (outcome, sent, received.clone(), received)
}

fn sanitize_log_line(line: &str) -> String {
    let cleaned = match serde_json::from_str::<Value>(line) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => redact_value(&v).to_string(),
        _ => line.to_string(),
    };
    marked(&cleaned, 400)
}

pub(super) fn step_sleep(s: &SleepStep) -> (StepOutcome, Value, Value, Value) {
    let t = Instant::now();
    sleep(Duration::from_secs(s.seconds));
    let elapsed_ms = t.elapsed().as_millis();
    let received = json!({ "slept_ms": elapsed_ms });
    (
        StepOutcome::Match(format!("slept {}s", s.seconds)),
        json!({ "seconds": s.seconds }),
        received.clone(),
        received,
    )
}

pub(super) fn step_wait_until(
    ctx: &mut ExecCtx<'_>,
    w: &WaitUntilStep,
) -> (StepOutcome, Value, Value, Value) {
    let start = Instant::now();
    let timeout = Duration::from_secs(w.timeout_s);
    let interval = Duration::from_secs(w.interval_s);
    let mut attempts = 0u32;

    loop {
        attempts += 1;
        let (outcome, sent, received, raw_output) = match w.step.as_ref() {
            Step::Http(h) => step_http(ctx, h),
            Step::Sql(s) => step_sql(ctx, s),
            Step::Log(l) => step_log(ctx, l),
            Step::Redis(r) => step_redis(ctx, r),
            Step::Dynamodb(d) => step_dynamodb(ctx, d),
            Step::Sqs(s) => step_sqs(ctx, s),
            Step::Chaos(c) if c.action == ChaosAction::Inspect => step_chaos(ctx, c),
            other => {
                return (
                    StepOutcome::Error(format!(
                        "wait_until cannot wrap step of type '{}'",
                        step_kind(other)
                    )),
                    Value::Null,
                    Value::Null,
                    Value::Null,
                );
            }
        };

        let elapsed = start.elapsed();
        let wrapped_sent = json!({
            "step": w.step.name(),
            "timeout_s": w.timeout_s,
            "interval_s": w.interval_s,
            "attempts": attempts,
            "elapsed_s": elapsed.as_secs(),
            "last_sent": sent,
        });

        match outcome {
            StepOutcome::Match(d) => {
                return (
                    StepOutcome::Match(format!("{d} (attempt {attempts}, {}s)", elapsed.as_secs())),
                    wrapped_sent,
                    received,
                    raw_output,
                );
            }
            other if elapsed >= timeout => {
                let final_outcome = match other {
                    StepOutcome::Mismatch(d) => StepOutcome::Mismatch(format!(
                        "{d} (timeout {}s exhausted after {attempts} attempts)",
                        w.timeout_s
                    )),
                    StepOutcome::Error(d) => StepOutcome::Error(format!(
                        "{d} (timeout {}s exhausted after {attempts} attempts)",
                        w.timeout_s
                    )),
                    StepOutcome::ServerError(d) => StepOutcome::ServerError(format!(
                        "{d} (timeout {}s exhausted after {attempts} attempts)",
                        w.timeout_s
                    )),
                    StepOutcome::SpecError(d) => StepOutcome::SpecError(format!(
                        "{d} (timeout {}s exhausted after {attempts} attempts)",
                        w.timeout_s
                    )),
                    StepOutcome::Match(_) => unreachable!(),
                };
                return (final_outcome, wrapped_sent, received, raw_output);
            }
            _ => sleep(interval.min(timeout - elapsed)),
        }
    }
}

// -----------------------------------------------------------------------------
// Native AWS steps (`dynamodb` and `sqs`)
// -----------------------------------------------------------------------------

pub(super) fn step_dynamodb(
    ctx: &mut ExecCtx<'_>,
    d: &DynamodbStep,
) -> (StepOutcome, Value, Value, Value) {
    let err = |msg: String, sent: Value| (StepOutcome::Error(msg), sent, Value::Null, Value::Null);
    let Some(aws_cfg) = &ctx.target.aws else {
        return err(
            "dynamodb step requires 'aws' configuration in anabasis.yaml".into(),
            Value::Null,
        );
    };

    let table = match interpolate_runtime(&d.table, &ctx.vars, &ctx.target.runtime_templates) {
        Ok(t) => t,
        Err(ex) => return err(format!("dynamodb table: {ex:#}"), Value::Null),
    };
    let payload =
        match interpolate_runtime_json(&d.payload, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(p) => p,
            Err(ex) => return err(format!("dynamodb payload: {ex:#}"), Value::Null),
        };
    let conds =
        match interpolate_conditions_runtime(&d.expect, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(c) => c,
            Err(ex) => return err(format!("dynamodb expect: {ex:#}"), Value::Null),
        };

    let (sent, resp) = match aws::call_dynamodb(
        &ctx.agent,
        aws_cfg,
        &ctx.config.env_guard,
        d.action,
        &table,
        d.no_prefix,
        d.consistent_read,
        d.unmarshal,
        &payload,
    ) {
        Ok(pair) => pair,
        Err(ex) => {
            return err(
                format!("{ex:#}"),
                json!({ "action": d.action, "table": table }),
            );
        }
    };

    match check_with(&resp, &conds, false) {
        Err(ex) => (
            StepOutcome::Error(format!("{ex:#}")),
            sent,
            resp.clone(),
            resp,
        ),
        Ok(Some(mismatch)) => (StepOutcome::Mismatch(mismatch), sent, resp.clone(), resp),
        Ok(None) => match extract_saves(&resp, &d.save, &mut ctx.vars) {
            Ok(extracted) => {
                for secret in extracted.secrets {
                    ctx.record_secret(secret);
                }
                let detail = describe_ok(None, &conds, false);
                let detail = if detail.is_empty() {
                    format!("{} ok", aws::dynamodb_target(d.action))
                } else {
                    detail
                };
                (StepOutcome::Match(detail), sent, resp.clone(), resp)
            }
            Err(ex) => (
                StepOutcome::Mismatch(format!("{ex:#}")),
                sent,
                resp.clone(),
                resp,
            ),
        },
    }
}

pub(super) fn step_sqs(ctx: &mut ExecCtx<'_>, s: &SqsStep) -> (StepOutcome, Value, Value, Value) {
    let err = |msg: String, sent: Value| (StepOutcome::Error(msg), sent, Value::Null, Value::Null);
    let Some(aws_cfg) = &ctx.target.aws else {
        return err(
            "sqs step requires 'aws' configuration in anabasis.yaml".into(),
            Value::Null,
        );
    };

    let queue = match s
        .queue
        .as_deref()
        .map(|q| interpolate_runtime(q, &ctx.vars, &ctx.target.runtime_templates))
        .transpose()
    {
        Ok(q) => q,
        Err(ex) => return err(format!("sqs queue: {ex:#}"), Value::Null),
    };
    let queue_url = match s
        .queue_url
        .as_deref()
        .map(|u| interpolate_runtime(u, &ctx.vars, &ctx.target.runtime_templates))
        .transpose()
    {
        Ok(u) => u,
        Err(ex) => return err(format!("sqs queue_url: {ex:#}"), Value::Null),
    };
    let payload =
        match interpolate_runtime_json(&s.payload, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(p) => p,
            Err(ex) => return err(format!("sqs payload: {ex:#}"), Value::Null),
        };
    let conds =
        match interpolate_conditions_runtime(&s.expect, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(c) => c,
            Err(ex) => return err(format!("sqs expect: {ex:#}"), Value::Null),
        };

    let (sent, resp) = match aws::call_sqs(
        &ctx.agent,
        aws_cfg,
        &ctx.config.env_guard,
        s.action,
        queue.as_deref(),
        queue_url.as_deref(),
        &payload,
    ) {
        Ok(pair) => pair,
        Err(ex) => {
            return err(
                format!("{ex:#}"),
                json!({ "action": s.action, "queue": queue, "queue_url": queue_url }),
            );
        }
    };

    match check_with(&resp, &conds, false) {
        Err(ex) => (
            StepOutcome::Error(format!("{ex:#}")),
            sent,
            resp.clone(),
            resp,
        ),
        Ok(Some(mismatch)) => (StepOutcome::Mismatch(mismatch), sent, resp.clone(), resp),
        Ok(None) => match extract_saves(&resp, &s.save, &mut ctx.vars) {
            Ok(extracted) => {
                for secret in extracted.secrets {
                    ctx.record_secret(secret);
                }
                let detail = describe_ok(None, &conds, false);
                let detail = if detail.is_empty() {
                    format!("{} ok", aws::sqs_target(s.action))
                } else {
                    detail
                };
                (StepOutcome::Match(detail), sent, resp.clone(), resp)
            }
            Err(ex) => (
                StepOutcome::Mismatch(format!("{ex:#}")),
                sent,
                resp.clone(),
                resp,
            ),
        },
    }
}
