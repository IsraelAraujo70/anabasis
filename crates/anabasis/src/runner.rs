//! Declarative E2E step executor, persona authenticator, formal probe capturer,
//! and Level 1 plug-and-play lifecycle runner.
//!
//! Every piece of evidence (`steps.jsonl`), summary text, and proof detail
//! passes exclusively through [`crate::redact::EvidenceWriter`] and
//! [`crate::redact::text`] so no JWT, credential header, Redis read, TOTP/HMAC
//! output, or secret-named variable can ever leak.

use std::collections::hash_map::RandomState;
use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, Hasher};
use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::aws::{self, ResolvedAwsConfig};
use crate::chaos::{self, ChaosCallback, ChaosFault, ChaosProviderHandle, RunningChaosProviders};
use crate::config::{
    ClockKind, DatabaseConfig, PersonaAuth, ProjectConfig, RedisConfig, ServiceConfig,
};
use crate::containers::RunningContainers;
use crate::env_guard::{self, EnvOrigin};
use crate::formal::{self, FormalReport, FormalStatus, ProjectionContext, VerdictEffect};
use crate::json_match::{
    self, check_with, describe_with, extract_saves, interpolate, interpolate_conditions,
    interpolate_json, lookup,
};
use crate::lifecycle::{SlotContext, run_command_with_timeout};
use crate::provider::{self, ProviderRecord, RunningProviders};
use crate::redact::{
    self, EvidenceWriter, MAX_SHOWN, REDACTED, is_secret_field, marked, redact_value,
};
use crate::redis::{self, RedisEndpoint};
use crate::spec::{
    BasicAuth, BytesFormat, ChaosAction, ChaosStep, ClockAction, ClockStep, ComputeStep, Condition,
    DynamodbStep, ExecJsonSource, ExecStep, FormalMode, FormalProbe, HmacAlgorithm,
    HttpConcurrentStep, HttpMethod, HttpRequest, HttpStep, LogStep, MAX_BASE64_DECODED_BYTES,
    MAX_BODY_TEXT_BYTES, MAX_HMAC_MESSAGE_BYTES, MultipartPart, ObserveSpec, RawExpect, RedisStep,
    RedisWriteStep, ReproductionSpec, Role, SaveSpec, SleepStep, SqlStep, SqlWriteStep, SqsAction,
    SqsStep, SriAlgorithm, StatusExpect, Step, WaitUntilStep, default_exec_inherit_env,
};

/// Maximum HTTP response payload accepted (20 MiB).
pub const MAX_RESPONSE_BYTES: u64 = 20 << 20;

/// Maximum multipart file size read from disk (10 MiB).
pub const MAX_MULTIPART_FILE_BYTES: u64 = 10 << 20;

/// Minimum remaining time before a 30 s TOTP boundary; below this we wait past
/// the boundary so the generated code does not expire in flight.
const TOTP_MARGIN: Duration = Duration::from_secs(5);

/// Notice appended to the run summary whenever `requires.forge_origin_ip: true`.
pub const FORGED_IP_NOTICE: &str = "Origin IP forged by reproduction (x-forwarded-for/x-real-ip with documentation or loopback IP).";

static FIXTURE_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{fixtures\.([A-Za-z0-9_.-]+)\}\}").unwrap());
static RUNTIME_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([A-Za-z_][A-Za-z0-9_.-]*)\}\}").unwrap());
static BOUNDARY_COUNTER: AtomicU64 = AtomicU64::new(1);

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
    /// Proof steps that matched: step name -> redacted detail.
    pub proofs: BTreeMap<String, String>,
    pub forged_ip: bool,
    /// Formal conformance summary when `spec.formal` ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub formal: Option<FormalSummary>,
    /// Path to generated `replay.html` inside `evidence_dir` (omitted if generation failed or skipped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay: Option<PathBuf>,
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
    fn finalize_redacted(mut self, secrets: &[String]) -> Self {
        self.summary = redact::text(&self.summary, secrets);
        for detail in self.proofs.values_mut() {
            *detail = redact::text(detail, secrets);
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
}

/// Internal outcome of executing a single step before applying `step.role()`.
enum StepOutcome {
    Match(String),
    Mismatch(String),
    /// Environment, transport, SQL/Redis, or undefined variable error -> always `Inconclusive`.
    Error(String),
}

#[derive(Serialize)]
struct EvidenceLine<'a> {
    step: usize,
    #[serde(rename = "type")]
    kind: &'a str,
    name: &'a str,
    role: Role,
    sent: Value,
    received: Value,
    duration_ms: u128,
    verdict: &'a str,
    detail: &'a str,
}

struct ExecCtx<'a> {
    config: &'a ProjectConfig,
    target: &'a RunTarget,
    vars: BTreeMap<String, String>,
    persona_headers: BTreeMap<String, Vec<(String, String)>>,
    agent: ureq::Agent,
    secrets: Vec<String>,
    clock_fixed_ms: Option<i64>,
    clock_offset_s: i64,
}

impl<'a> ExecCtx<'a> {
    fn new(config: &'a ProjectConfig, target: &'a RunTarget) -> Self {
        Self {
            config,
            target,
            vars: BTreeMap::new(),
            persona_headers: BTreeMap::new(),
            agent: build_http_agent(),
            secrets: Vec::new(),
            clock_fixed_ms: None,
            clock_offset_s: 0,
        }
    }

    fn record_secret(&mut self, secret: impl Into<String>) {
        let s = secret.into();
        if !s.is_empty() && !self.secrets.contains(&s) {
            self.secrets.push(s);
        }
    }
}

/// Builds the reproduction HTTP client. Redirects (`3xx`) are strictly disabled
/// so external `Location` headers can never be followed and raw `3xx` status
/// codes are faithfully observed.
fn build_http_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(60))
        .redirects(0)
        .build()
}

fn write_evidence(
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

    let run_res = run_steps(
        spec,
        config,
        target,
        &mut writer,
        &mut proofs,
        &mut observations,
        &mut secrets,
    )
    .and_then(|(mut outcome, mut summary)| {
        let mut formal_summary = None;
        let mut formal_report = None;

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
                        summary = format!(
                            "formal {}: {}",
                            formal_status_label(redacted_report.status),
                            redacted_report.message
                        );
                    }
                    VerdictEffect::Inconclusive => {
                        outcome = Outcome::Inconclusive;
                        summary = format!(
                            "formal {}: {}",
                            formal_status_label(redacted_report.status),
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
                total_actions: redacted_report.declared_actions.len(),
                report_path: formal_path,
            });
            formal_report = Some(redacted_report);
        }

        Ok(RunResult {
            spec_id: spec.id.clone(),
            outcome,
            summary: append_forged_ip_notice(spec, summary),
            evidence_dir: evidence_dir.to_path_buf(),
            steps_dir: evidence_dir.to_path_buf(),
            steps_file,
            duration_ms: started.elapsed().as_millis(),
            proofs,
            forged_ip: spec.requires.forge_origin_ip,
            formal: formal_summary,
            replay: None,
            formal_report,
            observations,
            secrets: secrets.clone(),
        })
    });

    // Always rewrite steps.jsonl atomically with every secret gathered during the run
    // (including error paths), preserving the original error if one occurred.
    let result = writer.finish_with(run_res, &secrets)?;
    Ok(result.finalize_redacted(&secrets))
}

fn formal_status_label(status: FormalStatus) -> &'static str {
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

fn evaluate_formal_observations(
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
            Ok(obs) => projected.push(obs),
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

fn run_steps(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    target: &RunTarget,
    writer: &mut EvidenceWriter,
    proofs: &mut BTreeMap<String, String>,
    observations: &mut Vec<CapturedObservation>,
    secrets: &mut Vec<String>,
) -> Result<(Outcome, String)> {
    // Step 0a: environment, fake providers, and dead-proxy verification.
    let t = Instant::now();
    let env_check = verify_environment(config, target);
    let (verdict, detail, received) = match env_check {
        Ok((d, r)) => ("match", d, r),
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
        },
        &[],
    )?;
    if verdict != "match" {
        return Ok((Outcome::Inconclusive, format!("environment: {detail}")));
    }

    let mut ctx = ExecCtx::new(config, target);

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
            },
            &ctx.secrets,
        )?;
        if res.is_err() {
            return Ok((
                Outcome::Inconclusive,
                format!("redis seed '{}': {detail}", seed.key),
            ));
        }
    }

    // Step 0c: requires.fixtures SQL (each in its own transaction).
    for fixture in &spec.requires.fixtures {
        let t = Instant::now();
        let res = interpolate(&fixture.sql, &BTreeMap::new())
            .and_then(|sql| execute_sql_fixture(target.database_url.as_deref(), &sql));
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
            },
            &ctx.secrets,
        )?;
        if res.is_err() {
            return Ok((
                Outcome::Inconclusive,
                format!("fixture '{}': {detail}", fixture.name),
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
            &formal.probes,
        );
        secrets.clone_from(&ctx.secrets);
        match cap {
            Ok(obs) => {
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
                    },
                    &ctx.secrets,
                )?;
                return Ok((
                    Outcome::Inconclusive,
                    format!("formal.initial probe error: {detail}"),
                ));
            }
        }
    }

    let mut last_proof = String::new();
    for (idx, step) in spec.steps.iter().enumerate() {
        let step_num = idx + 1;
        let step_res = run_step(&mut ctx, step, step_num, writer);
        secrets.clone_from(&ctx.secrets);
        let (outcome, step_output) = step_res?;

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
                    let cap = capture_observation(
                        &mut ctx,
                        step_num,
                        step.name(),
                        &resolved_obs,
                        step_output,
                        &formal.probes,
                    );
                    secrets.clone_from(&ctx.secrets);
                    match cap {
                        Ok(obs) => observations.push(obs),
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
                                },
                                &ctx.secrets,
                            )?;
                            return Ok((
                                Outcome::Inconclusive,
                                format!("'{}': formal probe error: {detail}", step.name()),
                            ));
                        }
                    }
                }
            }
            StepOutcome::Mismatch(detail) => {
                let summary = format!("'{}': {detail}", step.name());
                return Ok(match step.role() {
                    Role::Proof => (Outcome::Fail, summary),
                    Role::Setup => (Outcome::Inconclusive, format!("setup {summary}")),
                });
            }
            StepOutcome::Error(detail) => {
                return Ok((
                    Outcome::Inconclusive,
                    format!("'{}': {detail}", step.name()),
                ));
            }
        }
    }

    Ok((Outcome::Pass, last_proof))
}

fn verify_environment(config: &ProjectConfig, target: &RunTarget) -> Result<(String, Value)> {
    let mut notes = Vec::new();
    let mut observed = Map::new();

    let requested_env: Vec<(&String, &String)> = target
        .applied_flags
        .iter()
        .chain(&target.applied_env)
        .collect();

    for (name, svc) in &target.services {
        let mut svc_info = Map::new();
        svc_info.insert("url".into(), json!(svc.base_url));
        let pid = svc.pid.or_else(|| {
            svc.pid_file.as_ref().and_then(|p| {
                std::fs::read_to_string(p)
                    .ok()
                    .and_then(|s| s.trim().parse::<u32>().ok())
            })
        });
        if let Some(pid) = pid {
            svc_info.insert("pid".into(), json!(pid));
            if let Ok(Some(proc_env)) = env_guard::read_process_env(pid) {
                for (k, expected) in &requested_env {
                    let actual = proc_env.get(*k);
                    if actual != Some(*expected) {
                        bail!(
                            "service '{name}' (pid {pid}) missing env {k}={} (found {:?})",
                            env_guard::display_env_value(k, expected),
                            actual.map(|v| env_guard::display_env_value(k, v))
                        );
                    }
                    svc_info.insert(
                        (*k).clone(),
                        json!(env_guard::display_env_value(k, expected)),
                    );
                }
                if let Some(msg) = env_guard::check_process_dead_proxy(pid, &config.env_guard)? {
                    notes.push(format!("{name}: {msg}"));
                }
            }
        }
        observed.insert(name.clone(), Value::Object(svc_info));
    }

    if !target.providers.is_empty() {
        let live = provider::verify_providers_alive(&target.providers)?;
        for (name, addrs) in live {
            observed.insert(format!("provider:{name}"), json!(addrs));
            notes.push(format!("provider:{name} listening"));
        }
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

    let summary = if notes.is_empty() {
        "environment ready".to_string()
    } else {
        notes.join("; ")
    };
    Ok((summary, Value::Object(observed)))
}

fn run_step(
    ctx: &mut ExecCtx<'_>,
    step: &Step,
    step_num: usize,
    writer: &mut EvidenceWriter,
) -> Result<(StepOutcome, Value)> {
    let t = Instant::now();
    let (outcome, sent, received, raw_output) = execute_step_inner(ctx, step);
    let (verdict, detail) = match &outcome {
        StepOutcome::Match(d) => ("match", d.as_str()),
        StepOutcome::Mismatch(d) => ("mismatch", d.as_str()),
        StepOutcome::Error(d) => ("error", d.as_str()),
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
        },
        &ctx.secrets,
    )?;
    Ok((outcome, raw_output))
}

/// Executes a step and returns `(outcome, evidence_sent, evidence_received, raw_step_output)`.
fn execute_step_inner(ctx: &mut ExecCtx<'_>, step: &Step) -> (StepOutcome, Value, Value, Value) {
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
    }
}

