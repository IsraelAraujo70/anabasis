//! Declarative E2E step executor, persona authenticator, formal probe capturer,
//! and Level 1 plug-and-play lifecycle runner.
//!
//! Every piece of evidence (`steps.jsonl`), summary text, and proof detail
//! passes exclusively through [`crate::redact::EvidenceWriter`] and
//! [`crate::redact::text`] so no JWT, credential header, Redis read, TOTP/HMAC
//! output, or secret-named variable can ever leak.

mod chaos_clock;
mod data;
mod encoding;
mod exec;
mod formal_capture;
mod http;
mod level1;
mod liveness;
mod look;
mod pace;
mod send;
mod template;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::aws::ResolvedAwsConfig;
use crate::cause::{Cause, PhaseTimings, millis};
use crate::chaos::ChaosProviderHandle;
use crate::config::ProjectConfig;
use crate::env_guard;
use crate::flow::look::Told;
use crate::formal::{self, FormalReport, FormalStatus, VerdictEffect};
use crate::interleave::{BurstReport, InterleaveSummary, PgProxy, StepBurst};
use crate::json_match::{describe_with, interpolate};
use crate::provider::{self, ProviderRecord};
use crate::redact::{self, EvidenceWriter, redact_value};
use crate::redis::RedisEndpoint;
use crate::replay::step_kind;
use crate::spec::{
    Actor, Condition, FormalMode, HttpMethod, ObserveSpec, ReproductionSpec, Role, StatusExpect,
    Step, status_list,
};

pub use encoding::{
    base64_decode, base64_encode, compute_hmac, compute_totp, parse_sri, sri_digest, totp_instant,
};
pub(crate) use level1::{
    build_shell_command, early_inconclusive_stage, infer_required_services, run_level1_full,
    run_shell_command, wait_for_healthcheck,
};
pub use level1::{resolve_redis_endpoint, run_level1, run_level1_with_spec_dir};

use chaos_clock::{step_chaos, step_clock};
use data::{
    execute_sql_fixture, step_dynamodb, step_log, step_redis, step_redis_write, step_sleep,
    step_sql, step_sql_write, step_sqs, step_wait_until,
};
use encoding::step_compute;
use exec::step_exec;
pub(crate) use formal_capture::some_was_read;
use formal_capture::{capture_observation, evaluate_formal_observations};
use http::{step_http, step_http_concurrent};
use look::step_look;
use pace::Pacing;
use send::{step_provider, step_send};

/// Maximum HTTP response payload accepted (20 MiB).
pub const MAX_RESPONSE_BYTES: u64 = 20 << 20;

/// Maximum multipart file size read from disk (10 MiB).
pub const MAX_MULTIPART_FILE_BYTES: u64 = 10 << 20;

/// Notice appended to the run summary whenever `requires.forge_origin_ip: true`.
pub const FORGED_IP_NOTICE: &str = "Origin IP forged by reproduction (x-forwarded-for/x-real-ip with documentation or loopback IP).";

/// Final verdict of a single reproduction run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Pass,
    Fail,
    Inconclusive,
}

impl Outcome {
    /// Maps a run outcome to the v2 CLI exit code contract (Section 6.3).
    pub fn exit_code(self) -> u8 {
        match self {
            Outcome::Pass => crate::cli::EXIT_OK,
            Outcome::Fail => crate::cli::EXIT_FAIL,
            Outcome::Inconclusive => crate::cli::EXIT_INCONCLUSIVE,
        }
    }
}

/// Raw snapshot captured at `formal.initial` (`step_index == 0`) or after a
/// matching step declaring `observe:`. Consumed by `formal.rs` (Slice 4) to
/// project concrete observations into `everystate::conform`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedObservation {
    /// `0` for `formal.initial`, `1..=N` for concrete steps.
    pub step_index: usize,
    pub step_name: String,
    pub observe: ObserveSpec,
    /// Output JSON of the step that triggered this observation (`Value::Null` for `initial`).
    pub step_output: Value,
    /// Status of each HTTP response of the step, in the order of its requests.
    #[serde(default)]
    pub statuses: Vec<u16>,
    /// Who acts in the step (see [`crate::formal::ProjectedObservation::actors`]).
    #[serde(default)]
    pub actors: Vec<Actor>,
    /// Raw results of every probe listed in `observe.probes`.
    pub probe_outputs: BTreeMap<String, Value>,
    /// Saved variables available at the moment of observation.
    pub vars: BTreeMap<String, String>,
}

/// Compact formal conformance summary included in `anabasis run` JSON output.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FormalSummary {
    pub status: FormalStatus,
    pub mode: FormalMode,
    pub matched: usize,
    pub observations: usize,
    pub covered_actions: usize,
    /// Actions the checker only inferred, never observed. Not part of `covered_actions`.
    #[serde(default)]
    pub inferred_actions: usize,
    /// Actions only the test did, in place of something outside the service. Not part of
    /// `covered_actions`.
    #[serde(default)]
    pub simulated_actions: usize,
    pub total_actions: usize,
    pub report_path: PathBuf,
}

