use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::aws;
use crate::config::ProjectConfig;
use crate::formal::{self, FormalReport, FormalStatus, ProjectionContext};
use crate::json_match::interpolate;
use crate::lifecycle::run_command_with_timeout;
use crate::redact::{self, MAX_SHOWN, marked};
use crate::spec::{FormalProbe, HttpRequest, ObserveSpec, SqsAction, default_exec_inherit_env};

use super::data::query_sql_json;
use super::exec::build_isolated_exec_command;
use super::http::{prepare_http_request, send_http};
use super::level1::resolve_under;
use super::pace::paced;
use super::template::{interpolate_runtime, interpolate_runtime_json};
use super::{CapturedObservation, ExecCtx, RunTarget};

pub(super) fn formal_status_label(status: FormalStatus) -> &'static str {
    match status {
        FormalStatus::Conforms => "conforms",
        FormalStatus::Mismatch => "mismatch",
        FormalStatus::Invariant => "invariant",
        FormalStatus::Limit => "limit",
        FormalStatus::TraceError => "trace-error",
        FormalStatus::Assumption => "assumption",
        FormalStatus::Error => "error",
    }
}

fn build_formal_search_roots(target: &RunTarget) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut push_unique = |p: &Path| {
        if !p.as_os_str().is_empty() && !roots.iter().any(|existing| existing == p) {
            roots.push(p.to_path_buf());
        }
    };
    push_unique(&target.root_dir);
    push_unique(&target.config_dir);
    if let Some(spec_dir) = &target.spec_dir {
        push_unique(spec_dir);
    }
    roots
}

pub(super) fn evaluate_formal_observations(
    formal_spec: &crate::spec::FormalSpec,
    config: &ProjectConfig,
    target: &RunTarget,
    observations: &[CapturedObservation],
) -> FormalReport {
    let mut projected = Vec::with_capacity(observations.len());
    for cap in observations {
        let step_output = if cap.step_index == 0 && cap.step_output.is_null() {
            None
        } else {
            Some(&cap.step_output)
        };
        let ctx = ProjectionContext {
            step_output,
            probe_outputs: &cap.probe_outputs,
            vars: &cap.vars,
            step_index: (cap.step_index > 0).then_some(cap.step_index),
            step_name: Some(cap.step_name.as_str()),
        };
        match formal::project_observation(&cap.observe, &ctx) {
            Ok(mut obs) => {
                obs.read_answers(&cap.observe.burst, &cap.statuses);
                obs.actors.clone_from(&cap.actors);
                projected.push(obs);
            }
            Err(e) => {
                let status = FormalStatus::TraceError;
                return FormalReport {
                    spec_path: formal_spec.spec.clone(),
                    cfg_path: formal_spec.cfg.clone(),
                    mode: formal_spec.mode,
                    status,
                    verdict_effect: formal::verdict_effect_for(formal_spec.mode, status),
                    message: format!(
                        "observation projection failed at step '{}' (#{}): {e:#}",
                        cap.step_name, cap.step_index
                    ),
                    observations: observations.len(),
                    matched: projected.len(),
                    candidates: 0,
                    declared_actions: Vec::new(),
                    covered_actions: Vec::new(),
                    inferred_actions: Vec::new(),
                    simulated_actions: Vec::new(),
                    behavior: Vec::new(),
                    diagnostics: None,
                    trace_jsonl: projected
                        .iter()
                        .filter_map(|p| p.to_jsonl_line().ok())
                        .collect(),
                };
            }
        }
    }

    let search_roots = build_formal_search_roots(target);
    match formal::check_formal_trace(formal_spec, &config.formal, &search_roots, &projected) {
        Ok(report) => report,
        Err(load_err) => {
            FormalReport::from_load_error(&formal_spec.spec, formal_spec.mode, &load_err)
        }
    }
}

// -----------------------------------------------------------------------------
// Formal observation probe capture (bridge for Slice 4 `formal.rs`)
// -----------------------------------------------------------------------------

pub(super) fn capture_observation(
    ctx: &mut ExecCtx<'_>,
    step_index: usize,
    step_name: &str,
    observe: &ObserveSpec,
    step_output: Value,
    statuses: Vec<u16>,
    probes: &BTreeMap<String, FormalProbe>,
) -> Result<CapturedObservation> {
    let mut probe_outputs = BTreeMap::new();
    for probe_name in &observe.probes {
        let probe = probes
            .get(probe_name)
            .ok_or_else(|| anyhow::anyhow!("unknown formal probe '{probe_name}'"))?;
        let val =
            execute_probe(ctx, probe).with_context(|| format!("formal probe '{probe_name}'"))?;
        probe_outputs.insert(probe_name.clone(), val);
    }
    Ok(CapturedObservation {
        step_index,
        step_name: step_name.to_string(),
        observe: observe.clone(),
        step_output,
        statuses,
        probe_outputs,
        vars: ctx.vars.clone(),
        actors: Vec::new(),
    })
}

