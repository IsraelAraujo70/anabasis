use std::collections::BTreeMap;
use std::path::{Component, Path};
use std::sync::LazyLock;
use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::Value;

use crate::config::PersonaAuth;
use crate::json_match::lookup;
use crate::redact::{self, is_secret_field, marked};
use crate::spec::Condition;

use super::encoding::base64_encode;
use super::level1::run_shell_command;
use super::pace::paced;
use super::{ExecCtx, RunTarget, method_name};

/// How a persona `http_login` failed when it reached the service at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginKind {
    /// No response: connection refused, reset, closed, or timed out.
    Transport,
    /// The service answered with a 5xx.
    ServerError,
}

#[derive(Debug)]
pub(super) struct LoginFailure {
    pub(super) kind: LoginKind,
    message: String,
}

impl std::fmt::Display for LoginFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for LoginFailure {}

static FIXTURE_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{fixtures\.([A-Za-z0-9_.-]+)\}\}").unwrap());
static RUNTIME_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{\{([A-Za-z_][A-Za-z0-9_.-]*)\}\}").unwrap());

// -----------------------------------------------------------------------------
// Runtime template interpolation (`{{var}}` + `{{containers.*}}` + `{{random_uuid}}`)
// -----------------------------------------------------------------------------

pub(super) fn interpolate_runtime(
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

pub(super) fn interpolate_runtime_json(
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

pub(super) fn interpolate_conditions_runtime(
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

pub(super) fn resolve_persona_headers(
    ctx: &mut ExecCtx<'_>,
    name: &str,
) -> Result<Vec<(String, String)>> {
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
            let target = [(method_name(*method), url.as_str())];
            let response = paced(ctx.config.http_rate_limit.as_ref(), &target, || {
                let sent = match &resolved_body {
                    Some(val) => req.send_json(val),
                    None => req.call(),
                };
                match sent {
                    Ok(r) | Err(ureq::Error::Status(_, r)) => Ok(r),
                    Err(e) => Err(LoginFailure {
                        kind: LoginKind::Transport,
                        message: format!("login request to {url} failed: {e}"),
                    }),
                }
            })?;
            let status = response.status();
            let text = response
                .into_string()
                .context("failed to read login response body")?;
            if status != *expect_status {
                let message = format!(
                    "{resolved_path} returned status {status} (expected {expect_status}): {}",
                    redact::redact_text(&text)
                );
                if status >= 500 {
                    return Err(LoginFailure {
                        kind: LoginKind::ServerError,
                        message,
                    }
                    .into());
                }
                bail!("{message}");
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