fn step_kind(step: &Step) -> &'static str {
    match step {
        Step::Http(_) => "http",
        Step::HttpConcurrent(_) => "http_concurrent",
        Step::Sql(_) => "sql",
        Step::SqlWrite(_) => "sql_write",
        Step::Redis(_) => "redis",
        Step::RedisWrite(_) => "redis_write",
        Step::Compute(_) => "compute",
        Step::Log(_) => "log",
        Step::Sleep(_) => "sleep",
        Step::WaitUntil(_) => "wait_until",
        Step::Exec(_) => "exec",
        Step::Dynamodb(_) => "dynamodb",
        Step::Sqs(_) => "sqs",
        Step::Chaos(_) => "chaos",
        Step::Clock(_) => "clock",
    }
}

fn method_name(method: HttpMethod) -> &'static str {
    match method {
        HttpMethod::Get => "GET",
        HttpMethod::Post => "POST",
        HttpMethod::Put => "PUT",
        HttpMethod::Patch => "PATCH",
        HttpMethod::Delete => "DELETE",
        HttpMethod::Options => "OPTIONS",
    }
}

fn describe_status_expect(expect: &StatusExpect) -> String {
    match expect {
        StatusExpect::Single(s) => s.to_string(),
        StatusExpect::OneOf(list) => format!(
            "one of [{}]",
            list.one_of
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn describe_ok(status: Option<u16>, conditions: &[Condition], opaque: bool) -> String {
    let mut parts: Vec<String> = status.map(|s| format!("status {s}")).into_iter().collect();
    parts.extend(conditions.iter().map(|c| describe_with(c, opaque)));
    parts.join(", ")
}

// -----------------------------------------------------------------------------
// HTTP & HTTP Concurrent
// -----------------------------------------------------------------------------

struct PreparedRequest {
    url: String,
    method: &'static str,
    headers: Vec<(String, String)>,
    body: PreparedBody,
    sent_evidence: Value,
}

enum PreparedBody {
    None,
    Json(Value),
    Bytes { content_type: String, data: Vec<u8> },
}

struct HttpResponse {
    status: u16,
    body: Value,
    is_json: bool,
    headers: Map<String, Value>,
    bytes: Vec<u8>,
}

impl HttpResponse {
    fn body_for_evidence(&self) -> Value {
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

fn prepare_http_request(
    ctx: &mut ExecCtx<'_>,
    req: &HttpRequest,
) -> std::result::Result<PreparedRequest, (String, Value)> {
    let err = |e: anyhow::Error| (format!("{e:#}"), Value::Null);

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
            Err(e) => return Err((format!("persona '{persona}' auth: {e:#}"), sent_evidence)),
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

fn send_http(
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

fn step_http(ctx: &mut ExecCtx<'_>, h: &HttpStep) -> (StepOutcome, Value, Value, Value) {
    let prepared = match prepare_http_request(ctx, &h.as_request()) {
        Ok(p) => p,
        Err((e, sent)) => return (StepOutcome::Error(e), sent, Value::Null, Value::Null),
    };
    if ctx.config.http_delay_ms > 0 {
        sleep(Duration::from_millis(ctx.config.http_delay_ms));
    }
    let response = match send_http(&ctx.agent, &prepared) {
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
                StepOutcome::Error(format!("condition: {e:#}")),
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
                StepOutcome::Error(format!("header condition: {e:#}")),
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
                        StepOutcome::Error(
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
                    StepOutcome::Error(format!("expect.raw.integrity: {e:#}")),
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

fn step_http_concurrent(
    ctx: &mut ExecCtx<'_>,
    s: &HttpConcurrentStep,
) -> (StepOutcome, Value, Value, Value) {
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
                    StepOutcome::Error(format!("request {}: {e}", idx + 1)),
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

    let barrier = std::sync::Barrier::new(prepared.len());
    let launch = Instant::now();
    let shots: Vec<ConcurrentShot> = std::thread::scope(|scope| {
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
    });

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

    match check_concurrent_bodies(ctx, &prevalidated, &responses, &status_list) {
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

fn execute_sql_fixture(dsn: Option<&str>, sql: &str) -> Result<()> {
    let mut client = connect_postgres(dsn)?;
    let mut tx = client.transaction()?;
    tx.batch_execute(sql)?;
    tx.commit()?;
    Ok(())
}

fn query_sql_json(dsn: Option<&str>, query: &str) -> Result<Value> {
    let mut client = connect_postgres(dsn)?;
    let mut tx = client.build_transaction().read_only(true).start()?;
    let wrapped = format!(
        "SELECT coalesce(json_agg(t), '[]'::json)::text FROM ({}) t",
        query.trim().trim_end_matches(';').trim()
    );
    let row = tx.query_one(wrapped.as_str(), &[])?;
    let json_text: String = row.get(0);
    tx.rollback()?;
    Ok(serde_json::from_str(&json_text)?)
}

fn step_sql(ctx: &mut ExecCtx<'_>, s: &SqlStep) -> (StepOutcome, Value, Value, Value) {
    let query = match interpolate(&s.query, &ctx.vars) {
        Ok(q) => q,
        Err(e) => {
            return (
                StepOutcome::Error(format!("{e:#}")),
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
                StepOutcome::Error(format!("condition: {e:#}")),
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
                StepOutcome::Error(format!("sql: {e:#}")),
                sent,
                Value::Null,
                Value::Null,
            );
        }
    };
    let received = json!({ "rows": rows });
    match check_with(&rows, &conds, false) {
        Err(e) => (StepOutcome::Error(format!("{e:#}")), sent, received, rows),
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

fn step_sql_write(ctx: &mut ExecCtx<'_>, s: &SqlWriteStep) -> (StepOutcome, Value, Value, Value) {
    let statement = match interpolate(&s.statement, &ctx.vars) {
        Ok(st) => st,
        Err(e) => {
            return (
                StepOutcome::Error(format!("{e:#}")),
                Value::Null,
                Value::Null,
                Value::Null,
            );
        }
    };
    let sent = json!({ "statement": statement, "rows": s.rows });
    let affected = (|| -> Result<u64> {
        let mut client = connect_postgres(ctx.target.database_url.as_deref())?;
        let mut tx = client.transaction()?;
        let n = tx.execute(statement.as_str(), &[])?;
        tx.commit()?;
        Ok(n)
    })();
    match affected {
        Err(e) => (
            StepOutcome::Error(format!("sql_write: {e:#}")),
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

fn step_redis(ctx: &mut ExecCtx<'_>, r: &RedisStep) -> (StepOutcome, Value, Value, Value) {
    let err = |e: anyhow::Error, sent: Value| {
        (
            StepOutcome::Error(format!("{e:#}")),
            sent,
            Value::Null,
            Value::Null,
        )
    };
    let Some(endpoint) = &ctx.target.redis else {
        return err(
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
            return err(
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
        Err(e) => return err(e, Value::Null),
    };
    let sent = json!({ label: target_str, "filter_count": r.filter.len() });

    if label != "queue" && !env_guard::is_valid_redis_key(&target_str, allow_wildcard) {
        return err(
            anyhow::anyhow!("{label} '{target_str}' after interpolation is not a valid Redis key"),
            sent,
        );
    }

    let (filter, conds) = match (
        interpolate_conditions(&r.filter, &ctx.vars),
        interpolate_conditions(&r.expect, &ctx.vars),
    ) {
        (Ok(f), Ok(c)) => (f, c),
        (Err(e), _) | (_, Err(e)) => return err(e.context("condition"), sent),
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
            StepOutcome::Error(format!("{e:#}")),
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

fn step_redis_write(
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
// Compute (HMAC, TOTP, Basic)
// -----------------------------------------------------------------------------

fn step_compute(ctx: &mut ExecCtx<'_>, c: &ComputeStep) -> (StepOutcome, Value, Value, Value) {
    let err = |e: anyhow::Error| {
        (
            StepOutcome::Error(format!("{e:#}")),
            Value::Null,
            Value::Null,
            Value::Null,
        )
    };

    let (result, input_secrets, sent) = match (&c.hmac, &c.totp, &c.basic) {
        (Some(h), None, None) => {
            let (secret, message) = match (
                interpolate(&h.secret, &ctx.vars),
                interpolate(&h.message, &ctx.vars),
            ) {
                (Ok(s), Ok(m)) => (s, m),
                (Err(e), _) | (_, Err(e)) => return err(e),
            };
            if message.is_empty() || message.len() > MAX_HMAC_MESSAGE_BYTES {
                return err(anyhow::anyhow!(
                    "hmac.message has {} bytes after interpolation (expected 1..={MAX_HMAC_MESSAGE_BYTES})",
                    message.len()
                ));
            }
            let digest = compute_hmac(h.algorithm, secret.as_bytes(), message.as_bytes(), h.format);
            let sent = json!({
                "hmac": h.algorithm,
                "format": h.format,
                "secret": REDACTED,
                "message": message,
            });
            (digest, vec![secret], sent)
        }
        (None, Some(t), None) => {
            let secret = match interpolate(&t.secret, &ctx.vars) {
                Ok(s) => s,
                Err(e) => return err(e),
            };
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let (wait, instant_secs) = totp_instant(now);
            if !wait.is_zero() {
                sleep(wait);
            }
            match compute_totp(&secret, instant_secs) {
                Ok(code) => (code, vec![secret], json!({ "totp": REDACTED })),
                Err(e) => return err(e),
            }
        }
        (None, None, Some(b)) => match resolve_basic_auth(ctx, b) {
            Ok((_user, password, encoded)) => {
                let header_val = format!("Basic {encoded}");
                (
                    header_val,
                    vec![password, encoded],
                    json!({ "basic": REDACTED }),
                )
            }
            Err(e) => return err(e),
        },
        _ => {
            return err(anyhow::anyhow!(
                "compute requires exactly one of hmac, totp, or basic"
            ));
        }
    };

    for s in input_secrets {
        ctx.record_secret(s);
    }
    ctx.record_secret(result.clone());
    let char_len = result.chars().count();
    ctx.vars.insert(c.save.clone(), result);

    let received = json!({ "saved": c.save, "chars": char_len });
    (
        StepOutcome::Match(format!("saved {} ({char_len} chars)", c.save)),
        sent,
        received.clone(),
        received,
    )
}

fn resolve_basic_auth(ctx: &ExecCtx<'_>, b: &BasicAuth) -> Result<(String, String, String)> {
    let username = interpolate(&b.username, &ctx.vars)?;
    let password = interpolate(&b.password, &ctx.vars)?;
    let valid =
        |s: &str| !s.is_empty() && s.len() <= 512 && s.chars().all(|c| ('!'..='~').contains(&c));
    if !valid(&username) || !valid(&password) || username.contains(':') {
        bail!(
            "basic auth username and password must be 1..=512 visible ASCII chars and username cannot contain ':'"
        );
    }
    let encoded = base64_encode(format!("{username}:{password}").as_bytes());
    Ok((username, password, encoded))
}

/// Computes HMAC-SHA1 / SHA256 / SHA512 formatted as hex, base64, or base64url.
pub fn compute_hmac(
    algorithm: HmacAlgorithm,
    secret: &[u8],
    message: &[u8],
    format: BytesFormat,
) -> String {
    use hmac::{Hmac, Mac};
    fn mac_bytes<M: Mac + hmac::digest::KeyInit>(secret: &[u8], message: &[u8]) -> Vec<u8> {
        let mut mac = <M as hmac::digest::KeyInit>::new_from_slice(secret)
            .expect("HMAC accepts any key size");
        mac.update(message);
        mac.finalize().into_bytes().to_vec()
    }
    let bytes = match algorithm {
        HmacAlgorithm::Sha1 => mac_bytes::<Hmac<sha1::Sha1>>(secret, message),
        HmacAlgorithm::Sha256 => mac_bytes::<Hmac<sha2::Sha256>>(secret, message),
        HmacAlgorithm::Sha512 => mac_bytes::<Hmac<sha2::Sha512>>(secret, message),
    };
    match format {
        BytesFormat::Hex => bytes.iter().map(|b| format!("{b:02x}")).collect(),
        BytesFormat::Base64 => base64_encode(&bytes),
        BytesFormat::Base64url => base64_encode(&bytes)
            .trim_end_matches('=')
            .replace('+', "-")
            .replace('/', "_"),
    }
}

/// Given `now` since UNIX_EPOCH, returns `(sleep_duration, target_unix_secs)`.
/// If fewer than 5 seconds remain in the current 30-second window, waits until
/// 200 ms into the next window and returns the next window's timestamp.
pub fn totp_instant(now: Duration) -> (Duration, u64) {
    let step_ms = 30_000u128;
    let remaining = Duration::from_millis((step_ms - now.as_millis() % step_ms) as u64);
    if remaining < TOTP_MARGIN {
        let wait = remaining + Duration::from_millis(200);
        (wait, (now + wait).as_secs())
    } else {
        (Duration::ZERO, now.as_secs())
    }
}

/// RFC 6238 TOTP (HMAC-SHA-1, 30 s step, 6 digits) from a base32 secret.
pub fn compute_totp(secret_base32: &str, unix_secs: u64) -> Result<String> {
    use hmac::{Hmac, Mac};
    const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut bits = 0u64;
    let mut n_bits = 0u32;
    let mut key = Vec::new();
    for ch in secret_base32.trim().trim_end_matches('=').chars() {
        let Some(val) = ALPHABET.find(ch.to_ascii_uppercase()) else {
            bail!("TOTP secret contains non-base32 character");
        };
        bits = (bits << 5) | (val as u64);
        n_bits += 5;
        if n_bits >= 8 {
            n_bits -= 8;
            key.push((bits >> n_bits) as u8);
            bits &= (1 << n_bits) - 1;
        }
    }
    if key.is_empty() {
        bail!("TOTP secret cannot be empty");
    }
    let mut mac = <Hmac<sha1::Sha1> as hmac::digest::KeyInit>::new_from_slice(&key)
        .expect("HMAC accepts any key size");
    mac.update(&(unix_secs / 30).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let offset = (digest[digest.len() - 1] & 0x0f) as usize;
    let code = u32::from_be_bytes([
        digest[offset],
        digest[offset + 1],
        digest[offset + 2],
        digest[offset + 3],
    ]) & 0x7fff_ffff;
    Ok(format!("{:06}", code % 1_000_000))
}

// -----------------------------------------------------------------------------
// Log, Sleep, WaitUntil
// -----------------------------------------------------------------------------

fn step_log(ctx: &mut ExecCtx<'_>, l: &LogStep) -> (StepOutcome, Value, Value, Value) {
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

fn step_sleep(s: &SleepStep) -> (StepOutcome, Value, Value, Value) {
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

fn step_wait_until(ctx: &mut ExecCtx<'_>, w: &WaitUntilStep) -> (StepOutcome, Value, Value, Value) {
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
                    StepOutcome::Match(_) => unreachable!(),
                };
                return (final_outcome, wrapped_sent, received, raw_output);
            }
            _ => sleep(interval.min(timeout - elapsed)),
        }
    }
}

// -----------------------------------------------------------------------------
// Runtime template interpolation (`{{var}}` + `{{containers.*}}` + `{{random_uuid}}`)
// -----------------------------------------------------------------------------

fn interpolate_runtime(
    input: &str,
    vars: &BTreeMap<String, String>,
    templates: &BTreeMap<String, String>,
) -> Result<String> {
    if !input.contains("{{") {
        return Ok(input.to_string());
    }
    let stripped = RUNTIME_PLACEHOLDER.replace_all(input, "");
    if let Some(pos) = stripped.find("{{") {
        let near = marked(&stripped[pos..], 24);
        bail!(
            "malformed placeholder near '{near}': use {{{{name}}}} or {{{{containers.<name>.url}}}}"
        );
    }
    let mut missing = None;
    let replaced = RUNTIME_PLACEHOLDER.replace_all(input, |caps: &regex::Captures<'_>| {
        let key = &caps[1];
        if let Some(v) = vars.get(key) {
            v.clone()
        } else if let Some(v) = templates.get(key) {
            v.clone()
        } else {
            missing.get_or_insert_with(|| key.to_string());
            String::new()
        }
    });
    if let Some(name) = missing {
        bail!("variable {{{{{name}}}}} used before being saved");
    }
    Ok(replaced.into_owned())
}

fn interpolate_runtime_json(
    value: &Value,
    vars: &BTreeMap<String, String>,
    templates: &BTreeMap<String, String>,
) -> Result<Value> {
    Ok(match value {
        Value::String(s) => Value::String(interpolate_runtime(s, vars, templates)?),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| interpolate_runtime_json(v, vars, templates))
                .collect::<Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), interpolate_runtime_json(v, vars, templates)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

fn interpolate_conditions_runtime(
    conditions: &[Condition],
    vars: &BTreeMap<String, String>,
    templates: &BTreeMap<String, String>,
) -> Result<Vec<Condition>> {
    conditions
        .iter()
        .map(|c| {
            let replaced = Condition {
                path: c.path.clone(),
                equals: c
                    .equals
                    .as_ref()
                    .map(|v| interpolate_runtime_json(v, vars, templates))
                    .transpose()?,
                one_of: c
                    .one_of
                    .as_ref()
                    .map(|list| {
                        list.iter()
                            .map(|v| interpolate_runtime_json(v, vars, templates))
                            .collect::<Result<_>>()
                    })
                    .transpose()?,
                contains: c
                    .contains
                    .as_deref()
                    .map(|t| interpolate_runtime(t, vars, templates))
                    .transpose()?,
                not_contains: c
                    .not_contains
                    .as_deref()
                    .map(|t| interpolate_runtime(t, vars, templates))
                    .transpose()?,
                exists: c.exists,
                length: c.length,
                occurrences: c
                    .occurrences
                    .as_ref()
                    .map(|o| {
                        Ok::<_, anyhow::Error>(crate::spec::Occurrences {
                            needle: interpolate_runtime(&o.needle, vars, templates)?,
                            count: o.count,
                        })
                    })
                    .transpose()?,
                gt: c.gt.clone(),
                gte: c.gte.clone(),
                lt: c.lt.clone(),
                lte: c.lte.clone(),
            };
            replaced.operator()?;
            Ok(replaced)
        })
        .collect()
}

// -----------------------------------------------------------------------------
// Exec step (isolated env_clear + dead_proxy + optional JSON parsing)
// -----------------------------------------------------------------------------

fn build_isolated_exec_command(
    command: &str,
    args: &[String],
    cwd: &Path,
    inherit_env: &[String],
    extra_env: &BTreeMap<String, String>,
    env_guard_cfg: &crate::config::EnvGuardConfig,
) -> Command {
    let mut cmd = if args.is_empty() {
        build_shell_command(command, false)
    } else {
        let mut c = Command::new(command);
        c.args(args);
        c
    };
    cmd.current_dir(cwd).env_clear();

    for key in inherit_env {
        let lower = key.to_ascii_lowercase();
        if lower.ends_with("_proxy") || lower == "proxy" {
            continue;
        }
        if let Ok(val) = std::env::var(key) {
            cmd.env(key, val);
        }
    }

    #[cfg(windows)]
    if args.is_empty() {
        for win_key in ["SystemRoot", "COMSPEC"] {
            if let Ok(val) = std::env::var(win_key) {
                cmd.env(win_key, val);
            }
        }
    }

    cmd.envs(extra_env);
    // Dead proxy always takes highest precedence.
    let dead_proxy = env_guard::dead_proxy_env(env_guard_cfg);
    cmd.envs(&dead_proxy);

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn step_exec(ctx: &mut ExecCtx<'_>, e: &ExecStep) -> (StepOutcome, Value, Value, Value) {
    let err = |msg: String, sent: Value| (StepOutcome::Error(msg), sent, Value::Null, Value::Null);

    let command = match interpolate_runtime(&e.command, &ctx.vars, &ctx.target.runtime_templates) {
        Ok(c) if !c.trim().is_empty() => c,
        Ok(_) => {
            return err(
                "exec command is empty after interpolation".into(),
                Value::Null,
            );
        }
        Err(ex) => return err(format!("{ex:#}"), Value::Null),
    };

    let mut args = Vec::with_capacity(e.args.len());
    for raw_arg in &e.args {
        match interpolate_runtime(raw_arg, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(a) => args.push(a),
            Err(ex) => return err(format!("exec arg: {ex:#}"), Value::Null),
        }
    }

    let cwd = match &e.cwd {
        Some(raw) => match interpolate_runtime(raw, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(rendered) => resolve_under(&ctx.target.root_dir, &rendered),
            Err(ex) => return err(format!("exec cwd: {ex:#}"), Value::Null),
        },
        None => ctx.target.root_dir.clone(),
    };

    let mut rendered_env = BTreeMap::new();
    let mut masked_env = BTreeMap::new();
    for (k, raw_v) in &e.env {
        let val = match interpolate_runtime(raw_v, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(v) => v,
            Err(ex) => return err(format!("exec env '{k}': {ex:#}"), Value::Null),
        };
        if let Err(ex) = env_guard::validate_env(EnvOrigin::Env, k, &val, &ctx.config.env_guard) {
            return err(format!("exec env '{k}': {ex:#}"), Value::Null);
        }
        if env_guard::is_credential_env(k) {
            ctx.record_secret(val.clone());
        }
        masked_env.insert(k.clone(), env_guard::display_env_value(k, &val));
        rendered_env.insert(k.clone(), val);
    }

    let sent = json!({
        "command": command,
        "args": args,
        "cwd": cwd,
        "env": masked_env,
        "inherit_env": e.inherit_env,
        "timeout_s": e.timeout_s,
        "parse_json": e.parse_json,
    });

    let mut stdout_contains = Vec::with_capacity(e.expect.stdout_contains.len());
    for raw in &e.expect.stdout_contains {
        match interpolate_runtime(raw, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(s) if !s.is_empty() => stdout_contains.push(s),
            Ok(_) => {
                return err(
                    "exec expect.stdout_contains needle is empty after interpolation".into(),
                    sent,
                );
            }
            Err(ex) => return err(format!("exec expect.stdout_contains: {ex:#}"), sent),
        }
    }
    let mut stdout_not_contains = Vec::with_capacity(e.expect.stdout_not_contains.len());
    for raw in &e.expect.stdout_not_contains {
        match interpolate_runtime(raw, &ctx.vars, &ctx.target.runtime_templates) {
            Ok(s) if !s.is_empty() => stdout_not_contains.push(s),
            Ok(_) => {
                return err(
                    "exec expect.stdout_not_contains needle is empty after interpolation".into(),
                    sent,
                );
            }
            Err(ex) => return err(format!("exec expect.stdout_not_contains: {ex:#}"), sent),
        }
    }
    let json_conds = match interpolate_conditions_runtime(
        &e.expect.json,
        &ctx.vars,
        &ctx.target.runtime_templates,
    ) {
        Ok(c) => c,
        Err(ex) => return err(format!("exec expect.json: {ex:#}"), sent),
    };

    let cmd = build_isolated_exec_command(
        &command,
        &args,
        &cwd,
        &e.inherit_env,
        &rendered_env,
        &ctx.config.env_guard,
    );
    let output = match run_command_with_timeout(cmd, Some(Duration::from_secs(e.timeout_s))) {
        Ok(o) => o,
        Err(ex) => return err(format!("exec failed: {ex:#}"), sent),
    };

    let exit_code = output.status.code();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    let parsed_json_res: Option<Result<Value>> = match &e.parse_json {
        ExecJsonSource::None => None,
        ExecJsonSource::Stdout => Some(
            serde_json::from_str::<Value>(stdout.trim()).context("exec stdout is not valid JSON"),
        ),
        ExecJsonSource::File(raw_path) => Some((|| -> Result<Value> {
            let rel = interpolate_runtime(raw_path, &ctx.vars, &ctx.target.runtime_templates)?;
            if Path::new(&rel).is_absolute() || rel.split(['/', '\\']).any(|seg| seg == "..") {
                bail!("parse_json.file '{rel}' must be a relative path free of '..'");
            }
            let full = resolve_under(&ctx.target.root_dir, &rel);
            let meta = std::fs::metadata(&full)
                .with_context(|| format!("failed to stat parse_json file {}", full.display()))?;
            if meta.len() > MAX_RESPONSE_BYTES {
                bail!(
                    "parse_json file {} exceeds {MAX_RESPONSE_BYTES} byte cap",
                    full.display()
                );
            }
            let raw = std::fs::read_to_string(&full)
                .with_context(|| format!("failed to read parse_json file {}", full.display()))?;
            serde_json::from_str::<Value>(&raw)
                .with_context(|| format!("invalid JSON in {}", full.display()))
        })()),
    };

    let parsed_json_opt = parsed_json_res
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .cloned();

    let mut received = json!({
        "exit_code": exit_code,
        "stdout_bytes": output.stdout.len(),
        "stderr_bytes": output.stderr.len(),
        "stdout": marked(&stdout, 2_000),
        "stderr": marked(&stderr, 1_000),
    });
    if let Some(parsed) = &parsed_json_opt {
        received["json"] = parsed.clone();
    }

    let raw_output = parsed_json_opt.clone().unwrap_or_else(|| {
        json!({
            "exit_code": exit_code,
            "stdout": stdout,
        })
    });

    if let Some(expected_code) = e.expect.exit_code
        && exit_code != Some(expected_code)
    {
        return (
            StepOutcome::Mismatch(format!(
                "expected exit_code {expected_code}, got {} (stderr: {})",
                exit_code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string()),
                marked(stderr.trim(), MAX_SHOWN)
            )),
            sent,
            received,
            raw_output,
        );
    }

    for needle in &stdout_contains {
        if !stdout.contains(needle.as_str()) {
            return (
                StepOutcome::Mismatch(format!(
                    "stdout expected to contain {}, got {}",
                    marked(&format!("{needle:?}"), MAX_SHOWN),
                    marked(stdout.trim(), MAX_SHOWN)
                )),
                sent,
                received,
                raw_output,
            );
        }
    }

    for needle in &stdout_not_contains {
        if stdout.contains(needle.as_str()) {
            return (
                StepOutcome::Mismatch(format!(
                    "stdout expected not to contain {}",
                    marked(&format!("{needle:?}"), MAX_SHOWN)
                )),
                sent,
                received,
                raw_output,
            );
        }
    }

    if let Some(Err(parse_err)) = parsed_json_res {
        return (
            StepOutcome::Mismatch(format!("{parse_err:#}")),
            sent,
            received,
            raw_output,
        );
    }

    if let Some(parsed) = &parsed_json_opt {
        match check_with(parsed, &json_conds, false) {
            Err(ex) => {
                return (
                    StepOutcome::Error(format!("{ex:#}")),
                    sent,
                    received,
                    raw_output,
                );
            }
            Ok(Some(mismatch)) => {
                return (StepOutcome::Mismatch(mismatch), sent, received, raw_output);
            }
            Ok(None) => {}
        }
    }

    if !e.save.is_empty() {
        let save_source = parsed_json_opt
            .clone()
            .unwrap_or_else(|| Value::String(stdout.clone()));
        match extract_saves(&save_source, &e.save, &mut ctx.vars) {
            Ok(extracted) => {
                for secret in extracted.secrets {
                    ctx.record_secret(secret);
                }
            }
            Err(ex) => {
                return (
                    StepOutcome::Mismatch(format!("{ex:#}")),
                    sent,
                    received,
                    raw_output,
                );
            }
        }
    }

    let mut summary_parts = Vec::new();
    if let Some(code) = exit_code {
        summary_parts.push(format!("exit {code}"));
    }
    let cond_summary = describe_ok(None, &json_conds, false);
    if !cond_summary.is_empty() {
        summary_parts.push(cond_summary);
    }
    if !e.save.is_empty() {
        let names: Vec<&str> = e.save.keys().map(String::as_str).collect();
        summary_parts.push(format!("saved {}", names.join(", ")));
    }
    (
        StepOutcome::Match(summary_parts.join(", ")),
        sent,
        received,
        raw_output,
    )
}

// -----------------------------------------------------------------------------
// Native AWS steps (`dynamodb` and `sqs`)
// -----------------------------------------------------------------------------

fn step_dynamodb(ctx: &mut ExecCtx<'_>, d: &DynamodbStep) -> (StepOutcome, Value, Value, Value) {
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

fn step_sqs(ctx: &mut ExecCtx<'_>, s: &SqsStep) -> (StepOutcome, Value, Value, Value) {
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

fn step_chaos(ctx: &mut ExecCtx<'_>, c: &ChaosStep) -> (StepOutcome, Value, Value, Value) {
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

fn step_clock(ctx: &mut ExecCtx<'_>, c: &ClockStep) -> (StepOutcome, Value, Value, Value) {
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

fn resolve_persona_headers(ctx: &mut ExecCtx<'_>, name: &str) -> Result<Vec<(String, String)>> {
    if let Some(cached) = ctx.persona_headers.get(name) {
        return Ok(cached.clone());
    }
    let Some(persona) = ctx.config.personas.get(name) else {
        bail!("persona '{name}' is not declared in anabasis.yaml");
    };

    let headers = match &persona.auth {
        PersonaAuth::StaticHeader { header, value } => {
            ctx.record_secret(value.clone());
            vec![(header.to_ascii_lowercase(), value.clone())]
        }
        PersonaAuth::Bearer { token } => {
            let full = format!("Bearer {token}");
            ctx.record_secret(token.clone());
            ctx.record_secret(full.clone());
            vec![("authorization".to_string(), full)]
        }
        PersonaAuth::Basic { username, password } => {
            let encoded = base64_encode(format!("{username}:{password}").as_bytes());
            let full = format!("Basic {encoded}");
            ctx.record_secret(password.clone());
            ctx.record_secret(encoded);
            ctx.record_secret(full.clone());
            vec![("authorization".to_string(), full)]
        }
        PersonaAuth::Script {
            command,
            header,
            prefix,
        } => {
            let output = run_shell_command(command, &ctx.target.root_dir, &BTreeMap::new())
                .with_context(|| format!("persona '{name}' script failed"))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                bail!(
                    "persona '{name}' script exited with {}: {}",
                    output.status,
                    redact::redact_text(stderr.trim())
                );
            }
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if stdout.is_empty() {
                bail!("persona '{name}' script returned empty stdout");
            }
            if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&stdout)
                && let Some(Value::Object(hdrs)) = obj.get("headers")
            {
                let mut parsed = Vec::with_capacity(hdrs.len());
                for (k, v) in hdrs {
                    let val = v.as_str().ok_or_else(|| {
                        anyhow::anyhow!("persona '{name}' script header '{k}' must be a string")
                    })?;
                    ctx.record_secret(val.to_string());
                    parsed.push((k.to_ascii_lowercase(), val.to_string()));
                }
                if parsed.is_empty() {
                    bail!("persona '{name}' script returned empty headers map");
                }
                parsed
            } else {
                let full = format!("{prefix}{stdout}");
                ctx.record_secret(stdout);
                ctx.record_secret(full.clone());
                vec![(header.to_ascii_lowercase(), full)]
            }
        }
        PersonaAuth::HttpLogin {
            service,
            method,
            path,
            headers: login_headers,
            body,
            credentials_file,
            token_path,
            header,
            prefix,
            expect_status,
        } => {
            let fixtures = match credentials_file {
                Some(rel) => Some(load_credentials_file(ctx.target, rel)?),
                None => None,
            };

            let target_svc = service
                .as_deref()
                .or(persona.service.as_deref())
                .or_else(|| {
                    (ctx.target.services.len() == 1)
                        .then(|| ctx.target.services.keys().next().map(String::as_str))
                        .flatten()
                })
                .ok_or_else(|| {
                    anyhow::anyhow!("persona '{name}': unable to determine target service")
                })?;

            let base_url = ctx
                .target
                .services
                .get(target_svc)
                .map(|s| s.base_url.trim_end_matches('/'))
                .ok_or_else(|| {
                    anyhow::anyhow!("persona '{name}': service '{target_svc}' is not active")
                })?;

            let mut fixture_secrets = Vec::new();
            let resolved_path =
                interpolate_fixtures_str(path, fixtures.as_ref(), &mut fixture_secrets)?;
            let resolved_body = body
                .as_ref()
                .map(|b| interpolate_fixtures_json(b, fixtures.as_ref(), &mut fixture_secrets))
                .transpose()?;
            let mut resolved_headers = Vec::with_capacity(login_headers.len());
            for (hk, hv) in login_headers {
                let val = interpolate_fixtures_str(hv, fixtures.as_ref(), &mut fixture_secrets)?;
                resolved_headers.push((hk.clone(), val));
            }
            for s in fixture_secrets {
                ctx.record_secret(s);
            }

            if ctx.config.http_delay_ms > 0 {
                sleep(Duration::from_millis(ctx.config.http_delay_ms));
            }

            let url = format!("{base_url}{resolved_path}");
            let mut req = ctx.agent.request(method_name(*method), &url);
            for (hk, hv) in &resolved_headers {
                req = req.set(hk, hv);
            }
            let response = match &resolved_body {
                Some(val) => req.send_json(val),
                None => req.call(),
            };
            let response = match response {
                Ok(r) | Err(ureq::Error::Status(_, r)) => r,
                Err(e) => bail!("login request to {url} failed: {e}"),
            };
            let status = response.status();
            let text = response
                .into_string()
                .context("failed to read login response body")?;
            if status != *expect_status {
                bail!(
                    "{resolved_path} returned status {status} (expected {expect_status}): {}",
                    redact::redact_text(&text)
                );
            }
            let json_body: Value =
                serde_json::from_str(&text).context("login response was not valid JSON")?;
            let token = lookup(&json_body, token_path)
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    anyhow::anyhow!("login response missing string token at '{token_path}'")
                })?
                .to_string();
            let full = format!("{prefix}{token}");
            ctx.record_secret(token);
            ctx.record_secret(full.clone());
            vec![(header.to_ascii_lowercase(), full)]
        }
    };

    ctx.persona_headers
        .insert(name.to_string(), headers.clone());
    Ok(headers)
}

fn load_credentials_file(target: &RunTarget, rel: &str) -> Result<Value> {
    let p = Path::new(rel);
    if p.is_absolute() || p.components().any(|c| matches!(c, Component::ParentDir)) {
        bail!("credentials_file '{rel}' must be a relative path without '..'");
    }
    for root in [&target.root_dir, &target.config_dir] {
        let candidate = root.join(p);
        if candidate.exists() {
            let root_real = root.canonicalize()?;
            let real = candidate.canonicalize()?;
            if !real.starts_with(&root_real) {
                bail!("credentials_file '{rel}' resolves outside project root");
            }
            let raw = std::fs::read_to_string(&real)
                .with_context(|| format!("failed to read credentials_file {}", real.display()))?;
            return serde_json::from_str(&raw)
                .with_context(|| format!("invalid JSON in credentials_file {}", real.display()));
        }
    }
    bail!("credentials_file '{rel}' not found")
}

fn interpolate_fixtures_str(
    input: &str,
    fixtures: Option<&Value>,
    collected_secrets: &mut Vec<String>,
) -> Result<String> {
    if !input.contains("{{fixtures.") {
        return Ok(input.to_string());
    }
    let Some(root) = fixtures else {
        bail!("'{{{{fixtures.*}}}}' used without credentials_file configured");
    };
    let mut missing = None;
    let replaced = FIXTURE_PLACEHOLDER.replace_all(input, |caps: &regex::Captures<'_>| {
        let path = &caps[1];
        match lookup(root, path) {
            Some(Value::String(s)) => {
                if path.split('.').any(is_secret_field) {
                    collected_secrets.push(s.clone());
                }
                s.clone()
            }
            Some(Value::Null) | None => {
                missing.get_or_insert_with(|| path.to_string());
                String::new()
            }
            Some(other) => other.to_string(),
        }
    });
    if let Some(path) = missing {
        bail!("credentials_file missing value at 'fixtures.{path}'");
    }
    Ok(replaced.into_owned())
}

fn interpolate_fixtures_json(
    value: &Value,
    fixtures: Option<&Value>,
    collected_secrets: &mut Vec<String>,
) -> Result<Value> {
    Ok(match value {
        Value::String(s) => {
            Value::String(interpolate_fixtures_str(s, fixtures, collected_secrets)?)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|v| interpolate_fixtures_json(v, fixtures, collected_secrets))
                .collect::<Result<_>>()?,
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    Ok((
                        k.clone(),
                        interpolate_fixtures_json(v, fixtures, collected_secrets)?,
                    ))
                })
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

// -----------------------------------------------------------------------------
// Formal observation probe capture (bridge for Slice 4 `formal.rs`)
// -----------------------------------------------------------------------------

fn capture_observation(
    ctx: &mut ExecCtx<'_>,
    step_index: usize,
    step_name: &str,
    observe: &ObserveSpec,
    step_output: Value,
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
        probe_outputs,
        vars: ctx.vars.clone(),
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
            let resp = send_http(&ctx.agent, &prepared).map_err(|e| anyhow::anyhow!("{e}"))?;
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

// -----------------------------------------------------------------------------
// Multipart, Base64, SRI Integrity
// -----------------------------------------------------------------------------

fn random_hex_32() -> String {
    let mut parts = [0u64; 2];
    let counter = BOUNDARY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    for (i, slot) in parts.iter_mut().enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(counter);
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        h.write_usize(i);
        *slot = h.finish();
    }
    format!("{:016x}{:016x}", parts[0], parts[1])
}

fn build_multipart(ctx: &ExecCtx<'_>, parts: &[MultipartPart]) -> Result<(String, Vec<u8>, Value)> {
    let boundary = format!("anabasis-{}", random_hex_32());
    let mut payload = Vec::new();
    let mut evidence = Vec::with_capacity(parts.len());

    for part in parts {
        let (bytes, is_file) = match (&part.value, &part.content, &part.content_base64, &part.file)
        {
            (Some(v), None, None, None) => (interpolate(v, &ctx.vars)?.into_bytes(), false),
            (None, Some(c), None, None) => (interpolate(c, &ctx.vars)?.into_bytes(), true),
            (None, None, Some(b64), None) => (base64_decode(b64)?, true),
            (None, None, None, Some(rel)) => (read_multipart_file(ctx.target, rel)?, true),
            _ => bail!(
                "multipart field '{}' must specify exactly one source",
                part.field
            ),
        };

        if bytes
            .windows(boundary.len())
            .any(|w| w == boundary.as_bytes())
        {
            bail!(
                "multipart field '{}' collided with generated boundary",
                part.field
            );
        }

        payload.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        if is_file {
            let filename = part
                .filename
                .as_deref()
                .or_else(|| {
                    part.file
                        .as_deref()
                        .and_then(|f| Path::new(f).file_name().and_then(|n| n.to_str()))
                })
                .unwrap_or(&part.field);
            let content_type = part
                .content_type
                .as_deref()
                .unwrap_or("application/octet-stream");
            payload.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\nContent-Type: {}\r\n\r\n",
                    part.field, filename, content_type
                )
                .as_bytes(),
            );
            evidence.push(json!({
                "field": part.field,
                "file": part.file,
                "filename": filename,
                "content_type": content_type,
                "bytes": bytes.len(),
            }));
        } else {
            payload.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                    part.field
                )
                .as_bytes(),
            );
            let display_val = if is_secret_field(&part.field) {
                REDACTED.to_string()
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            evidence.push(json!({
                "field": part.field,
                "value": display_val,
            }));
        }
        payload.extend_from_slice(&bytes);
        payload.extend_from_slice(b"\r\n");
    }

    payload.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    Ok((
        format!("multipart/form-data; boundary={boundary}"),
        payload,
        Value::Array(evidence),
    ))
}

fn read_multipart_file(target: &RunTarget, relative: &str) -> Result<Vec<u8>> {
    let root = target.root_dir.canonicalize().with_context(|| {
        format!(
            "failed to canonicalize root_dir {}",
            target.root_dir.display()
        )
    })?;
    let declared = root.join(relative);
    let sym_meta = std::fs::symlink_metadata(&declared)
        .with_context(|| format!("multipart file '{relative}' does not exist"))?;
    if sym_meta.file_type().is_symlink() {
        bail!("multipart file '{relative}' cannot be a symlink");
    }
    let real = declared.canonicalize()?;
    let Ok(inside) = real.strip_prefix(&root) else {
        bail!("multipart file '{relative}' resolves outside root directory");
    };
    let inside_str = inside
        .to_str()
        .context("multipart file path is not valid UTF-8")?
        .replace('\\', "/");
    if inside_str.split('/').any(|seg| seg.starts_with('.')) {
        bail!("multipart file '{relative}' lies under a hidden path component ({inside_str})");
    }
    let meta = std::fs::metadata(&real)?;
    if !meta.is_file() {
        bail!("multipart file '{relative}' is not a regular file");
    }
    if target.require_git_tracked_files {
        let status = Command::new("git")
            .arg("-C")
            .arg(&root)
            .args(["ls-files", "--error-unmatch", "--", &inside_str])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .context("failed to run git ls-files")?;
        if !status.success() {
            bail!("multipart file '{inside_str}' is not tracked by git");
        }
    }
    if meta.len() > MAX_MULTIPART_FILE_BYTES {
        bail!(
            "multipart file '{relative}' has {} bytes (max {MAX_MULTIPART_FILE_BYTES})",
            meta.len()
        );
    }
    Ok(std::fs::read(&real)?)
}

/// Standard RFC 4648 base64 encoder (with `=` padding).
pub fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Standard RFC 4648 base64 decoder (ignores ASCII whitespace, enforces max decoded bytes).
pub fn base64_decode(input: &str) -> Result<Vec<u8>> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !cleaned.len().is_multiple_of(4) {
        bail!("invalid base64 length");
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some(u32::from(b - b'A')),
            b'a'..=b'z' => Some(u32::from(b - b'a' + 26)),
            b'0'..=b'9' => Some(u32::from(b - b'0' + 52)),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for (idx, chunk) in cleaned.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (idx + 1) * 4 == cleaned.len();
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 || (pad > 0 && !is_last) {
            bail!("invalid base64 padding");
        }
        let c0 = val(chunk[0]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
        let c1 = val(chunk[1]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?;
        let c2 = if pad == 2 {
            0
        } else {
            val(chunk[2]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?
        };
        let c3 = if pad >= 1 {
            0
        } else {
            val(chunk[3]).ok_or_else(|| anyhow::anyhow!("invalid base64 character"))?
        };
        let n = (c0 << 18) | (c1 << 12) | (c2 << 6) | c3;
        out.push(((n >> 16) & 0xff) as u8);
        if pad < 2 {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if pad == 0 {
            out.push((n & 0xff) as u8);
        }
        if out.len() > MAX_BASE64_DECODED_BYTES {
            bail!("decoded base64 exceeds {MAX_BASE64_DECODED_BYTES} bytes");
        }
    }
    Ok(out)
}

/// Computes Subresource Integrity (`<alg>-<base64>`) over raw bytes.
pub fn sri_digest(alg: SriAlgorithm, bytes: &[u8]) -> String {
    use sha2::Digest;
    let (prefix, digest): (&str, Vec<u8>) = match alg {
        SriAlgorithm::Sha256 => ("sha256", sha2::Sha256::digest(bytes).to_vec()),
        SriAlgorithm::Sha384 => ("sha384", sha2::Sha384::digest(bytes).to_vec()),
        SriAlgorithm::Sha512 => ("sha512", sha2::Sha512::digest(bytes).to_vec()),
    };
    format!("{prefix}-{}", base64_encode(&digest))
}

/// Validates a concrete SRI string (`sha256-...`, `sha384-...`, `sha512-...`)
/// and returns its algorithm if valid.
pub fn parse_sri(s: &str) -> Option<SriAlgorithm> {
    let (alg_str, b64) = s.split_once('-')?;
    let (alg, expected_len, expected_bytes) = match alg_str {
        "sha256" => (SriAlgorithm::Sha256, 44, 32),
        "sha384" => (SriAlgorithm::Sha384, 64, 48),
        "sha512" => (SriAlgorithm::Sha512, 88, 64),
        _ => return None,
    };
    if b64.len() != expected_len || b64.bytes().any(|b| b.is_ascii_whitespace()) {
        return None;
    }
    let decoded = base64_decode(b64).ok()?;
    (decoded.len() == expected_bytes).then_some(alg)
}

// -----------------------------------------------------------------------------
// Level 1 Plug-and-Play Lifecycle (`anabasis run`)
// -----------------------------------------------------------------------------

struct ManagedServiceHandle {
    child: Child,
    stop_cmd: Option<String>,
    cwd: PathBuf,
    pid_file: Option<PathBuf>,
}

struct ManagedServices {
    handles: Vec<ManagedServiceHandle>,
}

impl Drop for ManagedServices {
    fn drop(&mut self) {
        for handle in self.handles.iter_mut().rev() {
            if let Some(stop_cmd) = &handle.stop_cmd {
                let _ = run_shell_command(stop_cmd, &handle.cwd, &BTreeMap::new());
            }
            let _ = handle.child.kill();
            let _ = handle.child.wait();
            if let Some(pid_file) = &handle.pid_file {
                let _ = std::fs::remove_file(pid_file);
            }
        }
    }
}

/// Executes a full Level 1 run:
/// 1. Resolves required services, Redis endpoint, and Postgres DSN.
/// 2. Starts fake providers (`RunningProviders` RAII guard).
/// 3. Starts any managed services (`ServiceConfig.start` + healthcheck/port wait, `ManagedServices` RAII guard).
/// 4. Optionally flushes Redis (`flush_on_reset`) and runs `ProjectConfig.reset`.
/// 5. Calls [`execute`] and tears down managed services & fake providers automatically.
pub fn run_level1(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    config_dir: &Path,
    out_dir: Option<&Path>,
    skip_formal: bool,
) -> Result<RunResult> {
    run_level1_with_spec_dir(spec, config, config_dir, None, out_dir, skip_formal)
}

/// Like [`run_level1`], also passing the spec YAML directory for `formal:` search roots.
pub fn run_level1_with_spec_dir(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    config_dir: &Path,
    spec_dir: Option<&Path>,
    out_dir: Option<&Path>,
    skip_formal: bool,
) -> Result<RunResult> {
    let abs_config_dir = crate::lifecycle::absolutize_path(config_dir)?;
    let workdir =
        crate::lifecycle::absolutize_path(&resolve_under(&abs_config_dir, &config.workdir))?;
    run_level1_full(
        spec,
        config,
        &abs_config_dir,
        &workdir,
        spec_dir,
        out_dir,
        skip_formal,
        None,
    )
}

/// Full Level 1 entrypoint accepting an explicit workdir and optional suite-scoped
/// containers to reuse across specs.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_level1_full(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    config_dir: &Path,
    workdir: &Path,
    spec_dir: Option<&Path>,
    out_dir: Option<&Path>,
    skip_formal: bool,
    reused_containers: Option<&RunningContainers>,
) -> Result<RunResult> {
    let config_dir_buf = crate::lifecycle::absolutize_path(config_dir)?;
    let config_dir = config_dir_buf.as_path();
    let workdir = crate::lifecycle::absolutize_path(workdir)?;

    let evidence_dir = match out_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create evidence dir {}", dir.display()))?;
            dir.to_path_buf()
        }
        None => crate::lifecycle::create_unique_dir(
            &workdir.join("evidence"),
            &format!("run-{}-{}", crate::lifecycle::utc_timestamp(), spec.id),
        )?,
    };

    let required_services = infer_required_services(spec, config);
    let slot_ctx = SlotContext::new(config, 0, "", workdir.clone(), config_dir.to_path_buf())?;

    // 0. Start managed isolated containers / compose (if configured), reusing any
    // suite-scoped containers owned by the caller's worker.
    let running_containers =
        match RunningContainers::start_for_run(config, &slot_ctx, config_dir, reused_containers) {
            Ok(c) => c,
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("containers startup: {e:#}"),
                ));
            }
        };

    let resolved_aws = match &config.aws {
        Some(aws_cfg) => match ResolvedAwsConfig::resolve(aws_cfg, &slot_ctx, &config.env_guard) {
            Ok(resolved) => Some(resolved),
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("aws config: {e:#}"),
                ));
            }
        },
        None => None,
    };
    let runtime_templates = slot_ctx.runtime_templates(resolved_aws.as_ref());

    let database_url = config
        .database
        .as_ref()
        .map(resolve_database_url)
        .transpose()?;
    let redis_endpoint = config
        .redis
        .as_ref()
        .map(resolve_redis_endpoint)
        .transpose()?;

    // 1. Start fake providers and built-in chaos providers (before services so env_vars inject).
    let pids_dir = workdir.join("pids/providers");
    let running_providers: Option<RunningProviders> = if spec.requires.providers.is_empty() {
        None
    } else {
        match provider::start_providers(
            &spec.requires.providers,
            &config.providers,
            &config.env_guard,
            config.providers.port_base,
            &[config_dir],
            &pids_dir,
            &evidence_dir,
        ) {
            Ok(p) => Some(p),
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("providers: {e:#}"),
                ));
            }
        }
    };

    let merged_chaos =
        chaos::merge_chaos_configs(&config.chaos_providers, &spec.requires.chaos_providers);
    let running_chaos: Option<RunningChaosProviders> = if merged_chaos.is_empty() {
        None
    } else {
        match chaos::start_chaos_providers(
            &merged_chaos,
            &config.env_guard,
            Ok,
            Some(&evidence_dir),
        ) {
            Ok(c) => Some(c),
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("chaos providers: {e:#}"),
                ));
            }
        }
    };

    let mut provider_env = running_providers
        .as_ref()
        .map(RunningProviders::env_vars)
        .unwrap_or_default();
    if let Some(chaos) = &running_chaos {
        provider_env.extend(chaos.env_vars());
    }
    let provider_records = running_providers
        .as_ref()
        .map(|p| p.records.clone())
        .unwrap_or_default();

    // 2. Start managed services (or verify already-running services).
    let mut managed = ManagedServices {
        handles: Vec::new(),
    };
    let mut resolved_services = BTreeMap::new();

    for svc_name in &required_services {
        let Some(svc_cfg) = config.services.get(svc_name) else {
            return Ok(early_inconclusive(
                spec,
                &evidence_dir,
                format!("unknown service '{svc_name}'"),
            ));
        };
        let base_url = match resolve_service_url(svc_name, svc_cfg) {
            Ok(u) => u,
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("service '{svc_name}': {e:#}"),
                ));
            }
        };
        let log_file = svc_cfg
            .log_file
            .as_deref()
            .map(|p| resolve_under(config_dir, p));
        let pid_file = svc_cfg
            .pid_file
            .as_deref()
            .map(|p| resolve_under(config_dir, p));

        let mut pid = None;
        if let Some(start_cmd) = &svc_cfg.start {
            match start_managed_service(
                svc_name,
                svc_cfg,
                start_cmd,
                &base_url,
                log_file.as_deref(),
                pid_file.as_deref(),
                config_dir,
                &evidence_dir,
                config,
                spec,
                &provider_env,
            ) {
                Ok(handle) => {
                    pid = Some(handle.child.id());
                    managed.handles.push(handle);
                }
                Err(e) => {
                    return Ok(early_inconclusive(
                        spec,
                        &evidence_dir,
                        format!("service '{svc_name}' startup: {e:#}"),
                    ));
                }
            }
        } else if let Some(hc) = &svc_cfg.healthcheck
            && let Err(e) = wait_for_healthcheck(&base_url, hc, None)
        {
            return Ok(early_inconclusive(
                spec,
                &evidence_dir,
                format!("service '{svc_name}' healthcheck: {e:#}"),
            ));
        }

        resolved_services.insert(
            svc_name.clone(),
            ResolvedService {
                name: svc_name.clone(),
                base_url,
                log_file,
                pid_file,
                pid,
            },
        );
    }

    // 3. Optional Redis FLUSHALL on reset.
    if let (Some(redis_cfg), Some(ep)) = (&config.redis, &redis_endpoint)
        && redis_cfg.flush_on_reset
        && let Err(e) = ep.flushall()
    {
        return Ok(early_inconclusive(
            spec,
            &evidence_dir,
            format!("redis flush_on_reset: {e:#}"),
        ));
    }

    // 4. Optional Level 1 reset command.
    if let Some(reset_cmd) = &config.reset {
        let mut reset_env = BTreeMap::new();
        if let Some(db_url) = &database_url {
            reset_env.insert("DATABASE_URL".to_string(), db_url.clone());
        }
        if let Some(redis_cfg) = &config.redis
            && let Some(r_url) = &redis_cfg.url
        {
            reset_env.insert("REDIS_URL".to_string(), r_url.clone());
        }
        match run_shell_command(reset_cmd, config_dir, &reset_env) {
            Ok(out) if out.status.success() => {}
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!(
                        "reset command exited with {}: {}",
                        out.status,
                        redact::redact_text(stderr.trim())
                    ),
                ));
            }
            Err(e) => {
                return Ok(early_inconclusive(
                    spec,
                    &evidence_dir,
                    format!("reset command failed: {e:#}"),
                ));
            }
        }
    }

    if let Some(chaos) = &running_chaos {
        let svc_urls: BTreeMap<String, String> = resolved_services
            .iter()
            .map(|(k, v)| (k.clone(), v.base_url.clone()))
            .collect();
        chaos.set_service_urls(&svc_urls);
    }

    let mut applied_env = spec.requires.env.clone();
    applied_env.extend(provider_env);

    let chaos_handles = running_chaos
        .as_ref()
        .map(RunningChaosProviders::handles)
        .unwrap_or_default();

    let target = RunTarget {
        root_dir: config_dir.to_path_buf(),
        config_dir: config_dir.to_path_buf(),
        spec_dir: spec_dir.map(Path::to_path_buf),
        services: resolved_services,
        database_url,
        redis: redis_endpoint,
        aws: resolved_aws,
        runtime_templates,
        providers: provider_records,
        chaos_providers: chaos_handles,
        applied_flags: spec.requires.flags.clone(),
        applied_env,
        sha: None,
        slot: 0,
        require_git_tracked_files: config_dir.join(".git").exists(),
        skip_formal,
    };

    let result = execute(spec, config, &target, &evidence_dir);
    drop(managed);
    drop(running_containers);
    drop(running_providers);
    drop(running_chaos);
    result
}

