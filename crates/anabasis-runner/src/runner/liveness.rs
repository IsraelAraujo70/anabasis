//! After a transport error in an HTTP step: did the service under test go down, or is the
//! error somewhere else? The answer decides the cause of the result (`product` when the
//! request took the service down, `environment` otherwise).

use std::time::Duration;

use crate::cause::Cause;
use crate::config::ProjectConfig;
use crate::provider;
use crate::spec::Step;

use super::{ResolvedService, RunTarget, method_name};

/// What a one-shot look at a service says.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Liveness {
    Alive,
    /// The process is gone or the service stopped answering its healthcheck.
    Down(String),
    /// No pid and no healthcheck (typically an external service reached by `url`).
    Unknown,
}

/// Looks at `service` once: the process first, then its configured healthcheck.
pub(super) fn probe_service(config: &ProjectConfig, service: &ResolvedService) -> Liveness {
    let pid = service.known_pid();
    let pid_alive = pid.and_then(provider::pid_alive);
    if pid_alive == Some(false) {
        return Liveness::Down(format!("its process (pid {}) is gone", pid.unwrap_or(0)));
    }

    let healthcheck = config
        .services
        .get(&service.name)
        .and_then(|svc| svc.healthcheck.as_ref());
    if let Some(hc) = healthcheck {
        let url = format!(
            "{}/{}",
            service.base_url.trim_end_matches('/'),
            hc.path.trim_start_matches('/')
        );
        let agent = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(3))
            .redirects(0)
            .build();
        let mut last = String::new();
        for attempt in 0..2 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(250));
            }
            match agent.get(&url).call() {
                Ok(r) | Err(ureq::Error::Status(_, r)) if r.status() == hc.status => {
                    return Liveness::Alive;
                }
                Ok(r) | Err(ureq::Error::Status(_, r)) => {
                    last = format!("its healthcheck answered {}", r.status());
                }
                Err(e) => last = format!("its healthcheck is unreachable ({e})"),
            }
        }
        return Liveness::Down(last);
    }

    match pid_alive {
        Some(true) => Liveness::Alive,
        _ => Liveness::Unknown,
    }
}

/// Cause and message of a transport-level failure of an HTTP step.
///
/// - the service is down now: `product`, the request took it down;
/// - it is still healthy: `environment` (the network or something else dropped the request);
/// - it cannot be checked: `environment`, and the message says so.
pub(super) fn diagnose_transport_error(
    config: &ProjectConfig,
    target: &RunTarget,
    step: &Step,
    detail: &str,
) -> (Cause, String) {
    let (services, what) = match step {
        Step::Http(h) => (
            h.service.iter().cloned().collect::<Vec<_>>(),
            format!("{} {}", method_name(h.method), h.path),
        ),
        Step::HttpConcurrent(c) => {
            let mut names: Vec<String> = c
                .requests
                .iter()
                .filter_map(|r| r.service.clone())
                .collect();
            names.sort();
            names.dedup();
            (names, format!("{} concurrent requests", c.requests.len()))
        }
        Step::Send(s) => {
            let names = s.requests().next().and_then(|r| r.service.clone());
            (names.into_iter().collect(), "its requests".to_string())
        }
        Step::Provider(p) => (
            p.look
                .get::<crate::flow::look::Look>()
                .and_then(|look| look.service())
                .into_iter()
                .collect(),
            format!("the answer of '{}'", p.provider),
        ),
        Step::Look(l) => (
            l.look
                .get::<crate::flow::look::Look>()
                .and_then(|look| look.service())
                .into_iter()
                .collect(),
            "a look at it".to_string(),
        ),
        _ => return (Cause::Environment, detail.to_string()),
    };
    let services: Vec<&ResolvedService> = services
        .iter()
        .filter_map(|name| target.services.get(name))
        .collect();
    if services.is_empty() {
        // A fake provider or a spec-less target: nothing under test to blame.
        return (Cause::Environment, detail.to_string());
    }

    let mut unknown = Vec::new();
    for svc in &services {
        match probe_service(config, svc) {
            Liveness::Down(why) => {
                return (
                    Cause::Product,
                    format!(
                        "service '{}' went down during step '{}' ({what}): {why}. {detail}",
                        svc.name,
                        step.name()
                    ),
                );
            }
            Liveness::Unknown => unknown.push(svc.name.as_str()),
            Liveness::Alive => {}
        }
    }
    if unknown.is_empty() {
        (Cause::Environment, detail.to_string())
    } else {
        (
            Cause::Environment,
            format!(
                "{detail} (could not verify whether service '{}' is still up: it has no pid and no healthcheck)",
                unknown.join("', '")
            ),
        )
    }
}