/// Complete redacted output of one reproduction run.
#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub spec_id: String,
    pub outcome: Outcome,
    pub summary: String,
    pub evidence_dir: PathBuf,
    pub steps_dir: PathBuf,
    pub steps_file: PathBuf,
    pub duration_ms: u128,
    /// Why the run did not pass (`None` for `Pass`). Never changes the exit code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    /// Wall-clock time per phase (teardown, database, startup, steps, probes, formal).
    #[serde(default)]
    pub phases: PhaseTimings,
    /// Non-fatal note, e.g. a transient error that was retried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    /// The run used an environment kept from a previous spec (`lifecycle.reuse_environment`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reused_environment: bool,
    /// Proof steps that matched: step name -> redacted detail.
    pub proofs: BTreeMap<String, String>,
    pub forged_ip: bool,
    /// Formal conformance summary when `spec.formal` ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal: Option<FormalSummary>,
    /// Path to generated `replay.html` inside `evidence_dir` (omitted if generation failed or skipped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<PathBuf>,
    /// The order the requests of `interleave` steps went in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interleave: Option<InterleaveSummary>,
    /// Full redacted formal conformance report (internal; written to `formal.json`).
    #[serde(skip_serializing)]
    pub formal_report: Option<FormalReport>,
    /// Captured formal observations for downstream `formal.rs` checking.
    #[serde(skip_serializing)]
    pub observations: Vec<CapturedObservation>,
    /// Collected runtime secrets (internal; never serialized).
    #[serde(skip_serializing)]
    pub secrets: Vec<String>,
}

impl RunResult {
    /// The result of a run whose environment did not come up, so no step ran.
    pub(crate) fn not_started(
        spec: &ReproductionSpec,
        summary: String,
        evidence_dir: &Path,
        steps_file: PathBuf,
    ) -> Self {
        Self {
            spec_id: spec.id.clone(),
            outcome: Outcome::Inconclusive,
            summary,
            evidence_dir: evidence_dir.to_path_buf(),
            steps_dir: evidence_dir.to_path_buf(),
            steps_file,
            duration_ms: 0,
            cause: Some(Cause::Environment),
            phases: PhaseTimings::default(),
            warning: None,
            reused_environment: false,
            proofs: BTreeMap::new(),
            forged_ip: spec.requires.forge_origin_ip,
            formal: None,
            replay: None,
            interleave: None,
            formal_report: None,
            observations: Vec::new(),
            secrets: Vec::new(),
        }
        .redacted()
    }

    fn finalize_redacted(mut self, secrets: &[String]) -> Self {
        self.summary = redact::text(&self.summary, secrets);
        self.warning = self.warning.map(|w| redact::text(&w, secrets));
        let proofs = std::mem::take(&mut self.proofs).into_iter();
        self.proofs = proofs
            .map(|(name, detail)| (redact::text(&name, secrets), redact::text(&detail, secrets)))
            .collect();
        if let Some(interleave) = &mut self.interleave {
            interleave.redact(secrets);
        }
        self
    }

    /// Redacts summary and proofs when a run terminates before executing steps.
    pub fn redacted(self) -> Self {
        self.finalize_redacted(&[])
    }
}

/// Resolved target endpoint and metadata for one service.
#[derive(Debug, Clone)]
pub struct ResolvedService {
    pub name: String,
    pub base_url: String,
    pub log_file: Option<PathBuf>,
    pub pid_file: Option<PathBuf>,
    pub pid: Option<u32>,
}

impl ResolvedService {
    /// Its process: the one started here, or the one in its `pid_file`.
    pub(super) fn known_pid(&self) -> Option<u32> {
        let written = || {
            std::fs::read_to_string(self.pid_file.as_ref()?)
                .ok()?
                .trim()
                .parse()
                .ok()
        };
        self.pid.or_else(written)
    }
}

/// Resolved runtime environment passed into [`execute`].
///
/// Both Level 1 ([`run_level1`]) and Level 2 (`lifecycle.rs`, Slice 3) build
/// a `RunTarget` and hand it to [`execute`].
#[derive(Debug, Clone)]
pub struct RunTarget {
    /// Worktree or project root directory for relative files (`credentials_file`, `multipart.file`).
    pub root_dir: PathBuf,
    /// Fallback configuration directory for relative files.
    pub config_dir: PathBuf,
    /// Directory containing the reproduction YAML file (added to formal search roots).
    pub spec_dir: Option<PathBuf>,
    /// Active services mapped by declared service name.
    pub services: BTreeMap<String, ResolvedService>,
    /// Optional Postgres connection URL / libpq DSN.
    pub database_url: Option<String>,
    /// Optional loopback Redis endpoint.
    pub redis: Option<RedisEndpoint>,
    /// Optional resolved AWS/LocalStack configuration (`dynamodb` / `sqs`).
    pub aws: Option<ResolvedAwsConfig>,
    /// Per-run template tokens (`slot`, `run_id`, `random_uuid`, `containers.<name>.port`,
    /// `containers.<name>.url`, etc.) available to `exec`, `dynamodb`, and `sqs` steps.
    pub runtime_templates: BTreeMap<String, String>,
    /// Running fake providers for this execution.
    pub providers: Vec<ProviderRecord>,
    /// Active built-in chaos providers keyed by declared provider name.
    pub chaos_providers: BTreeMap<String, ChaosProviderHandle>,
    /// Flags and extra env applied to target services (recorded in Step 0).
    pub applied_flags: BTreeMap<String, String>,
    pub applied_env: BTreeMap<String, String>,
    /// Optional git commit SHA (Level 2).
    pub sha: Option<String>,
    /// Slot index (`0` for Level 1).
    pub slot: u8,
    /// Enforce `git ls-files --error-unmatch` on `multipart.file` (true when inside a git repo).
    pub require_git_tracked_files: bool,
    /// When `true`, skip formal probe execution (`--no-formal`).
    pub skip_formal: bool,
    /// What stands for the providers of a flow file, by name.
    pub stand_ins: BTreeMap<String, crate::stand_in::Handle>,
    /// The proxy between the services and the database, when a step has `interleave`.
    pub pg_proxy: Option<Arc<PgProxy>>,
}