fn early_inconclusive(spec: &ReproductionSpec, evidence_dir: &Path, reason: String) -> RunResult {
    early_inconclusive_stage(spec, evidence_dir, "level 1 startup", reason)
}

pub(crate) fn early_inconclusive_stage(
    spec: &ReproductionSpec,
    evidence_dir: &Path,
    stage: &str,
    reason: String,
) -> RunResult {
    let steps_file = evidence_dir.join("steps.jsonl");
    if let Ok(mut writer) = EvidenceWriter::create(&steps_file) {
        let _ = write_evidence(
            &mut writer,
            &EvidenceLine {
                step: 0,
                kind: "lifecycle",
                name: stage,
                role: Role::Setup,
                sent: Value::Null,
                received: Value::Null,
                duration_ms: 0,
                verdict: "error",
                detail: &reason,
            },
            &[],
        );
        let _ = writer.rewrite(&[]);
    }
    RunResult {
        spec_id: spec.id.clone(),
        outcome: Outcome::Inconclusive,
        summary: append_forged_ip_notice(spec, reason),
        evidence_dir: evidence_dir.to_path_buf(),
        steps_dir: evidence_dir.to_path_buf(),
        steps_file,
        duration_ms: 0,
        proofs: BTreeMap::new(),
        forged_ip: spec.requires.forge_origin_ip,
        formal: None,
        replay: None,
        formal_report: None,
        observations: Vec::new(),
        secrets: Vec::new(),
    }
    .redacted()
}