fn execute_probe(ctx: &mut ExecCtx<'_>, probe: &FormalProbe) -> Result<Value> {
    match probe {
        FormalProbe::Sql { query } => {
            let interpolated = interpolate(query, &ctx.vars)?;
            query_sql_json(ctx.target.database_url.as_deref(), &interpolated)
        }
        FormalProbe::Http {
            service,
            method,
            path,
            persona,
            headers,
        } => {
            let req = HttpRequest {
                service: Some(service.clone()),
                provider: None,
                method: *method,
                path: path.clone(),
                persona: persona.clone(),
                headers: headers.clone(),
                body: None,
                body_text: None,
                multipart: None,
                basic: None,
            };
            let prepared =
                prepare_http_request(ctx, &req).map_err(|(e, _)| anyhow::anyhow!("{e}"))?;
            ctx.target.request_sent();
            let resp = paced(
                ctx.config.http_rate_limit.as_ref(),
                &[prepared.target()],
                || send_http(&ctx.agent, &prepared),
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !(200..300).contains(&resp.status) {
                bail!("http probe returned non-2xx status {}", resp.status);
            }
            Ok(resp.body)
        }
        FormalProbe::Redis { key, keys, queue } => {
            let endpoint = ctx
                .target
                .redis
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("redis probe requires redis configuration"))?;
            if let Some(k) = key {
                let interpolated = interpolate(k, &ctx.vars)?;
                endpoint.read_key(&interpolated)
            } else if let Some(p) = keys {
                let interpolated = interpolate(p, &ctx.vars)?;
                endpoint.read_keys(&interpolated)
            } else if let Some(q) = queue {
                let interpolated = interpolate(q, &ctx.vars)?;
                endpoint.read_queue(&interpolated, &[])
            } else {
                bail!("redis probe must specify key, keys, or queue")
            }
        }
        FormalProbe::Exec {
            command,
            args,
            cwd,
            timeout_s,
        } => {
            let rendered_cmd =
                interpolate_runtime(command, &ctx.vars, &ctx.target.runtime_templates)?;
            let mut rendered_args = Vec::with_capacity(args.len());
            for raw in args {
                rendered_args.push(interpolate_runtime(
                    raw,
                    &ctx.vars,
                    &ctx.target.runtime_templates,
                )?);
            }
            let effective_cwd = match cwd {
                Some(raw) => resolve_under(
                    &ctx.target.root_dir,
                    &interpolate_runtime(raw, &ctx.vars, &ctx.target.runtime_templates)?,
                ),
                None => ctx.target.root_dir.clone(),
            };
            let inherit = default_exec_inherit_env();
            let cmd = build_isolated_exec_command(
                &rendered_cmd,
                &rendered_args,
                &effective_cwd,
                &inherit,
                &BTreeMap::new(),
                &ctx.config.env_guard,
            );
            let output = run_command_with_timeout(cmd, Some(Duration::from_secs(*timeout_s)))
                .context("exec formal probe failed")?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "exec probe exited with {}: {}",
                    output.status,
                    redact::text(&marked(stderr.trim(), MAX_SHOWN), &[])
                );
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            serde_json::from_str::<Value>(stdout.trim())
                .context("exec formal probe stdout must be valid JSON")
        }
        FormalProbe::Dynamodb {
            action,
            table,
            no_prefix,
            consistent_read,
            unmarshal,
            payload,
        } => {
            let aws_cfg = ctx
                .target
                .aws
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("dynamodb probe requires aws configuration"))?;
            let resolved_table =
                interpolate_runtime(table, &ctx.vars, &ctx.target.runtime_templates)?;
            let resolved_payload =
                interpolate_runtime_json(payload, &ctx.vars, &ctx.target.runtime_templates)?;
            let (_, resp) = aws::call_dynamodb(
                &ctx.agent,
                aws_cfg,
                &ctx.config.env_guard,
                aws::dynamodb_read_to_action(*action),
                &resolved_table,
                *no_prefix,
                *consistent_read,
                *unmarshal,
                &resolved_payload,
            )?;
            Ok(resp)
        }
        FormalProbe::Sqs {
            queue,
            queue_url,
            payload,
        } => {
            let aws_cfg = ctx
                .target
                .aws
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("sqs probe requires aws configuration"))?;
            let resolved_queue = queue
                .as_deref()
                .map(|q| interpolate_runtime(q, &ctx.vars, &ctx.target.runtime_templates))
                .transpose()?;
            let resolved_url = queue_url
                .as_deref()
                .map(|u| interpolate_runtime(u, &ctx.vars, &ctx.target.runtime_templates))
                .transpose()?;
            let resolved_payload =
                interpolate_runtime_json(payload, &ctx.vars, &ctx.target.runtime_templates)?;
            let (_, resp) = aws::call_sqs(
                &ctx.agent,
                aws_cfg,
                &ctx.config.env_guard,
                SqsAction::GetQueueAttributes,
                resolved_queue.as_deref(),
                resolved_url.as_deref(),
                &resolved_payload,
            )?;
            Ok(resp)
        }
    }
}