impl RunTarget {
    /// Why a chaos fault that the spec asks for did not happen in full.
    fn chaos_not_done(&self) -> Option<String> {
        self.chaos_providers.iter().find_map(|(name, chaos)| {
            let why = chaos.callback_error()?;
            Some(format!("chaos '{name}' did not send its callback: {why}"))
        })
    }

    /// What the spec asks of the environment of its services.
    fn requested_env(&self) -> impl Iterator<Item = (&String, &String)> {
        self.applied_flags.iter().chain(&self.applied_env)
    }

    /// Tells the proxy of the database, if there is one, that the run starts to use the services.
    pub(super) fn request_sent(&self) {
        if let Some(proxy) = &self.pg_proxy {
            proxy.request_sent();
        }
    }
}

/// Internal outcome of executing a single step before applying `step.role()`.
pub(super) enum StepOutcome {
    Match(String),
    Mismatch(String),
    /// Environment, transport, or SQL/Redis connectivity error -> always `Inconclusive`
    /// (cause: environment).
    Error(String),
    /// The spec itself is invalid or stale (undefined variable, SQL the database rejected,
    /// invalid condition) -> always `Inconclusive` (cause: spec).
    SpecError(String),
    /// The service under test answered with a 5xx where the step needed it to work (a setup
    /// request, a persona login) -> always `Inconclusive` (cause: product).
    ServerError(String),
}

/// `(outcome, summary, cause)`; `cause` is `None` exactly when `outcome` is `Pass`.
type StepsVerdict = (Outcome, String, Option<Cause>);

#[derive(Serialize)]
pub(super) struct EvidenceLine<'a> {
    pub(super) step: usize,
    #[serde(rename = "type")]
    pub(super) kind: &'a str,
    pub(super) name: &'a str,
    pub(super) role: Role,
    pub(super) sent: Value,
    pub(super) received: Value,
    pub(super) duration_ms: u128,
    pub(super) verdict: &'a str,
    pub(super) detail: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) interleave: Option<&'a BurstReport>,
}

pub(super) struct ExecCtx<'a> {
    pub(super) config: &'a ProjectConfig,
    pub(super) target: &'a RunTarget,
    pacing: &'a Pacing<'a>,
    pub(super) vars: BTreeMap<String, String>,
    pub(super) persona_headers: BTreeMap<String, Vec<(String, String)>>,
    pub(super) agent: ureq::Agent,
    pub(super) secrets: Vec<String>,
    pub(super) clock_fixed_ms: Option<i64>,
    pub(super) clock_offset_s: i64,
    /// Set by `prepare_http_request` when a persona login reached the service and failed.
    pub(super) persona_failure: Option<template::LoginKind>,
    pub(super) bursts: Vec<StepBurst>,
    /// What each call of the last step that sent some was told.
    pub(super) calls: Vec<Told>,
    /// Of those that were told nothing, how many went on to ask a provider, at least.
    pub(super) asked: usize,
    /// What each look of a flow file saw, when it was not the same as the one before.
    pub(super) pictures: Vec<crate::flow::look::Picture>,
    /// Some call was accepted while its run went on, and may still ask a provider.
    pub(super) runs_on: bool,
    /// Calls that a stand-in keeps in the middle.
    pub(super) pending: Vec<send::Pending>,
    /// The number of the step that runs.
    pub(super) step: usize,
}

impl<'a> ExecCtx<'a> {
    fn new(config: &'a ProjectConfig, target: &'a RunTarget, pacing: &'a Pacing<'a>) -> Self {
        Self {
            config,
            target,
            pacing,
            vars: BTreeMap::new(),
            persona_headers: BTreeMap::new(),
            agent: build_http_agent(),
            secrets: Vec::new(),
            clock_fixed_ms: None,
            clock_offset_s: 0,
            persona_failure: None,
            bursts: Vec::new(),
            calls: Vec::new(),
            asked: 0,
            pictures: Vec::new(),
            runs_on: false,
            pending: Vec::new(),
            step: 0,
        }
    }

    pub(super) fn record_secret(&mut self, secret: impl Into<String>) {
        let s = secret.into();
        if !s.is_empty() && !self.secrets.contains(&s) {
            self.secrets.push(s);
        }
    }
}

/// Builds the reproduction HTTP client. Redirects (`3xx`) are strictly disabled
/// so external `Location` headers can never be followed and raw `3xx` status
/// codes are faithfully observed.
pub(super) fn build_http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build()
}

pub(super) fn write_evidence(
    writer: &mut EvidenceWriter,
    line: &EvidenceLine<'_>,
    secrets: &[String],
) -> Result<()> {
    writer.write_line(serde_json::to_value(line)?, secrets)
}