pub(crate) fn infer_required_services(
    spec: &ReproductionSpec,
    config: &ProjectConfig,
) -> Vec<String> {
    if !spec.requires.services.is_empty() {
        return spec.requires.services.clone();
    }
    fn collect_persona(persona_name: &str, config: &ProjectConfig, set: &mut BTreeSet<String>) {
        if let Some(p) = config.personas.get(persona_name) {
            if let Some(svc) = &p.service {
                set.insert(svc.clone());
            }
            if let PersonaAuth::HttpLogin {
                service: Some(svc), ..
            } = &p.auth
            {
                set.insert(svc.clone());
            }
        }
    }
    fn collect_step(step: &Step, config: &ProjectConfig, set: &mut BTreeSet<String>) {
        match step {
            Step::Http(h) => {
                if let Some(svc) = &h.service {
                    set.insert(svc.clone());
                }
                if let Some(p) = &h.persona {
                    collect_persona(p, config, set);
                }
            }
            Step::HttpConcurrent(s) => {
                for r in &s.requests {
                    if let Some(svc) = &r.service {
                        set.insert(svc.clone());
                    }
                    if let Some(p) = &r.persona {
                        collect_persona(p, config, set);
                    }
                }
            }
            Step::Log(l) => {
                set.insert(l.service.clone());
            }
            Step::Chaos(c) => {
                let mut svcs = Vec::new();
                if let Some(f) = &c.fault {
                    f.collect_callback_services(&mut svcs);
                }
                if let Some(cb) = &c.callback {
                    svcs.push(cb.service.clone());
                }
                for cb in &c.callbacks {
                    svcs.push(cb.service.clone());
                }
                for s in svcs {
                    set.insert(s);
                }
            }
            Step::Clock(_) => {
                if let Some(clock) = &config.clock
                    && let Some(svc) = &clock.service
                {
                    set.insert(svc.clone());
                }
            }
            Step::WaitUntil(w) => collect_step(&w.step, config, set),
            _ => {}
        }
    }

    let mut set = BTreeSet::new();
    for step in &spec.steps {
        collect_step(step, config, &mut set);
    }
    if let Some(formal) = &spec.formal {
        for probe in formal.probes.values() {
            if let FormalProbe::Http {
                service, persona, ..
            } = probe
            {
                set.insert(service.clone());
                if let Some(p) = persona {
                    collect_persona(p, config, &mut set);
                }
            }
        }
    }
    if set.is_empty() {
        config.services.keys().cloned().collect()
    } else {
        set.into_iter().collect()
    }
}

