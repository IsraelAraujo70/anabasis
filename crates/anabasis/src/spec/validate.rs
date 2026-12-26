use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Error, Result, anyhow, bail};
use regex::Regex;

use crate::chaos::{self, ChaosCallback};
use crate::config::{DatabaseKind, FormalDefaults, ProjectConfig};
use crate::env_guard::{self, EnvOrigin};
use crate::json_match;

use super::sql::{SqlPlace, validate_single_sql_statement};
use super::{
    FormalMode, FormalProbe, FormalSpec, HttpRequest, MAX_EXEC_PROBE_TIMEOUT_S, MAX_FORMAL_HIDDEN,
    MAX_FORMAL_LIMIT, MAX_REGEX_LEN, ORIGIN_IP_HEADERS, ObserveDefaults, ObserveSpec,
    PROVIDER_NAME, QUEUE_NAME, ReproductionSpec, Role, SaveSpec, Step, VAR_NAME,
    is_projection_descriptor, is_valid_tag,
};

// -----------------------------------------------------------------------------
// Loading & validation
// -----------------------------------------------------------------------------

impl ReproductionSpec {
    /// Reads and validates a reproduction YAML file from disk.
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_checked(path, |_| Ok(()))
    }

    /// As [`ReproductionSpec::load`], for a project: what is wrong with the spec and what does not
    /// agree with `config` are told at once.
    pub fn load_for(path: &Path, config: &ProjectConfig) -> Result<Self> {
        Self::load_checked(path, |spec| spec.validate_against_config(config))
    }

    fn load_checked(path: &Path, check: impl Fn(&Self) -> Result<()>) -> Result<Self> {
        let spec = Self::read(path)?;
        let problems = [spec.validate(), spec.check_reads_state(), check(&spec)];
        refuse(problems.into_iter().filter_map(Result::err).collect())
            .with_context(|| format!("invalid reproduction in {}", path.display()))?;
        Ok(spec)
    }

    /// Reads a reproduction YAML file from disk, whatever it says.
    pub(crate) fn read(path: &Path) -> Result<Self> {
        crate::flow::not_here(path)?;
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read reproduction {}", path.display()))?;
        serde_yaml::from_str(&text)
            .context("failed to parse reproduction YAML")
            .with_context(|| format!("invalid reproduction in {}", path.display()))
    }

    /// Parses and validates a reproduction YAML string.
    pub fn parse_str(yaml: &str) -> Result<Self> {
        let spec: Self = serde_yaml::from_str(yaml).context("failed to parse reproduction YAML")?;
        spec.validate()?;
        Ok(spec)
    }

    /// Structural validation independent of `anabasis.yaml`.
    pub fn validate(&self) -> Result<()> {
        let id_ok = !self.id.is_empty()
            && self.id != "."
            && self.id != ".."
            && self
                .id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if !id_ok {
            bail!(
                "id '{}': only ASCII letters, digits, '.', '-', '_' (not '.' or '..')",
                self.id
            );
        }
        if self.title.trim().is_empty() {
            bail!("title cannot be empty");
        }
        if self.source.trim().is_empty() {
            bail!("source cannot be empty");
        }
        let mut seen_tags = BTreeSet::new();
        for tag in &self.tags {
            if !is_valid_tag(tag) {
                bail!("tag '{tag}': must match ^[a-z0-9][a-z0-9_-]{{0,63}}$");
            }
            if !seen_tags.insert(tag.as_str()) {
                bail!("tags: duplicate tag '{tag}'");
            }
        }
        if self.steps.is_empty() {
            bail!("reproduction '{}' must contain at least one step", self.id);
        }
        let has_proof = self.steps.iter().any(|s| s.role() == Role::Proof);
        let has_strict_formal = self
            .formal
            .as_ref()
            .is_some_and(|f| f.mode == FormalMode::Strict);
        if !has_proof && !has_strict_formal {
            bail!(
                "reproduction '{}' must contain at least one proof step (or a strict formal spec)",
                self.id
            );
        }

        self.validate_requires()?;
        if let Some(formal) = &self.formal {
            self.validate_formal(formal)?;
        }
        if self.requires.forge_origin_ip && !self.steps.iter().any(step_forges_origin_ip) {
            bail!(
                "requires.forge_origin_ip is true, but no step sends x-forwarded-for or x-real-ip"
            );
        }

        let mut problems = Vec::new();
        for step in &self.steps {
            problems.extend(self.validate_step(step).err());
            if !self.requires.services.is_empty() {
                let mut used = Vec::new();
                collect_step_services(step, &mut used);
                if let Some(outside) = used.iter().find(|s| !self.requires.services.contains(s)) {
                    problems.push(anyhow!(
                        "step '{}': references service '{outside}', which is not in requires.services",
                        step.name()
                    ));
                }
            }
        }
        refuse(problems)
    }

    /// Refuses a spec whose observations read nothing: any service would conform.
    pub(crate) fn check_reads_state(&self) -> Result<()> {
        let Some(formal) = &self.formal else {
            return Ok(());
        };
        // What is read before the first step says nothing about what the service did.
        let mut observed = self.steps.iter().filter_map(|s| Some((s, s.observe()?)));
        let mut reads = observed
            .clone()
            .map(|(_, o)| formal.resolve_observe(o).state);
        if reads.any(|state| state.values().any(takes_a_value)) {
            return Ok(());
        }
        match (observed.next(), &formal.initial, self.steps.first()) {
            (Some((step, _)), ..) | (None, Some(_), Some(step)) => {
                bail!(nothing_read(step.name()))
            }
            _ => Ok(()),
        }
    }

    /// Refuses an observation that names no action where nothing could explain it: `stutter` is off,
    /// so something has to have happened, and no action may happen unobserved.
    fn check_observations_without_action(
        &self,
        formal: &FormalSpec,
        defaults: &FormalDefaults,
    ) -> Result<()> {
        let hidden = formal.hidden.unwrap_or(defaults.default_hidden);
        if formal.stutter.unwrap_or(defaults.default_stutter)
            || (hidden > 0 && !formal.hidden_actions.is_empty())
        {
            return Ok(());
        }
        let observed = self.steps.iter().filter_map(|s| Some((s, s.observe()?)));
        // The first observation is matched with the initial state.
        let later = observed.skip(usize::from(formal.initial.is_none()));
        let origin = match formal.stutter {
            Some(_) => "formal.stutter",
            None => "formal.default_stutter in anabasis.yaml",
        };
        let silent = later.filter(|(_, o)| o.action.is_none() && o.burst.is_empty());
        let problem = |(step, _): (&Step, &ObserveSpec)| {
            anyhow!(
                "step '{}': observe has no action, and {origin} is false, so the step has to do \
                 something and the spec does not say what. Write the action in observe.action. If \
                 nothing happens in this step, set stutter: true. If an internal action happens, \
                 set hidden: 1 and name it in formal.hidden_actions.",
                step.name()
            )
        };
        refuse(silent.map(problem).collect())
    }

    /// Cross-validates this reproduction against a loaded `ProjectConfig`.
    pub fn validate_against_config(&self, config: &ProjectConfig) -> Result<()> {
        if let Some(formal) = &self.formal {
            formal.check_hidden_actions(config.formal.default_hidden)?;
            self.check_observations_without_action(formal, &config.formal)?;
        }
        let providers = self.requires.providers.len() + self.requires.stand_ins.len();
        if !self.requires.stand_ins.is_empty() && providers > config.providers.max_per_run {
            bail!(
                "{providers} providers stand in this run, and providers.max_per_run in \
                 anabasis.yaml is {}",
                config.providers.max_per_run
            );
        }
        if self.requires.providers.len() > config.providers.max_per_run {
            bail!(
                "reproduction '{}' declares {} providers, exceeding config providers.max_per_run ({})",
                self.id,
                self.requires.providers.len(),
                config.providers.max_per_run
            );
        }
        for (k, v) in &self.requires.flags {
            env_guard::validate_env(EnvOrigin::Flag, k, v, &config.env_guard)
                .context("requires.flags")?;
        }
        for (k, v) in &self.requires.env {
            env_guard::validate_env(EnvOrigin::Env, k, v, &config.env_guard)
                .context("requires.env")?;
        }
        for p in &self.requires.providers {
            for (k, v) in &p.env {
                env_guard::validate_provider_env(k, v, &config.env_guard)
                    .with_context(|| format!("requires.providers '{}': env", p.name))?;
            }
            if let Some(var) = &p.env_var {
                env_guard::validate_env(
                    EnvOrigin::Env,
                    var,
                    "http://127.0.0.1:1",
                    &config.env_guard,
                )
                .with_context(|| format!("requires.providers '{}': env_var", p.name))?;
            }
        }
        let mut active_chaos_vars: BTreeMap<String, String> = BTreeMap::new();
        for cp in &config.chaos_providers {
            if let Some(var) = &cp.env_var {
                active_chaos_vars.insert(cp.name.clone(), var.clone());
            }
        }
        for cp in &self.requires.chaos_providers {
            chaos::validate_chaos_provider_env(cp, &config.env_guard)?;
            if let Some(var) = &cp.env_var {
                active_chaos_vars.insert(cp.name.clone(), var.clone());
            } else {
                active_chaos_vars.remove(&cp.name);
            }
        }
        let mut taken: BTreeSet<&str> = (self.requires.env.keys().map(String::as_str))
            .chain((self.requires.providers.iter()).filter_map(|p| p.env_var.as_deref()))
            .chain(active_chaos_vars.values().map(String::as_str))
            .collect();
        for s in &self.requires.stand_ins {
            if !taken.insert(&s.env_var) {
                bail!(
                    "providers/{}.ts stands for '{}', which something else already sets",
                    s.name,
                    s.env_var
                );
            }
        }
        let mut seen_merged_vars = BTreeSet::new();
        for (name, var) in &active_chaos_vars {
            if !seen_merged_vars.insert(var.as_str()) {
                bail!("chaos provider '{name}': duplicate env_var '{var}' across config and spec");
            }
            if self.requires.env.contains_key(var) {
                bail!("chaos provider '{name}': env_var '{var}' is also set in requires.env");
            }
            if self
                .requires
                .providers
                .iter()
                .any(|p| p.env_var.as_deref() == Some(var.as_str()))
            {
                bail!("chaos provider '{name}': env_var '{var}' collides with requires.providers");
            }
        }
        for svc in &self.requires.services {
            if !config.services.contains_key(svc) {
                bail!("requires.services references unknown service '{svc}'");
            }
        }
        for step in &self.steps {
            validate_step_against_config(step, self, config, self.requires.forge_origin_ip)?;
        }
        if let Some(formal) = &self.formal {
            for (name, probe) in &formal.probes {
                match probe {
                    FormalProbe::Sql { query } => {
                        let kind = Some(config.database_kind());
                        validate_single_sql_statement(query, SqlPlace::Probe, kind)
                            .with_context(|| format!("formal.probes.{name}"))?;
                    }
                    FormalProbe::Http {
                        service,
                        persona,
                        headers,
                        ..
                    } => {
                        if !config.services.contains_key(service) {
                            bail!("formal.probes.{name}: unknown service '{service}'");
                        }
                        if let Some(p) = persona
                            && !config.personas.contains_key(p)
                        {
                            bail!("formal.probes.{name}: unknown persona '{p}'");
                        }
                        for (hk, hv) in headers {
                            env_guard::validate_header(hk, hv, &config.env_guard)
                                .with_context(|| format!("formal.probes.{name}"))?;
                        }
                    }
                    FormalProbe::Dynamodb { .. } | FormalProbe::Sqs { .. }
                        if config.aws.is_none() =>
                    {
                        bail!(
                            "formal.probes.{name}: requires 'aws' configuration in anabasis.yaml"
                        );
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    fn validate_requires(&self) -> Result<()> {
        let mut req_services = BTreeSet::new();
        for svc in &self.requires.services {
            if svc.trim().is_empty() {
                bail!("requires.services cannot contain an empty service name");
            }
            if !req_services.insert(svc) {
                bail!("requires.services: duplicate service '{svc}'");
            }
        }

        let mut prov_names = BTreeSet::new();
        let mut prov_vars = BTreeSet::new();
        for p in &self.requires.providers {
            if !PROVIDER_NAME.is_match(&p.name) {
                bail!(
                    "requires.providers '{}': name must use lowercase ASCII, digits, and '-'",
                    p.name
                );
            }
            if !prov_names.insert(&p.name) {
                bail!("requires.providers '{}': duplicate provider name", p.name);
            }
            if p.script.trim().is_empty() || p.script.split('/').any(|seg| seg == "..") {
                bail!(
                    "requires.providers '{}': script must be non-empty and free of '..'",
                    p.name
                );
            }
            for arg in &p.args {
                env_guard::validate_provider_arg(arg)
                    .with_context(|| format!("requires.providers '{}'", p.name))?;
            }
            if let Some(var) = &p.env_var {
                if !prov_vars.insert(var) {
                    bail!("requires.providers '{}': duplicate env_var '{var}'", p.name);
                }
                if self.requires.env.contains_key(var) {
                    bail!(
                        "requires.providers '{}': env_var '{var}' is also set in requires.env",
                        p.name
                    );
                }
            }
        }

        let mut chaos_names = BTreeSet::new();
        for cp in &self.requires.chaos_providers {
            chaos::validate_chaos_provider(cp)?;
            if !chaos_names.insert(&cp.name) {
                bail!(
                    "requires.chaos_providers '{}': duplicate chaos provider name",
                    cp.name
                );
            }
            if prov_names.contains(&cp.name) {
                bail!(
                    "requires.chaos_providers '{}': collides with requires.providers name",
                    cp.name
                );
            }
            if let Some(var) = &cp.env_var {
                if !prov_vars.insert(var) {
                    bail!(
                        "requires.chaos_providers '{}': duplicate env_var '{var}'",
                        cp.name
                    );
                }
                if self.requires.env.contains_key(var) {
                    bail!(
                        "requires.chaos_providers '{}': env_var '{var}' is also set in requires.env",
                        cp.name
                    );
                }
            }
        }

        let mut redis_keys = BTreeSet::new();
        for r in &self.requires.redis {
            let text = env_guard::redis_value_text(&r.value);
            env_guard::validate_redis_entry(&r.key, &text)
                .with_context(|| format!("requires.redis '{}'", r.key))?;
            if r.ttl_s == Some(0) {
                bail!("requires.redis '{}': ttl_s must be >= 1", r.key);
            }
            if !redis_keys.insert(&r.key) {
                bail!("requires.redis '{}': duplicate key", r.key);
            }
        }

        for f in &self.requires.fixtures {
            if f.name.trim().is_empty() || f.sql.trim().is_empty() {
                bail!("requires.fixtures: each fixture requires non-empty name and sql");
            }
        }
        Ok(())
    }

    fn validate_formal(&self, formal: &FormalSpec) -> Result<()> {
        if formal.spec.trim().is_empty()
            || formal.spec.split('/').any(|s| s == "..")
            || !formal.spec.ends_with(".tla")
        {
            bail!(
                "formal.spec '{}': must be a .tla path without '..'",
                formal.spec
            );
        }
        if let Some(cfg) = &formal.cfg
            && (cfg.trim().is_empty() || cfg.split('/').any(|s| s == ".."))
        {
            bail!("formal.cfg '{cfg}': must be non-empty and free of '..'");
        }
        if formal.specification.is_some() && (formal.init.is_some() || formal.next.is_some()) {
            bail!("formal: specification cannot be combined with init/next");
        }
        if formal.init.is_some() != formal.next.is_some() {
            bail!("formal: init and next must either both be set or both omitted");
        }
        if let Some(h) = formal.hidden
            && h > MAX_FORMAL_HIDDEN
        {
            bail!("formal.hidden must be <= {MAX_FORMAL_HIDDEN}, got {h}");
        }
        formal.check_hidden_actions(0)?;
        if let Some(limit) = formal.limit
            && (limit == 0 || limit > MAX_FORMAL_LIMIT)
        {
            bail!("formal.limit must be 1..={MAX_FORMAL_LIMIT}, got {limit}");
        }
        for (name, probe) in &formal.probes {
            if !VAR_NAME.is_match(name) {
                bail!("formal.probes '{name}': invalid probe identifier");
            }
            match probe {
                FormalProbe::Sql { query } => {
                    validate_single_sql_statement(query, SqlPlace::Probe, None)
                        .with_context(|| format!("formal.probes.{name}"))?;
                }
                FormalProbe::Http { service, path, .. } => {
                    if service.trim().is_empty() {
                        bail!("formal.probes.{name}: service cannot be empty");
                    }
                    if !path.starts_with('/') {
                        bail!("formal.probes.{name}: path must start with '/'");
                    }
                }
                FormalProbe::Redis { key, keys, queue } => {
                    let count = usize::from(key.is_some())
                        + usize::from(keys.is_some())
                        + usize::from(queue.is_some());
                    if count != 1 {
                        bail!(
                            "formal.probes.{name}: redis probe must specify exactly one of key, keys, or queue"
                        );
                    }
                    if let Some(k) = key
                        && !env_guard::is_valid_redis_key(&json_match::strip_vars(k), false)
                    {
                        bail!("formal.probes.{name}: invalid redis key '{k}'");
                    }
                    if let Some(p) = keys
                        && !env_guard::is_valid_redis_key(&json_match::strip_vars(p), true)
                    {
                        bail!("formal.probes.{name}: invalid redis keys pattern '{p}'");
                    }
                    if let Some(q) = queue
                        && !QUEUE_NAME.is_match(q)
                    {
                        bail!("formal.probes.{name}: invalid redis queue '{q}'");
                    }
                }
                FormalProbe::Exec {
                    command,
                    cwd,
                    timeout_s,
                    ..
                } => {
                    if command.trim().is_empty() {
                        bail!("formal.probes.{name}: exec command cannot be empty");
                    }
                    if let Some(c) = cwd
                        && c.trim().is_empty()
                    {
                        bail!("formal.probes.{name}: exec cwd cannot be empty");
                    }
                    if !(1..=MAX_EXEC_PROBE_TIMEOUT_S).contains(timeout_s) {
                        bail!(
                            "formal.probes.{name}: exec timeout_s must be 1..={MAX_EXEC_PROBE_TIMEOUT_S}"
                        );
                    }
                }
                FormalProbe::Dynamodb { table, payload, .. } => {
                    if table.trim().is_empty() {
                        bail!("formal.probes.{name}: dynamodb table cannot be empty");
                    }
                    if !payload.is_object() {
                        bail!("formal.probes.{name}: dynamodb payload must be a JSON object");
                    }
                }
                FormalProbe::Sqs {
                    queue,
                    queue_url,
                    payload,
                } => {
                    if !payload.is_object() {
                        bail!("formal.probes.{name}: sqs payload must be a JSON object");
                    }
                    if queue.is_some() && queue_url.is_some() {
                        bail!(
                            "formal.probes.{name}: sqs probe cannot set both queue and queue_url"
                        );
                    }
                    let has_url_in_payload = payload.get("QueueUrl").is_some();
                    if queue.is_none() && queue_url.is_none() && !has_url_in_payload {
                        bail!(
                            "formal.probes.{name}: sqs probe must specify queue, queue_url, or payload.QueueUrl"
                        );
                    }
                }
            }
        }
        if let Some(defaults) = &formal.observe_defaults {
            validate_observe_defaults(defaults, formal).context("formal.observe_defaults")?;
        }
        if let Some(init_obs) = &formal.initial {
            if !init_obs.burst.is_empty() {
                bail!("formal.initial: burst is only supported on http and http_concurrent steps");
            }
            validate_observe(init_obs, formal).context("formal.initial")?;
        }
        Ok(())
    }
}

/// Several things wrong with one spec.
#[derive(Debug)]
struct Problems(Vec<String>);

impl std::fmt::Display for Problems {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} problems:\n  {}", self.0.len(), self.0.join("\n  "))
    }
}

impl std::error::Error for Problems {}

/// The error for all of `problems`, one line each.
fn refuse(mut problems: Vec<Error>) -> Result<()> {
    if problems.len() < 2 {
        return problems.pop().map_or(Ok(()), Err);
    }
    let lines = |e: &Error| match e.downcast_ref::<Problems>() {
        Some(several) => several.0.clone(),
        None => vec![format!("{e:#}")],
    };
    Err(Problems(problems.iter().flat_map(lines).collect()).into())
}

/// Whether a projection takes some value from a probe, a variable or an answer.
pub(crate) fn reads_something(expr: &serde_json::Value) -> bool {
    match expr {
        serde_json::Value::Object(map) => {
            is_projection_descriptor(map) || map.values().any(reads_something)
        }
        serde_json::Value::Array(items) => items.iter().any(reads_something),
        _ => false,
    }
}

/// As [`reads_something`], in a spec, where a `{{var}}` is a value that some step saved.
pub(crate) fn takes_a_value(expr: &serde_json::Value) -> bool {
    match expr {
        serde_json::Value::Object(map) => {
            is_projection_descriptor(map) || map.values().any(takes_a_value)
        }
        serde_json::Value::Array(items) => items.iter().any(takes_a_value),
        serde_json::Value::String(text) => !json_match::placeholders(text).is_empty(),
        _ => false,
    }
}

/// Why a test in which nothing is read after `name` is refused.
pub(crate) fn nothing_read(name: &str) -> String {
    format!(
        "nothing reads the state of the service after '{name}', so any service would pass. Say what \
         to read in formal.probes, and which variables of the model it gives in formal.initial"
    )
}

fn validate_observe_state(state: &BTreeMap<String, serde_json::Value>) -> Result<()> {
    for (var_name, val) in state {
        if var_name.trim().is_empty() {
            bail!("state variable name cannot be empty");
        }
        if val.is_null() {
            bail!(
                "state.{var_name} cannot be null (use a projection descriptor with 'default' or 'omit_if_null: true')"
            );
        }
    }
    Ok(())
}

fn validate_observe_defaults(defaults: &ObserveDefaults, formal: &FormalSpec) -> Result<()> {
    for probe in &defaults.probes {
        if !formal.probes.contains_key(probe) {
            bail!("observe_defaults.probes references unknown probe '{probe}'");
        }
    }
    validate_observe_state(&defaults.state)?;
    Ok(())
}

pub(super) fn validate_observe(obs: &ObserveSpec, formal: &FormalSpec) -> Result<()> {
    if obs.params.is_some() && obs.action.is_none() {
        bail!("observe.params requires observe.action");
    }
    if !obs.burst.is_empty() && obs.action.is_some() {
        bail!("observe.burst already names the actions; remove observe.action");
    }
    let burst_params = obs.burst.iter().flatten().map(|b| &b.params);
    for params in std::iter::once(&obs.params).chain(burst_params).flatten() {
        if !matches!(
            params,
            serde_json::Value::Array(_) | serde_json::Value::Object(_)
        ) {
            bail!("observe.params must be an array or an object");
        }
    }
    for probe in &obs.probes {
        if !formal.probes.contains_key(probe) {
            bail!("observe.probes references unknown probe '{probe}'");
        }
    }
    validate_observe_state(&obs.state)?;
    let resolved = obs.resolve_with_defaults(formal.observe_defaults.as_ref());
    if resolved.action.is_none() && resolved.burst.is_empty() && resolved.state.is_empty() {
        bail!("observe must declare at least action, burst, or a non-empty state map");
    }
    Ok(())
}

pub(super) fn validate_saves(
    saves: &BTreeMap<String, SaveSpec>,
    allow_integrity: bool,
) -> Result<()> {
    for (k, spec) in saves {
        if !VAR_NAME.is_match(k) {
            bail!("save '{k}': invalid variable name (use [A-Za-z_][A-Za-z0-9_]*)");
        }
        match spec {
            SaveSpec::Path(_) => {}
            SaveSpec::Integrity(_) if !allow_integrity => {
                bail!("save '{k}': integrity is only supported on http steps");
            }
            SaveSpec::Integrity(_) => {}
            SaveSpec::Extract(e) => {
                if e.regex.len() > MAX_REGEX_LEN {
                    bail!("save '{k}': regex exceeds {MAX_REGEX_LEN} chars");
                }
                let r =
                    Regex::new(&e.regex).with_context(|| format!("save '{k}': invalid regex"))?;
                if r.captures_len() != 2 {
                    bail!("save '{k}': regex must contain exactly one capture group");
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn step_forges_origin_ip(step: &Step) -> bool {
    let has_ip = |headers: &BTreeMap<String, String>| {
        ORIGIN_IP_HEADERS.iter().any(|h| headers.contains_key(*h))
    };
    match step {
        Step::Http(h) => has_ip(&h.headers),
        Step::HttpConcurrent(s) => s.requests.iter().any(|r| has_ip(&r.headers)),
        Step::Send(s) => s.requests().any(|r| has_ip(&r.headers)),
        Step::WaitUntil(w) => step_forges_origin_ip(&w.step),
        _ => false,
    }
}

fn collect_step_services(step: &Step, out: &mut Vec<String>) {
    match step {
        Step::Http(h) => {
            if let Some(svc) = &h.service {
                out.push(svc.clone());
            }
        }
        Step::HttpConcurrent(s) => {
            for r in &s.requests {
                if let Some(svc) = &r.service {
                    out.push(svc.clone());
                }
            }
        }
        Step::Send(s) => {
            out.extend(s.requests().filter_map(|r| r.service.clone()));
        }
        Step::Log(l) => out.push(l.service.clone()),
        Step::Chaos(c) => {
            if let Some(f) = &c.fault {
                f.collect_callback_services(out);
            }
            if let Some(cb) = &c.callback {
                out.push(cb.service.clone());
            }
            for cb in &c.callbacks {
                out.push(cb.service.clone());
            }
        }
        Step::WaitUntil(w) => collect_step_services(&w.step, out),
        _ => {}
    }
}

fn validate_step_against_config(
    step: &Step,
    spec: &ReproductionSpec,
    config: &ProjectConfig,
    forge_origin_ip: bool,
) -> Result<()> {
    let has_provider = |prov: &str| {
        spec.requires.providers.iter().any(|p| p.name == prov)
            || spec.requires.chaos_providers.iter().any(|p| p.name == prov)
            || config.chaos_providers.iter().any(|p| p.name == prov)
    };
    let has_chaos_provider = |prov: &str| {
        spec.requires.chaos_providers.iter().any(|p| p.name == prov)
            || config.chaos_providers.iter().any(|p| p.name == prov)
    };
    let check_req = |r: &HttpRequest, name: &str| -> Result<()> {
        if let Some(svc) = &r.service
            && !config.services.contains_key(svc)
        {
            bail!("step '{name}': unknown service '{svc}'");
        }
        if let Some(prov) = &r.provider
            && !has_provider(prov)
        {
            bail!(
                "step '{name}': provider '{prov}' is not declared in requires.providers, requires.chaos_providers, or config chaos_providers"
            );
        }
        if let Some(persona) = &r.persona {
            let Some(pcfg) = config.personas.get(persona) else {
                bail!("step '{name}': unknown persona '{persona}'");
            };
            if let (Some(req_svc), Some(p_svc)) = (&r.service, &pcfg.service)
                && req_svc != p_svc
            {
                bail!(
                    "step '{name}': persona '{persona}' belongs to service '{p_svc}', not '{req_svc}'"
                );
            }
        }
        for (hk, hv) in &r.headers {
            if !(forge_origin_ip && ORIGIN_IP_HEADERS.contains(&hk.as_str())) {
                env_guard::validate_header(hk, hv, &config.env_guard)
                    .with_context(|| format!("step '{name}'"))?;
            }
        }
        if let Some(basic) = &r.basic
            && (!env_guard::is_synthetic_or_var(&basic.username, &config.env_guard)
                || !env_guard::is_synthetic_or_var(&basic.password, &config.env_guard))
        {
            bail!(
                "step '{name}': basic username and password must use a synthetic prefix or single {{{{var}}}}"
            );
        }
        Ok(())
    };

    match step {
        Step::Http(h) => check_req(&h.as_request(), &h.name),
        Step::Send(s) => s.requests().try_for_each(|r| check_req(r, &s.name)),
        Step::HttpConcurrent(s) => {
            for r in &s.requests {
                check_req(r, &s.name)?;
            }
            if s.interleave.is_some() && config.database.is_none() {
                bail!(
                    "step '{}': interleave needs 'database' in anabasis.yaml",
                    s.name
                );
            }
            if s.interleave.is_some() && config.database_kind() == DatabaseKind::Mysql {
                bail!("step '{}': {}", s.name, crate::mysql_db::NO_INTERLEAVE);
            }
            Ok(())
        }
        Step::Compute(c) => {
            if let Some(hmac) = &c.hmac
                && !env_guard::is_synthetic_or_var(&hmac.secret, &config.env_guard)
            {
                bail!(
                    "step '{}': hmac.secret must use a synthetic prefix or single {{{{var}}}}",
                    c.name
                );
            }
            if let Some(basic) = &c.basic
                && (!env_guard::is_synthetic_or_var(&basic.username, &config.env_guard)
                    || !env_guard::is_synthetic_or_var(&basic.password, &config.env_guard))
            {
                bail!(
                    "step '{}': basic username and password must use a synthetic prefix or single {{{{var}}}}",
                    c.name
                );
            }
            Ok(())
        }
        Step::Log(l) => {
            let Some(svc) = config.services.get(&l.service) else {
                bail!("step '{}': unknown service '{}'", l.name, l.service);
            };
            if svc.log_file.is_none() {
                bail!(
                    "step '{}': service '{}' has no log_file configured",
                    l.name,
                    l.service
                );
            }
            Ok(())
        }
        Step::WaitUntil(w) => validate_step_against_config(&w.step, spec, config, forge_origin_ip),
        Step::Sql(s) => {
            let kind = Some(config.database_kind());
            validate_single_sql_statement(&s.query, SqlPlace::Query, kind)
                .with_context(|| format!("step '{}'", s.name))
        }
        Step::SqlWrite(s) => {
            let kind = Some(config.database_kind());
            validate_single_sql_statement(&s.statement, SqlPlace::Write, kind)
                .with_context(|| format!("step '{}'", s.name))
        }
        Step::Exec(e) => {
            for (k, raw_v) in &e.env {
                // Static env_guard check: substitute `{{...}}` placeholders with safe probes;
                // runtime re-validates the fully interpolated value before spawning.
                let probe_v = if raw_v.contains("{{") {
                    if env_guard::is_address_env(k) {
                        "http://127.0.0.1:1".to_string()
                    } else if env_guard::is_credential_env(k) {
                        let prefix = config
                            .env_guard
                            .synthetic_prefixes
                            .first()
                            .map(String::as_str)
                            .unwrap_or("test-");
                        format!("{prefix}placeholder")
                    } else {
                        "placeholder".to_string()
                    }
                } else {
                    raw_v.clone()
                };
                env_guard::validate_env(EnvOrigin::Env, k, &probe_v, &config.env_guard)
                    .with_context(|| format!("step '{}': exec.env", e.name))?;
            }
            Ok(())
        }
        Step::Dynamodb(d) => {
            if config.aws.is_none() {
                bail!(
                    "step '{}': dynamodb step requires 'aws' configuration in anabasis.yaml",
                    d.name
                );
            }
            Ok(())
        }
        Step::Sqs(s) => {
            if config.aws.is_none() {
                bail!(
                    "step '{}': sqs step requires 'aws' configuration in anabasis.yaml",
                    s.name
                );
            }
            Ok(())
        }
        Step::Chaos(c) => {
            if !has_chaos_provider(&c.provider) {
                bail!(
                    "step '{}': chaos provider '{}' is not declared in requires.chaos_providers or config chaos_providers",
                    c.name,
                    c.provider
                );
            }
            let mut callbacks: Vec<&ChaosCallback> = Vec::new();
            if let Some(f) = &c.fault {
                f.collect_callbacks(&mut callbacks);
            }
            if let Some(cb) = &c.callback {
                callbacks.push(cb);
            }
            for cb in &c.callbacks {
                callbacks.push(cb);
            }
            for cb in callbacks {
                if !config.services.contains_key(&cb.service) {
                    bail!(
                        "step '{}': chaos callback references unknown service '{}'",
                        c.name,
                        cb.service
                    );
                }
                for (hk, hv) in &cb.headers {
                    // Allow runtime `{{request.body.*}}` / `{{call_index}}` templates in non-secret
                    // headers; validate via env_guard with a safe placeholder probe when templated.
                    let probe = if hv.contains("{{") && !env_guard::is_single_var(hv) {
                        if env_guard::is_secret_header(hk) {
                            let prefix = config
                                .env_guard
                                .synthetic_prefixes
                                .first()
                                .map(String::as_str)
                                .unwrap_or("test-");
                            format!("{prefix}placeholder")
                        } else {
                            "placeholder".to_string()
                        }
                    } else {
                        hv.clone()
                    };
                    env_guard::validate_header(hk, &probe, &config.env_guard)
                        .with_context(|| format!("step '{}': chaos callback header", c.name))?;
                }
            }
            Ok(())
        }
        Step::Clock(c) => {
            if config.clock.is_none() {
                bail!(
                    "step '{}': clock step requires 'clock' configuration in anabasis.yaml",
                    c.name
                );
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