fn append_forged_ip_notice(spec: &ReproductionSpec, summary: String) -> String {
    if spec.requires.forge_origin_ip {
        format!("{summary}\n{FORGED_IP_NOTICE}")
    } else {
        summary
    }
}

/// Executes a validated reproduction spec against an already-prepared [`RunTarget`],
/// writing redacted evidence to `<evidence_dir>/steps.jsonl`.
pub fn execute(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    target: &RunTarget,
    evidence_dir: &Path,
) -> Result<RunResult> {
    std::fs::create_dir_all(evidence_dir)
        .with_context(|| format!("failed to create evidence dir {}", evidence_dir.display()))?;
    let steps_file = evidence_dir.join("steps.jsonl");
    let mut writer = EvidenceWriter::create(&steps_file)?;
    let started = Instant::now();
    let mut proofs = BTreeMap::new();
    let mut observations = Vec::new();
    let mut secrets = Vec::new();
    let mut probes_ms = 0u64;
    let mut bursts = Vec::new();
    let mut unverified = None;
    // A call that `send` leaves on its way may be counted before or after the time went on.
    let sends = spec.steps.iter().any(|step| matches!(step, Step::Send(_)));
    let pacing = Pacing::new(config, target, !spec.requires.keep_rate_limit && !sends);

    let run_res = run_steps(
        spec,
        config,
        target,
        &pacing,
        &mut writer,
        &mut proofs,
        &mut observations,
        &mut secrets,
        &mut probes_ms,
        &mut bursts,
        &mut unverified,
    )
    .and_then(|(mut outcome, mut summary, mut cause)| {
        let mut formal_summary = None;
        let mut formal_report = None;
        let mut phases = PhaseTimings {
            steps_ms: millis(started.elapsed()).saturating_sub(probes_ms),
            probes_ms,
            http_rate_limit: pacing.waits(),
            ..PhaseTimings::default()
        };
        let formal_started = Instant::now();

        // The probes of the last step may make the service call a provider too. What they
        // read is then not the fault of the service, whatever the model says of it.
        if outcome == Outcome::Pass
            && let Some(why) = target.chaos_not_done()
        {
            outcome = Outcome::Inconclusive;
            cause = Some(Cause::Spec);
            summary = why;
        }

        if let Some(why) = pacing.unsure() {
            outcome = Outcome::Inconclusive;
            cause = Some(Cause::Environment);
            summary = why;
        }

        if !target.skip_formal
            && let Some(formal_spec) = &spec.formal
            && (outcome == Outcome::Pass || !observations.is_empty())
        {
            let report = evaluate_formal_observations(formal_spec, config, target, &observations);
            let formal_path = evidence_dir.join("formal.json");
            formal::write_formal_report(&formal_path, &report, &secrets)?;
            let redacted_report = report.redacted(&secrets);

            if outcome == Outcome::Pass {
                match redacted_report.verdict_effect() {
                    VerdictEffect::Pass | VerdictEffect::Advisory => {
                        if summary.is_empty() {
                            summary = format!("formal: {}", redacted_report.message);
                        }
                    }
                    VerdictEffect::Fail => {
                        outcome = Outcome::Fail;
                        cause = Some(Cause::Product);
                        summary = format!(
                            "formal {}: {}",
                            redacted_report.status.as_str(),
                            redacted_report.message
                        );
                    }
                    VerdictEffect::Inconclusive => {
                        outcome = Outcome::Inconclusive;
                        cause = Some(formal_inconclusive_cause(redacted_report.status));
                        summary = format!(
                            "formal {}: {}",
                            redacted_report.status.as_str(),
                            redacted_report.message
                        );
                    }
                }
            }

            formal_summary = Some(FormalSummary {
                status: redacted_report.status,
                mode: redacted_report.mode,
                matched: redacted_report.matched,
                observations: redacted_report.observations,
                covered_actions: redacted_report.covered_actions.len(),
                inferred_actions: redacted_report.inferred_actions.len(),
                simulated_actions: redacted_report.simulated_actions.len(),
                total_actions: redacted_report.declared_actions.len(),
                report_path: formal_path,
            });
            formal_report = Some(redacted_report);
            phases.formal_ms = millis(formal_started.elapsed());
        }

        let interleave = InterleaveSummary::of(bursts);
        if outcome == Outcome::Pass
            && let Some((step, why)) = interleave.as_ref().and_then(|i| i.uncontrolled())
        {
            outcome = Outcome::Inconclusive;
            cause = interleave.as_ref().and_then(|i| i.cause());
            summary = format!(
                "'{step}': the answers were as expected, but the order was not controlled: {why}"
            );
        }

        if outcome == Outcome::Fail
            && let Some(interleave) = &interleave
        {
            summary.push_str(&interleave.describe_orders(&summary));
        }
        // A pass of an order that was not followed says little: say so.
        let warning = interleave
            .as_ref()
            .filter(|_| outcome == Outcome::Pass)
            .and_then(|i| i.unfollowed(spec));
        let complaints = target.stand_ins.values().flat_map(|s| s.complaints());
        let warning = (warning.into_iter())
            .chain(unverified)
            .chain(complaints)
            .chain(pacing.cleared_nothing())
            .reduce(|a, b| format!("{a}; {b}"));

        Ok(RunResult {
            spec_id: spec.id.clone(),
            outcome,
            summary: append_forged_ip_notice(spec, summary),
            evidence_dir: evidence_dir.to_path_buf(),
            steps_dir: evidence_dir.to_path_buf(),
            steps_file,
            duration_ms: started.elapsed().as_millis(),
            cause,
            phases,
            warning,
            reused_environment: false,
            proofs,
            forged_ip: spec.requires.forge_origin_ip,
            formal: formal_summary,
            replay: None,
            interleave,
            formal_report,
            observations,
            secrets: secrets.clone(),
        })
    });

    // Always rewrite steps.jsonl atomically with every secret gathered during the run
    // (including error paths), preserving the original error if one occurred.
    target.stand_ins.values().for_each(|s| s.mask_log(&secrets));
    let result = writer.finish_with(run_res, &secrets)?;
    Ok(result.finalize_redacted(&secrets))
}