fn resolve_under(base: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

fn resolve_service_url(name: &str, svc: &ServiceConfig) -> Result<String> {
    if let Some(url) = &svc.url {
        return Ok(url.trim_end_matches('/').to_string());
    }
    if let Some(port) = svc.port {
        return Ok(format!("http://127.0.0.1:{port}"));
    }
    bail!("service '{name}' has neither url nor port configured")
}

fn resolve_database_url(db: &DatabaseConfig) -> Result<String> {
    if let Some(url) = &db.url {
        return Ok(url.clone());
    }
    let port = db
        .port
        .ok_or_else(|| anyhow::anyhow!("database requires url or port"))?;
    let dbname = db
        .database
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("database requires url or database name"))?;
    let mut dsn = format!(
        "host={} port={port} dbname={dbname} connect_timeout=5",
        db.host
    );
    if let Some(role) = &db.role {
        dsn.push_str(&format!(" user={} password={}", role.name, role.password));
    }
    Ok(dsn)
}

/// Resolves a [`RedisConfig`] into a loopback [`RedisEndpoint`].
pub fn resolve_redis_endpoint(cfg: &RedisConfig) -> Result<RedisEndpoint> {
    if let Some(url) = &cfg.url {
        let rest = url
            .strip_prefix("redis://")
            .ok_or_else(|| anyhow::anyhow!("redis.url must use redis:// scheme"))?;
        let before_path = rest.split(['/', '?', '#']).next().unwrap_or("");
        let (password, authority) = match before_path.rsplit_once('@') {
            Some((userinfo, host_port)) => {
                let pw = userinfo
                    .split_once(':')
                    .map(|(_, p)| p)
                    .unwrap_or(userinfo)
                    .to_string();
                (Some(pw).filter(|s| !s.is_empty()), host_port)
            }
            None => (cfg.password.clone(), before_path),
        };
        let (host, port) = parse_host_port(authority, 6379)?;
        return RedisEndpoint::new(host, port, password);
    }
    let port = cfg
        .port
        .ok_or_else(|| anyhow::anyhow!("redis requires url or port"))?;
    RedisEndpoint::new(&cfg.host, port, cfg.password.clone())
}

fn parse_host_port(authority: &str, default_port: u16) -> Result<(&str, u16)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| anyhow::anyhow!("malformed IPv6 authority '{authority}'"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p
                .parse::<u16>()
                .with_context(|| format!("invalid port '{p}' in '{authority}'"))?,
            None if after.is_empty() => default_port,
            None => bail!("malformed authority '{authority}'"),
        };
        return Ok((host, port));
    }
    match authority.split_once(':') {
        Some((host, p)) => {
            let port = p
                .parse::<u16>()
                .with_context(|| format!("invalid port '{p}' in '{authority}'"))?;
            Ok((host, port))
        }
        None => Ok((authority, default_port)),
    }
}

fn parse_url_port(url: &str) -> Option<u16> {
    let rest = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))?;
    let authority = rest.split('/').next()?;
    let default = if url.starts_with("https://") { 443 } else { 80 };
    parse_host_port(authority, default).ok().map(|(_, p)| p)
}

#[allow(clippy::too_many_arguments)]
fn start_managed_service(
    name: &str,
    svc: &ServiceConfig,
    start_cmd: &str,
    base_url: &str,
    log_file: Option<&Path>,
    pid_file: Option<&Path>,
    config_dir: &Path,
    evidence_dir: &Path,
    config: &ProjectConfig,
    spec: &ReproductionSpec,
    provider_env: &BTreeMap<String, String>,
) -> Result<ManagedServiceHandle> {
    let port_to_check = svc.port.or_else(|| parse_url_port(base_url));
    if let Some(port) = port_to_check
        && provider::is_port_busy(port)
    {
        bail!("service '{name}' loopback port 127.0.0.1:{port} is already in use before start");
    }

    let cwd = svc
        .cwd
        .as_deref()
        .map(|p| resolve_under(config_dir, p))
        .unwrap_or_else(|| config_dir.to_path_buf());

    let effective_log = log_file
        .map(Path::to_path_buf)
        .unwrap_or_else(|| evidence_dir.join(format!("service-{name}.log")));
    if let Some(parent) = effective_log.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Truncate log so `log` steps see only output from this run.
    let log_out = std::fs::File::create(&effective_log)
        .with_context(|| format!("failed to create service log {}", effective_log.display()))?;
    let log_err = log_out.try_clone()?;

    let mut env = env_guard::dead_proxy_env(&config.env_guard);
    if let Some(port) = svc.port {
        env.insert("PORT".to_string(), port.to_string());
    }
    for (k, v) in &svc.env {
        let rendered = match svc.port {
            Some(port) => v.replace("{{port}}", &port.to_string()),
            None => v.clone(),
        };
        env.insert(k.clone(), rendered);
    }
    for (k, v) in &spec.requires.flags {
        env.insert(k.clone(), v.clone());
    }
    for (k, v) in &spec.requires.env {
        env.insert(k.clone(), v.clone());
    }
    for (k, v) in provider_env {
        env.insert(k.clone(), v.clone());
    }

    let mut cmd = build_shell_command(start_cmd, true);
    cmd.current_dir(&cwd)
        .envs(&env)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_out))
        .stderr(Stdio::from(log_err));

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn start command for service '{name}'"))?;

    if let Some(pf) = pid_file {
        if let Some(parent) = pf.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let _ = std::fs::write(pf, child.id().to_string());
    }

    let ready = if let Some(hc) = &svc.healthcheck {
        wait_for_healthcheck(base_url, hc, Some(&mut child))
    } else if let Some(port) = svc.port.or_else(|| parse_url_port(base_url)) {
        wait_for_tcp_port(port, Duration::from_secs(30), &mut child)
    } else {
        Ok(())
    };

    if let Err(e) = ready {
        let _ = child.kill();
        let _ = child.wait();
        let tail = std::fs::read_to_string(&effective_log).unwrap_or_default();
        let trimmed = tail.trim();
        if trimmed.is_empty() {
            return Err(e);
        }
        return Err(e.context(format!(
            "service log output: {}",
            redact::redact_text(trimmed)
        )));
    }

    Ok(ManagedServiceHandle {
        child,
        stop_cmd: svc.stop.clone(),
        cwd,
        pid_file: pid_file.map(Path::to_path_buf),
    })
}

pub(crate) fn wait_for_healthcheck(
    base_url: &str,
    hc: &crate::config::HealthcheckConfig,
    mut child: Option<&mut Child>,
) -> Result<()> {
    let url = format!("{}{}", base_url.trim_end_matches('/'), hc.path);
    let timeout = Duration::from_secs(hc.timeout_s);
    let interval = Duration::from_millis(hc.interval_ms);
    let start = Instant::now();
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(5))
        .redirects(0)
        .build();

    loop {
        if let Some(ch) = child.as_deref_mut()
            && let Some(status) = ch.try_wait()?
        {
            bail!("service exited with {status} before healthcheck {url} succeeded");
        }
        match agent.get(&url).call() {
            Ok(resp) if resp.status() == hc.status => return Ok(()),
            Err(ureq::Error::Status(status, _)) if status == hc.status => return Ok(()),
            _ => {}
        }
        if start.elapsed() >= timeout {
            bail!(
                "healthcheck {url} did not return status {} within {}s",
                hc.status,
                hc.timeout_s
            );
        }
        sleep(interval.min(timeout - start.elapsed()));
    }
}

fn wait_for_tcp_port(port: u16, timeout: Duration, child: &mut Child) -> Result<()> {
    let start = Instant::now();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    loop {
        if let Some(status) = child.try_wait()? {
            bail!("service exited with {status} before listening on 127.0.0.1:{port}");
        }
        if TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
            return Ok(());
        }
        if start.elapsed() >= timeout {
            bail!(
                "service did not listen on 127.0.0.1:{port} within {}s",
                timeout.as_secs()
            );
        }
        sleep(Duration::from_millis(100));
    }
}

pub(crate) fn build_shell_command(command: &str, prefer_exec: bool) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        let script = if prefer_exec && can_prepend_exec(command) {
            format!("exec {command}")
        } else {
            command.to_string()
        };
        cmd.arg("-c").arg(script);
        cmd
    }
    #[cfg(windows)]
    {
        let _ = prefer_exec;
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
}

#[cfg(unix)]
fn can_prepend_exec(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() || trimmed.starts_with("exec ") {
        return false;
    }
    let first_tok = trimmed.split_whitespace().next().unwrap_or("");
    if first_tok.contains('=') {
        return false;
    }
    !trimmed
        .chars()
        .any(|c| matches!(c, ';' | '&' | '|' | '\n' | '(' | ')' | '`'))
        && !trimmed.contains("$(")
}