#[allow(clippy::too_many_arguments)]
fn run_steps(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    target: &RunTarget,
    pacing: &Pacing<'_>,
    writer: &mut EvidenceWriter,
    proofs: &mut BTreeMap<String, String>,
    observations: &mut Vec<CapturedObservation>,
    secrets: &mut Vec<String>,
    probes_ms: &mut u64,
    bursts: &mut Vec<StepBurst>,
    unverified: &mut Option<String>,
) -> Result<StepsVerdict> {
    // Step 0a: environment, fake providers, and dead-proxy verification.
    let t = Instant::now();
    let env_check = verify_environment(config, target);
    let (verdict, detail, received) = match env_check {
        Ok((d, r, warning)) => {
            *unverified = warning;
            ("match", d, r)
        }
        Err(e) => ("error", format!("{e:#}"), Value::Null),
    };
    let mask_env = |m: &BTreeMap<String, String>| -> BTreeMap<String, String> {
        m.iter()
            .map(|(k, v)| (k.clone(), env_guard::display_env_value(k, v)))
            .collect()
    };
    write_evidence(
        writer,
        &EvidenceLine {
            step: 0,
            kind: "environment",
            name: "services, env overrides, fake providers, and dead proxy",
            role: Role::Setup,
            sent: json!({
                "sha": target.sha,
                "slot": target.slot,
                "services": target.services.keys().collect::<Vec<_>>(),
                "flags": mask_env(&target.applied_flags),
                "env": mask_env(&target.applied_env),
                "providers": target.providers,
                "chaos_providers": target
                    .chaos_providers
                    .values()
                    .map(ChaosProviderHandle::record)
                    .collect::<Vec<_>>(),
            }),
            received,
            duration_ms: t.elapsed().as_millis(),
            verdict,
            detail: &detail,
            interleave: None,
        },
        &[],
    )?;
    if verdict != "match" {
        return Ok((
            Outcome::Inconclusive,
            format!("environment: {detail}"),
            Some(Cause::Environment),
        ));
    }

    let mut ctx = ExecCtx::new(config, target, pacing);

    // Step 0b: requires.redis seeds (SET [EX]).
    for seed in &spec.requires.redis {
        let t = Instant::now();
        let text = env_guard::redis_value_text(&seed.value);
        let res = match &target.redis {
            Some(ep) => ep.set_ex(&seed.key, &text, seed.ttl_s),
            None => Err(anyhow::anyhow!(
                "reproduction requires Redis seed '{}', but no redis config is set",
                seed.key
            )),
        };
        let detail = res
            .as_ref()
            .err()
            .map(|e| format!("{e:#}"))
            .unwrap_or_default();
        write_evidence(
            writer,
            &EvidenceLine {
                step: 0,
                kind: "redis_seed",
                name: &seed.key,
                role: Role::Setup,
                sent: json!({
                    "key": seed.key,
                    "ttl_s": seed.ttl_s,
                    "bytes": text.len(),
                    "value": redact_value(&seed.value),
                }),
                received: Value::Null,
                duration_ms: t.elapsed().as_millis(),
                verdict: if res.is_ok() { "match" } else { "error" },
                detail: &detail,
                interleave: None,
            },
            &ctx.secrets,
        )?;
        if res.is_err() {
            return Ok((
                Outcome::Inconclusive,
                format!("redis seed '{}': {detail}", seed.key),
                Some(if target.redis.is_none() {
                    Cause::Spec
                } else {
                    Cause::Environment
                }),
            ));
        }
    }

    // Step 0c: requires.fixtures SQL (each in its own transaction).
    for fixture in &spec.requires.fixtures {
        let t = Instant::now();
        let res = interpolate(&fixture.sql, &BTreeMap::new())
            .and_then(|sql| execute_sql_fixture(target.database_url.as_deref(), &sql));
        let fixture_cause = res.as_ref().err().map(Cause::of_error);
        let detail = res
            .as_ref()
            .err()
            .map(|e| format!("{e:#}"))
            .unwrap_or_default();
        write_evidence(
            writer,
            &EvidenceLine {
                step: 0,
                kind: "fixture",
                name: &fixture.name,
                role: Role::Setup,
                sent: json!({ "sql": fixture.sql }),
                received: Value::Null,
                duration_ms: t.elapsed().as_millis(),
                verdict: if res.is_ok() { "match" } else { "error" },
                detail: &detail,
                interleave: None,
            },
            &ctx.secrets,
        )?;
        if res.is_err() {
            return Ok((
                Outcome::Inconclusive,
                format!("fixture '{}': {detail}", fixture.name),
                fixture_cause.or(Some(Cause::Environment)),
            ));
        }
    }

    // Step 0d: formal.initial observation (if formal: is active and not skipped).
    if !target.skip_formal
        && let Some(formal) = &spec.formal
        && let Some(init_obs) = &formal.initial
    {
        let resolved_obs = init_obs.resolve_with_defaults(formal.observe_defaults.as_ref());
        let t = Instant::now();
        let cap = capture_observation(
            &mut ctx,
            0,
            "initial",
            &resolved_obs,
            Value::Null,
            Vec::new(),
            &formal.probes,
        );
        *probes_ms += millis(t.elapsed());
        secrets.clone_from(&ctx.secrets);
        match cap {
            Ok(mut obs) => {
                // An action named here was done before the first step, by the fixtures.
                obs.actors = vec![Actor::Test];
                write_evidence(
                    writer,
                    &EvidenceLine {
                        step: 0,
                        kind: "formal_observe",
                        name: "initial",
                        role: Role::Setup,
                        sent: json!({ "probes": resolved_obs.probes }),
                        received: json!({ "probe_count": obs.probe_outputs.len() }),
                        duration_ms: t.elapsed().as_millis(),
                        verdict: "match",
                        detail: "captured initial formal observation",
                        interleave: None,
                    },
                    &ctx.secrets,
                )?;
                observations.push(obs);
            }
            Err(e) => {
                let detail = format!("{e:#}");
                write_evidence(
                    writer,
                    &EvidenceLine {
                        step: 0,
                        kind: "formal_observe",
                        name: "initial",
                        role: Role::Setup,
                        sent: json!({ "probes": resolved_obs.probes }),
                        received: Value::Null,
                        duration_ms: t.elapsed().as_millis(),
                        verdict: "error",
                        detail: &detail,
                        interleave: None,
                    },
                    &ctx.secrets,
                )?;
                return Ok((
                    Outcome::Inconclusive,
                    format!("formal.initial probe error: {detail}"),
                    Some(Cause::of_error(&e)),
                ));
            }
        }
    }

    let mut last_proof = String::new();
    for (idx, step) in spec.steps.iter().enumerate() {
        let step_num = idx + 1;
        let step_res = run_step(&mut ctx, step, step_num, writer);
        secrets.clone_from(&ctx.secrets);
        bursts.clone_from(&ctx.bursts);
        let (outcome, step_output, statuses) = step_res?;

        match outcome {
            StepOutcome::Match(detail) => {
                if step.role() == Role::Proof {
                    last_proof = format!("'{}': {detail}", step.name());
                    proofs.insert(step.name().to_string(), detail);
                }
                if !target.skip_formal
                    && let Some(formal) = &spec.formal
                    && let Some(obs_spec) = step.observe()
                {
                    let resolved_obs =
                        obs_spec.resolve_with_defaults(formal.observe_defaults.as_ref());
                    let probe_started = Instant::now();
                    let cap = capture_observation(
                        &mut ctx,
                        step_num,
                        step.name(),
                        &resolved_obs,
                        step_output,
                        statuses,
                        &formal.probes,
                    );
                    *probes_ms += millis(probe_started.elapsed());
                    secrets.clone_from(&ctx.secrets);
                    match cap {
                        Ok(obs) => observations.push(CapturedObservation {
                            actors: step.actors(),
                            ..obs
                        }),
                        Err(e) => {
                            let detail = format!("{e:#}");
                            write_evidence(
                                writer,
                                &EvidenceLine {
                                    step: step_num,
                                    kind: "formal_observe",
                                    name: step.name(),
                                    role: Role::Setup,
                                    sent: json!({ "probes": resolved_obs.probes }),
                                    received: Value::Null,
                                    duration_ms: 0,
                                    verdict: "error",
                                    detail: &detail,
                                    interleave: None,
                                },
                                &ctx.secrets,
                            )?;
                            return Ok((
                                Outcome::Inconclusive,
                                format!("'{}': formal probe error: {detail}", step.name()),
                                Some(Cause::of_error(&e)),
                            ));
                        }
                    }
                }
            }
            StepOutcome::Mismatch(detail) => {
                let summary = format!("'{}': {detail}", step.name());
                return Ok(match step.role() {
                    Role::Proof => (Outcome::Fail, summary, Some(Cause::Product)),
                    // The server answered a setup request with an internal error: the product
                    // failed, whatever the spec expected.
                    Role::Setup if statuses.iter().any(|s| *s >= 500) => (
                        Outcome::Inconclusive,
                        format!("setup {summary} (the service answered with a server error)"),
                        Some(Cause::Product),
                    ),
                    // Any other setup precondition that no longer holds means the spec is stale.
                    Role::Setup => (
                        Outcome::Inconclusive,
                        format!("setup {summary}"),
                        Some(Cause::Spec),
                    ),
                });
            }
            StepOutcome::Error(detail) => {
                // A transport error is the product's when the request took the service down.
                let (cause, detail) =
                    liveness::diagnose_transport_error(config, target, step, &detail);
                return Ok((
                    Outcome::Inconclusive,
                    format!("'{}': {detail}", step.name()),
                    Some(cause),
                ));
            }
            StepOutcome::ServerError(detail) => {
                return Ok((
                    Outcome::Inconclusive,
                    format!("'{}': {detail}", step.name()),
                    Some(Cause::Product),
                ));
            }
            StepOutcome::SpecError(detail) => {
                return Ok((
                    Outcome::Inconclusive,
                    format!("'{}': {detail}", step.name()),
                    Some(Cause::Spec),
                ));
            }
        }
    }

    Ok((Outcome::Pass, last_proof, None))
}

/// Cause of an inconclusive formal check: the checker's bounds are a limit; an invalid
/// projection, assumption, or model that could not be loaded points at the spec.
fn formal_inconclusive_cause(status: FormalStatus) -> Cause {
    match status {
        FormalStatus::Limit => Cause::Limit,
        _ => Cause::Spec,
    }
}

/// The environment of the process of a service, or why nobody can look at it. An error when what is
/// there cannot be trusted: the process ended, or it is of somebody else.
fn environment_of(
    config: &ProjectConfig,
    svc: &ResolvedService,
    pid: Option<u32>,
) -> Result<std::result::Result<BTreeMap<String, String>, &'static str>> {
    let Some(pid) = pid else {
        return Ok(Err("its process is not known: give its `pid_file`"));
    };
    // Started here, with the environment that the spec asks for. The system may still hide it: a
    // program with capabilities, such as a `node` that may take port 80.
    let started_here = svc.pid.is_some() && config.starts(&svc.name);
    let denied = |e: &anyhow::Error| {
        e.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
    };
    let why = match env_guard::read_process_env(pid) {
        Ok(Some(env)) if !env.is_empty() => return Ok(Ok(env)),
        Ok(None) => return Ok(Err("only Linux shows the environment of a process")),
        Err(e) if started_here && denied(&e) => {
            return Ok(Err("started here, and the system hides it from this user"));
        }
        Ok(Some(_)) => "it has ended".to_string(),
        Err(e) => format!("{e:#}"),
    };
    bail!(
        "service '{}': the environment of its process (pid {pid}) cannot be read, so whether it \
         has what the spec asks for and the dead proxy is not known: {why}",
        svc.name
    )
}