pub(crate) fn run_shell_command(
    command: &str,
    cwd: &Path,
    extra_env: &BTreeMap<String, String>,
) -> Result<std::process::Output> {
    let mut cmd = build_shell_command(command, false);
    cmd.current_dir(cwd).envs(extra_env).stdin(Stdio::null());
    cmd.output()
        .with_context(|| format!("failed to execute shell command '{command}'"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    fn start_http_sequence(responses: Vec<String>) -> (u16, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let idx = hits_clone.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                    line.clear();
                }
                let resp = &responses[idx.min(responses.len() - 1)];
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (port, hits)
    }

    fn json_http_resp(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    type RecordedReqs = Arc<std::sync::Mutex<Vec<Vec<u8>>>>;

    fn start_recording_server(delay: Duration) -> (u16, RecordedReqs, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let peak = Arc::new(AtomicUsize::new(0));
        let open = Arc::new(AtomicUsize::new(0));
        let (rec_c, peak_c) = (recorded.clone(), peak.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let (rec, pk, op) = (rec_c.clone(), peak_c.clone(), open.clone());
                std::thread::spawn(move || {
                    let cur = op.fetch_add(1, Ordering::SeqCst) + 1;
                    pk.fetch_max(cur, Ordering::SeqCst);
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut raw = Vec::new();
                    let mut content_len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                        raw.extend_from_slice(line.as_bytes());
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                    raw.extend_from_slice(&body);
                    rec.lock().unwrap().push(raw);
                    sleep(delay);
                    op.fetch_sub(1, Ordering::SeqCst);
                    let _ = stream.write_all(json_http_resp("200 OK", "{}").as_bytes());
                });
            }
        });
        (port, recorded, peak)
    }

    fn minimal_config(port: u16) -> ProjectConfig {
        ProjectConfig::parse_str(&format!(
            "services:\n  api: {{ url: http://127.0.0.1:{port} }}\n"
        ))
        .unwrap()
    }

    fn minimal_target(port: u16, root: &Path) -> RunTarget {
        RunTarget {
            root_dir: root.to_path_buf(),
            config_dir: root.to_path_buf(),
            spec_dir: None,
            services: BTreeMap::from([(
                "api".to_string(),
                ResolvedService {
                    name: "api".to_string(),
                    base_url: format!("http://127.0.0.1:{port}"),
                    log_file: None,
                    pid_file: None,
                    pid: None,
                },
            )]),
            database_url: None,
            redis: None,
            aws: None,
            runtime_templates: BTreeMap::new(),
            providers: Vec::new(),
            chaos_providers: BTreeMap::new(),
            applied_flags: BTreeMap::new(),
            applied_env: BTreeMap::new(),
            sha: None,
            slot: 0,
            require_git_tracked_files: false,
            skip_formal: false,
        }
    }

    #[test]
    fn hmac_matches_rfc_vectors_and_all_formats() {
        let key = [0x0bu8; 20];
        assert_eq!(
            compute_hmac(HmacAlgorithm::Sha256, &key, b"Hi There", BytesFormat::Hex),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            compute_hmac(HmacAlgorithm::Sha1, &key, b"Hi There", BytesFormat::Hex),
            "b617318655057264e28bc0b6fb378c8ef146be00"
        );
        assert_eq!(
            compute_hmac(HmacAlgorithm::Sha256, b"k", b"m", BytesFormat::Base64),
            "tgCQ4wUil661oICInOL8S8qVfnVvrrTffTGADKHncew="
        );
        assert_eq!(
            compute_hmac(HmacAlgorithm::Sha512, b"k", b"m", BytesFormat::Base64url),
            "lOyVhliuLS6SrnQgB5BNQ5rzpVCRVvatW9C6t0hotMu3y8gXFisR5K_1mBNBWnMOlyD8X_HRAVoffRtn-wR9hw"
        );
    }

    #[test]
    fn totp_matches_rfc_6238_and_waits_near_boundary() {
        let secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
        assert_eq!(compute_totp(secret, 59).unwrap(), "287082");
        assert_eq!(compute_totp(secret, 1_111_111_109).unwrap(), "081804");
        assert_eq!(compute_totp(secret, 1_234_567_890).unwrap(), "005924");
        assert_eq!(
            compute_totp(&secret.to_ascii_lowercase(), 59).unwrap(),
            "287082"
        );
        assert!(compute_totp("1NVALID", 59).is_err());
        assert!(compute_totp("", 59).is_err());

        let ms = Duration::from_millis;
        assert_eq!(totp_instant(ms(60_000 + 10_000)), (Duration::ZERO, 70));
        assert_eq!(totp_instant(ms(60_000 + 25_000)), (Duration::ZERO, 85));
        for offset in [25_001u64, 27_500, 29_999] {
            let (wait, instant) = totp_instant(ms(60_000 + offset));
            assert!(
                wait > Duration::ZERO && wait < ms(5_300),
                "{offset}: {wait:?}"
            );
            assert_eq!(instant, 90, "{offset}");
        }
    }

    #[test]
    fn compute_basic_hmac_totp_redacts_secrets_and_outputs() {
        let (port, recorded, _) = start_recording_server(Duration::ZERO);
        let dir = tempfile::tempdir().unwrap();
        let cfg = minimal_config(port);
        let target = minimal_target(port, dir.path());

        let spec = ReproductionSpec::parse_str(
            r#"
id: compute-redaction
title: Compute basic, hmac, and totp never leak secrets into evidence
source: unit-test
steps:
  - type: compute
    name: encode basic
    basic: { username: "qa-hook", password: "qa-super-secret-pass" }
    save: hook_auth
  - type: compute
    name: sign body
    hmac: { algorithm: sha256, secret: "qa-hmac-key", message: "payload-1", format: hex }
    save: sig
  - type: http
    name: deliver webhook
    service: api
    method: POST
    path: /hook
    headers:
      authorization: "{{hook_auth}}"
      x-signature: "{{sig}}"
    body: { sig: "{{sig}}" }
    expect:
      status: 200
"#,
        )
        .unwrap();
        spec.validate_against_config(&cfg).unwrap();

        let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
        assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);

        let sent_req = String::from_utf8(recorded.lock().unwrap()[0].clone()).unwrap();
        let expected_basic = format!("Basic {}", base64_encode(b"qa-hook:qa-super-secret-pass"));
        let expected_sig = compute_hmac(
            HmacAlgorithm::Sha256,
            b"qa-hmac-key",
            b"payload-1",
            BytesFormat::Hex,
        );
        assert!(sent_req.contains(&expected_basic), "{sent_req}");
        assert!(sent_req.contains(&expected_sig), "{sent_req}");

        let steps_txt = std::fs::read_to_string(&res.steps_file).unwrap();
        assert!(!steps_txt.contains("qa-super-secret-pass"), "{steps_txt}");
        assert!(!steps_txt.contains(&expected_basic), "{steps_txt}");
        assert!(!steps_txt.contains("qa-hmac-key"), "{steps_txt}");
        assert!(!steps_txt.contains(&expected_sig), "{steps_txt}");
    }

    #[test]
    fn sri_integrity_and_save_comparison_work() {
        const ABC_SHA384: &str =
            "sha384-ywB1P0WjXou1oD1pmsZQBycsMqsO3tFjGotgWkP/W+2AhgcroefMI1i67KE0yCWn";
        assert_eq!(sri_digest(SriAlgorithm::Sha384, b"abc"), ABC_SHA384);
        assert_eq!(
            sri_digest(SriAlgorithm::Sha256, b"abc"),
            "sha256-ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0="
        );
        assert_eq!(parse_sri(ABC_SHA384), Some(SriAlgorithm::Sha384));
        assert_eq!(parse_sri("md5-aaaa"), None);
        assert_eq!(parse_sri("sha256-short"), None);

        let raw = |body: &str| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let (port, _) = start_http_sequence(vec![raw("abc"), raw("abc"), raw("abd")]);
        let dir = tempfile::tempdir().unwrap();
        let cfg = minimal_config(port);
        let target = minimal_target(port, dir.path());

        let spec = ReproductionSpec::parse_str(
            r#"
id: sri-check
title: Save SRI and verify matching and mismatching bodies
source: unit-test
steps:
  - type: http
    name: fetch first
    role: setup
    service: api
    method: GET
    path: /bundle.js
    expect:
      status: 200
      raw:
        min_bytes: 3
        starts_with: "ab"
    save:
      bundle_sri: { integrity: sha384 }
  - type: http
    name: verify identical
    service: api
    method: GET
    path: /bundle.js
    expect:
      status: 200
      raw:
        integrity: "{{bundle_sri}}"
  - type: http
    name: detect tampered byte
    service: api
    method: GET
    path: /bundle.js
    expect:
      status: 200
      raw:
        integrity: "{{bundle_sri}}"
"#,
        )
        .unwrap();

        let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
        assert_eq!(res.outcome, Outcome::Fail, "{}", res.summary);
        assert!(
            res.summary.contains("expected body integrity"),
            "{}",
            res.summary
        );
        assert!(res.proofs.contains_key("verify identical"));
    }

    #[test]
    fn http_never_follows_redirects_and_rejects_truncated_body() {
        let (other_port, other_hits) = start_http_sequence(vec![json_http_resp("200 OK", "{}")]);
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{other_port}/evil\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let truncated =
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{}".to_string();
        let (port, _) = start_http_sequence(vec![redirect, truncated]);
        let dir = tempfile::tempdir().unwrap();
        let cfg = minimal_config(port);
        let target = minimal_target(port, dir.path());

        let spec_302 = ReproductionSpec::parse_str(
            r#"
id: no-redirect
title: Do not follow 302
source: unit-test
steps:
  - type: http
    name: expect 200
    service: api
    method: GET
    path: /r
    expect: { status: 200 }
"#,
        )
        .unwrap();
        let res = execute(&spec_302, &cfg, &target, &dir.path().join("ev1")).unwrap();
        assert_eq!(res.outcome, Outcome::Fail);
        assert_eq!(other_hits.load(Ordering::SeqCst), 0);

        let res2 = execute(&spec_302, &cfg, &target, &dir.path().join("ev2")).unwrap();
        assert_eq!(res2.outcome, Outcome::Inconclusive, "{}", res2.summary);
    }

    #[test]
    fn multipart_sends_value_content_base64_and_file_and_redacts_secrets() {
        let (port, recorded, _) = start_recording_server(Duration::ZERO);
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("assets")).unwrap();
        std::fs::write(dir.path().join("assets/doc.txt"), "tracked-file-bytes").unwrap();

        let cfg = minimal_config(port);
        let target = minimal_target(port, dir.path());

        let spec = ReproductionSpec::parse_str(
            r#"
id: multipart-test
title: Multipart upload supports all four part sources
source: unit-test
steps:
  - type: http
    name: upload
    service: api
    method: POST
    path: /upload
    multipart:
      - { field: password, value: "super-secret-form-pass" }
      - { field: kind, value: "INVOICE" }
      - { field: note, content: "hello-inline", filename: "note.txt", content_type: "text/plain" }
      - { field: png, content_base64: "iVBORw0K\nGgoA/w==", filename: "a.png", content_type: "image/png" }
      - { field: doc, file: "assets/doc.txt", content_type: "text/plain" }
    expect: { status: 200 }
"#,
        )
        .unwrap();

        let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
        assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);

        let raw = recorded.lock().unwrap()[0].clone();
        let raw_lossy = String::from_utf8_lossy(&raw);
        assert!(raw_lossy.contains("super-secret-form-pass"));
        assert!(raw_lossy.contains("INVOICE"));
        assert!(raw_lossy.contains("hello-inline"));
        assert!(raw_lossy.contains("tracked-file-bytes"));
        assert!(raw.windows(10).any(|w| w == b"\x89PNG\r\n\x1a\n\x00\xff"));

        let steps_txt = std::fs::read_to_string(&res.steps_file).unwrap();
        assert!(!steps_txt.contains("super-secret-form-pass"), "{steps_txt}");
        assert!(!steps_txt.contains("iVBOR"), "{steps_txt}");
        assert!(steps_txt.contains("INVOICE"), "{steps_txt}");
    }

    #[test]
    fn personas_support_all_five_variants_and_redact_tokens_in_evidence() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhbGljZSJ9.c2lnbmF0dXJlMTIzNDU2";
        let (port, recorded, _) = start_recording_server(Duration::ZERO);
        let (login_port, _) = start_http_sequence(vec![
            json_http_resp("200 OK", &format!("{{\"accessToken\":\"{jwt}\"}}")),
            json_http_resp("200 OK", "{\"ok\":true}"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("fixtures.json"),
            r#"{"alice":{"email":"alice@example.test","password":"qa-alice-password"}}"#,
        )
        .unwrap();

        let script_cmd = if cfg!(windows) {
            "echo qa-script-token-999"
        } else {
            "printf 'qa-script-token-999'"
        };

        let cfg = ProjectConfig::parse_str(&format!(
            r#"
services:
  auth: {{ url: "http://127.0.0.1:{login_port}" }}
  api: {{ url: "http://127.0.0.1:{port}" }}
personas:
  alice:
    service: auth
    auth:
      type: http_login
      path: /login
      credentials_file: fixtures.json
      body:
        email: "{{{{fixtures.alice.email}}}}"
        password: "{{{{fixtures.alice.password}}}}"
      token_path: accessToken
  staticP:
    service: api
    auth:
      type: static_header
      header: x-api-key
      value: qa-static-key-888
  bearerP:
    service: api
    auth:
      type: bearer
      token: qa-bearer-tok-777
  basicP:
    service: api
    auth:
      type: basic
      username: qa-user
      password: qa-basic-pass-666
  scriptP:
    service: api
    auth:
      type: script
      command: "{script_cmd}"
"#
        ))
        .unwrap();

        let target = RunTarget {
            root_dir: dir.path().to_path_buf(),
            config_dir: dir.path().to_path_buf(),
            spec_dir: None,
            services: BTreeMap::from([
                (
                    "auth".into(),
                    ResolvedService {
                        name: "auth".into(),
                        base_url: format!("http://127.0.0.1:{login_port}"),
                        log_file: None,
                        pid_file: None,
                        pid: None,
                    },
                ),
                (
                    "api".into(),
                    ResolvedService {
                        name: "api".into(),
                        base_url: format!("http://127.0.0.1:{port}"),
                        log_file: None,
                        pid_file: None,
                        pid: None,
                    },
                ),
            ]),
            database_url: None,
            redis: None,
            aws: None,
            runtime_templates: BTreeMap::new(),
            providers: Vec::new(),
            chaos_providers: BTreeMap::new(),
            applied_flags: BTreeMap::new(),
            applied_env: BTreeMap::new(),
            sha: None,
            slot: 0,
            require_git_tracked_files: false,
            skip_formal: false,
        };

        let spec = ReproductionSpec::parse_str(
            r#"
id: all-personas
title: All five persona auth modes work and stay redacted
source: unit-test
steps:
  - { type: http, name: login persona, service: auth, method: GET, path: /me, persona: alice, expect: { status: 200 } }
  - { type: http, name: static persona, service: api, method: GET, path: /s, persona: staticP, expect: { status: 200 } }
  - { type: http, name: bearer persona, service: api, method: GET, path: /b, persona: bearerP, expect: { status: 200 } }
  - { type: http, name: basic persona, service: api, method: GET, path: /u, persona: basicP, expect: { status: 200 } }
  - { type: http, name: script persona, service: api, method: GET, path: /c, persona: scriptP, expect: { status: 200 } }
"#,
        )
        .unwrap();
        spec.validate_against_config(&cfg).unwrap();

        let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
        assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);

        let reqs: Vec<String> = recorded
            .lock()
            .unwrap()
            .iter()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();
        assert_eq!(reqs.len(), 4);
        assert!(
            reqs[0]
                .to_ascii_lowercase()
                .contains("x-api-key: qa-static-key-888")
        );
        assert!(
            reqs[1]
                .to_ascii_lowercase()
                .contains("authorization: bearer qa-bearer-tok-777")
        );
        assert!(reqs[2].to_ascii_lowercase().contains(&format!(
            "authorization: basic {}",
            base64_encode(b"qa-user:qa-basic-pass-666").to_ascii_lowercase()
        )));
        assert!(
            reqs[3]
                .to_ascii_lowercase()
                .contains("authorization: bearer qa-script-token-999")
        );

        let steps_txt = std::fs::read_to_string(&res.steps_file).unwrap();
        for secret in [
            jwt,
            "qa-alice-password",
            "qa-static-key-888",
            "qa-bearer-tok-777",
            "qa-basic-pass-666",
            "qa-script-token-999",
        ] {
            assert!(
                !steps_txt.contains(secret),
                "secret {secret} leaked into steps.jsonl:\n{steps_txt}"
            );
        }
    }

    #[test]
    fn captures_formal_observations_and_probes_when_formal_block_present() {
        let (port, _) = start_http_sequence(vec![
            json_http_resp("200 OK", r#"{"available": 5}"#),
            json_http_resp("201 Created", r#"{"id": "tx-1", "status": "OPEN"}"#),
            json_http_resp("200 OK", r#"{"available": 4}"#),
        ]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Spec.tla"),
            concat!(
                "---- MODULE Spec ----\n",
                "EXTENDS Integers\n",
                "VARIABLE available\n",
                "Init == available = 5\n",
                "Open(t) == t = \"t1\" /\\ available = 5 /\\ available' = 4\n",
                "Next == Open(\"t1\")\n",
                "Spec == Init /\\ [][Next]_available\n",
                "====\n",
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("Spec.cfg"), "SPECIFICATION Spec\n").unwrap();
        let cfg = minimal_config(port);
        let target = minimal_target(port, dir.path());

        let spec = ReproductionSpec::parse_str(
            r#"
id: formal-capture
title: Captures initial and post-step formal probes cleanly
source: unit-test
formal:
  spec: Spec.tla
  probes:
    wallet:
      type: http
      service: api
      method: GET
      path: /wallet
  initial:
    probes: [wallet]
    state:
      available: { from: probe.wallet.available, as: int }
steps:
  - type: http
    name: open tx
    service: api
    method: POST
    path: /tx
    expect: { status: 201 }
    save: { tx_id: id }
    observe:
      action: Open
      params: ["t1"]
      probes: [wallet]
      state:
        available: { from: probe.wallet.available, as: int }
"#,
        )
        .unwrap();

        let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
        assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);
        assert_eq!(res.observations.len(), 2);
        assert_eq!(res.observations[0].step_index, 0);
        assert_eq!(res.observations[0].probe_outputs["wallet"]["available"], 5);
        assert_eq!(res.observations[1].step_index, 1);
        assert_eq!(res.observations[1].step_name, "open tx");
        assert_eq!(res.observations[1].step_output["id"], "tx-1");
        assert_eq!(res.observations[1].probe_outputs["wallet"]["available"], 4);
        assert_eq!(res.observations[1].vars["tx_id"], "tx-1");
    }

    #[test]
    fn captures_formal_observations_using_observe_defaults() {
        let (port, _) = start_http_sequence(vec![
            json_http_resp("200 OK", r#"{"available": 5}"#),
            json_http_resp("201 Created", r#"{"id": "tx-1", "status": "OPEN"}"#),
            json_http_resp("200 OK", r#"{"available": 4}"#),
        ]);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Spec.tla"),
            concat!(
                "---- MODULE Spec ----\n",
                "EXTENDS Integers\n",
                "VARIABLE available\n",
                "Init == available = 5\n",
                "Open(t) == t = \"t1\" /\\ available = 5 /\\ available' = 4\n",
                "Next == Open(\"t1\")\n",
                "Spec == Init /\\ [][Next]_available\n",
                "====\n",
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("Spec.cfg"), "SPECIFICATION Spec\n").unwrap();
        let cfg = minimal_config(port);
        let target = minimal_target(port, dir.path());

        let spec = ReproductionSpec::parse_str(
            r#"
id: formal-capture-defaults
title: Captures initial and post-step formal probes via observe_defaults
source: unit-test
formal:
  spec: Spec.tla
  probes:
    wallet:
      type: http
      service: api
      method: GET
      path: /wallet
  observe_defaults:
    probes: [wallet]
    state:
      available: { from: probe.wallet.available, as: int }
  initial: {}
steps:
  - type: http
    name: open tx
    service: api
    method: POST
    path: /tx
    expect: { status: 201 }
    save: { tx_id: id }
    observe:
      action: Open
      params: ["t1"]
"#,
        )
        .unwrap();

        let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
        assert_eq!(res.outcome, Outcome::Pass, "{}", res.summary);
        assert_eq!(res.observations.len(), 2);
        assert_eq!(res.observations[0].observe.probes, vec!["wallet"]);
        assert_eq!(res.observations[0].probe_outputs["wallet"]["available"], 5);
        assert_eq!(res.observations[1].observe.probes, vec!["wallet"]);
        assert_eq!(res.observations[1].probe_outputs["wallet"]["available"], 4);
        assert_eq!(
            res.formal_report.as_ref().unwrap().status,
            crate::formal::FormalStatus::Conforms
        );
    }

    #[test]
    fn http_concurrent_prevalidates_missing_or_out_of_order_group_vars_before_firing() {
        for responses_yaml in [
            "[{ status: 200, body: [{ path: id, equals: \"{{missing}}\" }], count: 1 }]",
            "[{ status: 409, body: [{ path: existing.id, equals: \"{{later}}\" }], count: 1 }, { status: 201, body: [{ path: id, exists: true }], count: 1, save: { later: id } }]",
        ] {
            let (port, hits) =
                start_http_sequence(vec![json_http_resp("500 Internal Server Error", "{}")]);
            let dir = tempfile::tempdir().unwrap();
            let cfg = minimal_config(port);
            let target = minimal_target(port, dir.path());
            let spec = ReproductionSpec::parse_str(&format!(
                r#"
id: prevalidate-concurrent
title: Missing group var fails before any request leaves
source: unit-test
steps:
  - type: http_concurrent
    name: race
    requests:
      - {{ service: api, method: POST, path: /x }}
      - {{ service: api, method: POST, path: /x }}
    expect:
      status: {{ one_of: [200, 201, 409] }}
      responses: {responses_yaml}
"#
            ))
            .unwrap();
            let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
            assert_eq!(res.outcome, Outcome::Inconclusive, "{}", res.summary);
            assert_eq!(
                hits.load(Ordering::SeqCst),
                0,
                "request fired despite missing var"
            );
        }
    }

    #[test]
    fn body_text_sends_exact_bytes_and_log_step_redacts_jwts_and_passwords() {
        let (port, recorded, _) = start_recording_server(Duration::ZERO);
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("api.log");
        let jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlLWp3dA";
        std::fs::write(
            &log_path,
            format!(
                "boot ok\n{{\"msg\":\"CPF 22233344405 leaked\",\"password\":\"log-secret-pass\"}}\nBearer {jwt} CPF 22233344405\n"
            ),
        )
        .unwrap();

        let cfg = ProjectConfig::parse_str(&format!(
            "services:\n  api: {{ url: \"http://127.0.0.1:{port}\", log_file: \"api.log\" }}\n"
        ))
        .unwrap();
        let mut target = minimal_target(port, dir.path());
        target.services.get_mut("api").unwrap().log_file = Some(log_path);

        let spec = ReproductionSpec::parse_str(
            r#"
id: body-text-and-log
title: Exact body_text bytes and redacted log mismatch
source: unit-test
steps:
  - type: http
    name: send raw json
    role: setup
    service: api
    method: POST
    path: /webhook
    body_text: '{"z": 1,"EventId":"evt-9","a":1.50}'
    expect: { status: 200 }
  - type: log
    name: no cpf in log
    service: api
    not_contains: "22233344405"
"#,
        )
        .unwrap();

        let res = execute(&spec, &cfg, &target, &dir.path().join("ev")).unwrap();
        assert_eq!(res.outcome, Outcome::Fail, "{}", res.summary);
        let req = String::from_utf8(recorded.lock().unwrap()[0].clone()).unwrap();
        assert!(
            req.ends_with("\r\n\r\n{\"z\": 1,\"EventId\":\"evt-9\",\"a\":1.50}"),
            "{req}"
        );
        assert!(
            req.to_ascii_lowercase()
                .contains("content-type: application/json\r\n")
        );

        let steps_txt = std::fs::read_to_string(&res.steps_file).unwrap();
        let combined = format!("{} {steps_txt}", res.summary);
        assert!(!combined.contains("log-secret-pass"), "{combined}");
        assert!(!combined.contains("eyJhbGci"), "{combined}");
    }

    #[test]
    fn sleep_records_slept_ms_and_redis_write_revalidates_after_interpolation() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = minimal_config(1);
        let mut target = minimal_target(1, dir.path());
        target.redis = Some(RedisEndpoint::loopback(1, None));

        // Sleep 1s
        let t = Instant::now();
        let (outcome, sent, recv, _) = step_sleep(&SleepStep {
            name: "pause".into(),
            seconds: 1,
        });
        assert!(matches!(outcome, StepOutcome::Match(_)));
        assert!(t.elapsed() >= Duration::from_secs(1));
        assert_eq!(sent["seconds"], 1);
        assert!(recv["slept_ms"].as_u64().unwrap() >= 1000);

        // Post-interpolation delete_pattern starting with '*' must fail BEFORE connecting.
        let mut ctx = ExecCtx::new(&cfg, &target);
        ctx.vars.insert("prefix".into(), String::new());
        let bad_del = RedisWriteStep {
            name: "wipe".into(),
            role: Role::Setup,
            delete: None,
            delete_pattern: Some("{{prefix}}*".into()),
            set: None,
            hset: None,
            deleted: None,
            observe: None,
        };
        let (outcome, _, _, _) = step_redis_write(&mut ctx, &bad_del);
        assert!(matches!(outcome, StepOutcome::Error(ref m) if m.contains("delete_pattern")));

        // Post-interpolation URL value in redis_write.set must fail BEFORE connecting.
        ctx.vars
            .insert("evil".into(), "https://evil.example/x".into());
        let bad_set = RedisWriteStep {
            name: "set url".into(),
            role: Role::Setup,
            delete: None,
            delete_pattern: None,
            set: Some(crate::spec::RedisSet {
                key: "k:1".into(),
                value: json!("{{evil}}"),
                ttl_ms: None,
            }),
            hset: None,
            deleted: None,
            observe: None,
        };
        let (outcome, _, _, _) = step_redis_write(&mut ctx, &bad_set);
        assert!(matches!(outcome, StepOutcome::Error(ref m) if m.contains("URL")));
    }
}