/// What was seen, for the evidence, and what was not, for the `warning` of the result: the variables
/// of the spec that no service was seen to have, as a pass may be of a service that runs without
/// them, and a provider that may be open to the network.
fn verify_environment(
    config: &ProjectConfig,
    target: &RunTarget,
) -> Result<(String, Value, Option<String>)> {
    let mut notes = Vec::new();
    let mut unseen = Vec::new();
    let mut warnings = Vec::new();
    let mut observed = Map::new();

    let requested_env: Vec<(&String, &String)> = target.requested_env().collect();
    let dead_proxy = config.env_guard.dead_proxy.as_deref().unwrap_or_default();
    let guarded = !requested_env.is_empty() || !dead_proxy.is_empty();

    for (name, svc) in &target.services {
        let mut svc_info = Map::new();
        svc_info.insert("url".into(), json!(svc.base_url));
        let pid = svc.known_pid();
        if let Some(pid) = pid {
            svc_info.insert("pid".into(), json!(pid));
        }
        if !guarded {
            observed.insert(name.clone(), Value::Object(svc_info));
            continue;
        }
        // Read once: the process, and its `pid_file`, may be others a moment later.
        match environment_of(config, svc, pid)? {
            Ok(proc_env) => {
                for (k, expected) in &requested_env {
                    let actual = proc_env.get(*k);
                    if actual != Some(*expected) {
                        bail!(
                            "service '{name}' (pid {}) missing env {k}={} (found {:?})",
                            pid.unwrap_or_default(),
                            env_guard::display_env_value(k, expected),
                            actual.map(|v| env_guard::display_env_value(k, v))
                        );
                    }
                    svc_info.insert(
                        (*k).clone(),
                        json!(env_guard::display_env_value(k, expected)),
                    );
                }
                if !dead_proxy.is_empty() {
                    let msg = env_guard::verify_dead_proxy_env(&proc_env, dead_proxy)?;
                    notes.push(format!("{name}: {msg}"));
                }
            }
            Err(why) => {
                let mut asked: Vec<&str> = requested_env.iter().map(|(k, _)| k.as_str()).collect();
                if !dead_proxy.is_empty() {
                    asked.push("the dead proxy");
                }
                notes.push(format!(
                    "{name}: not verified: {} ({})",
                    asked.join(", "),
                    why
                ));
                unseen.push(format!("'{name}' ({why})"));
            }
        }
        observed.insert(name.clone(), Value::Object(svc_info));
    }

    if !target.providers.is_empty() {
        let (live, unseen) = provider::look_at_providers(&target.providers)?;
        for (name, addrs) in live {
            observed.insert(format!("provider:{name}"), json!(addrs));
            notes.push(format!("provider:{name} listening"));
        }
        notes.extend(unseen.iter().cloned());
        warnings.extend(unseen);
    }

    for (name, handle) in &target.chaos_providers {
        if !handle.is_alive() {
            bail!(
                "chaos provider '{name}' is no longer accepting connections on 127.0.0.1:{}",
                handle.port()
            );
        }
        observed.insert(format!("chaos:{name}"), json!(handle.url()));
        notes.push(format!("chaos:{name} listening"));
    }

    if target.services.is_empty() {
        unseen.push("there is no service to give them to".into());
    }
    let asked: Vec<&str> = requested_env.iter().map(|(k, _)| k.as_str()).collect();
    if !asked.is_empty() && !unseen.is_empty() {
        let warning = format!(
            "nobody looked at whether the service has {}: {}",
            asked.join(", "),
            unseen.join(", ")
        );
        if target.services.is_empty() {
            notes.push(warning.clone());
        }
        warnings.push(warning);
    }
    let summary = if notes.is_empty() {
        "environment ready".to_string()
    } else {
        notes.join("; ")
    };
    let warning = (!warnings.is_empty()).then(|| warnings.join("; "));
    Ok((summary, Value::Object(observed), warning))
}

fn run_step(
    ctx: &mut ExecCtx<'_>,
    step: &Step,
    step_num: usize,
    writer: &mut EvidenceWriter,
) -> Result<(StepOutcome, Value, Vec<u16>)> {
    let t = Instant::now();
    let bursts_before = ctx.bursts.len();
    ctx.step = step_num;
    let (mut outcome, sent, received, raw_output) = execute_step_inner(ctx, step);
    // Whatever the step found, it found it without the fault that the spec asks for.
    if matches!(outcome, StepOutcome::Match(_) | StepOutcome::Mismatch(_))
        && let Some(why) = ctx.target.chaos_not_done()
    {
        outcome = StepOutcome::SpecError(why);
    }
    let statuses = http_statuses(step, &received);
    if matches!(step, Step::Http(_) | Step::HttpConcurrent(_)) {
        ctx.calls = statuses.iter().copied().map(Told::Status).collect();
        ctx.asked = 0;
    }
    if matches!(step, Step::Clock(_)) {
        ctx.calls = vec![Told::Done];
        ctx.asked = 0;
    }
    let (verdict, detail) = match &outcome {
        StepOutcome::Match(d) => ("match", d.as_str()),
        StepOutcome::Mismatch(d) => ("mismatch", d.as_str()),
        StepOutcome::Error(d) | StepOutcome::SpecError(d) | StepOutcome::ServerError(d) => {
            ("error", d.as_str())
        }
    };
    write_evidence(
        writer,
        &EvidenceLine {
            step: step_num,
            kind: step_kind(step),
            name: step.name(),
            role: step.role(),
            sent,
            received,
            duration_ms: t.elapsed().as_millis(),
            verdict,
            detail,
            interleave: ctx.bursts.get(bursts_before).map(|b| &b.report),
        },
        &ctx.secrets,
    )?;
    Ok((outcome, raw_output, statuses))
}

/// The status of each response of an HTTP step, from its evidence.
fn http_statuses(step: &Step, received: &Value) -> Vec<u16> {
    let responses = match step {
        Step::Http(_) => std::slice::from_ref(received),
        Step::HttpConcurrent(_) => received.as_array().map_or(&[][..], Vec::as_slice),
        _ => &[],
    };
    let status = |r: &Value| r["status"].as_u64().and_then(|s| u16::try_from(s).ok());
    responses.iter().map_while(status).collect()
}

/// Executes a step and returns `(outcome, evidence_sent, evidence_received, raw_step_output)`.
pub(super) fn execute_step_inner(
    ctx: &mut ExecCtx<'_>,
    step: &Step,
) -> (StepOutcome, Value, Value, Value) {
    match step {
        Step::Http(h) => step_http(ctx, h),
        Step::HttpConcurrent(s) => step_http_concurrent(ctx, s),
        Step::Sql(s) => step_sql(ctx, s),
        Step::SqlWrite(s) => step_sql_write(ctx, s),
        Step::Redis(r) => step_redis(ctx, r),
        Step::RedisWrite(e) => step_redis_write(ctx, e),
        Step::Compute(c) => step_compute(ctx, c),
        Step::Log(l) => step_log(ctx, l),
        Step::Sleep(s) => step_sleep(s),
        Step::WaitUntil(w) => step_wait_until(ctx, w),
        Step::Exec(e) => step_exec(ctx, e),
        Step::Dynamodb(d) => step_dynamodb(ctx, d),
        Step::Sqs(s) => step_sqs(ctx, s),
        Step::Chaos(c) => step_chaos(ctx, c),
        Step::Clock(c) => step_clock(ctx, c),
        Step::Look(l) => step_look(ctx, l),
        Step::Send(s) => step_send(ctx, s),
        Step::Provider(p) => step_provider(ctx, p),
    }
}

pub(crate) fn method_name(method: HttpMethod) -> &'static str {
    match method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        HttpMethod::Put => "PUT",
        HttpMethod::Patch => "PATCH",
        HttpMethod::Delete => "DELETE",
        HttpMethod::Options => "OPTIONS",
    }
}

pub(super) fn describe_status_expect(expect: &StatusExpect) -> String {
    match expect {
        StatusExpect::Single(s) => s.to_string(),
        StatusExpect::OneOf(list) => {
            format!("one of [{}]", status_list::describe(&list.one_of))
        }
    }
}

pub(super) fn describe_ok(status: Option<u16>, conditions: &[Condition], opaque: bool) -> String {
    let mut parts: Vec<String> = status.map(|s| format!("status {s}")).into_iter().collect();
    parts.extend(conditions.iter().map(|c| describe_with(c, opaque)));
    parts.join(", ")
}
