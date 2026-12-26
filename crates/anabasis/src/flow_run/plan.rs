//! A flow file as steps of a run: what to send, and when to look.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::cause::Cause;
use crate::config::DatabaseKind;
use crate::env_guard::{self, EnvOrigin};
use crate::flow::look::{Ask, Asks, Look};
use crate::flow::{Begins, FlowFile, Scenic};
use crate::lifecycle::Workbench;
use crate::spec::{
    Act, ClockAction, ClockStep, HttpConcurrentExpect, HttpConcurrentStep, HttpExpect, HttpMethod,
    HttpRequest, HttpStep, LookStep, ProviderStep, ReproductionSpec, Requires, Role, SendStep,
    StatusExpect, StatusOneOf, Step,
};

use super::report::{ScenarioRun, Status};

/// The file of `setup('...')`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Setup {
    requires: Requires,
}

pub(super) struct Plan {
    pub file: Arc<FlowFile>,
    stem: String,
    requires: Requires,
    has_clock: bool,
    database: DatabaseKind,
}

impl Plan {
    pub fn new(
        workbench: &Workbench,
        file: Arc<FlowFile>,
        path: &Path,
        stem: &str,
    ) -> Result<Plan> {
        let services = file.services();
        let label = path.display();
        if services.is_empty() {
            bail!("'{label}' does not say which service answers: `service('wallet')`");
        }
        for name in services {
            if !workbench.config.services.contains_key(name) {
                let known: Vec<_> = workbench.config.services.keys().cloned().collect();
                bail!(
                    "'{label}' asks for the service '{name}', and anabasis.yaml has: {}",
                    known.join(", ")
                );
            }
        }
        if !file.reads_service() {
            bail!(
                "'{label}' does not say where its data are in the service, so nothing could be \
                 checked: `readFrom(wallet, GET('/state'))`"
            );
        }
        let mut requires = Requires::default();
        for name in file.setups() {
            let from = path.parent().unwrap_or(Path::new("")).join(name);
            let text = std::fs::read_to_string(&from)
                .with_context(|| format!("failed to read '{}'", from.display()))?;
            let setup: Setup = serde_yaml::from_str(&text)
                .with_context(|| format!("'{}' is not a setup", from.display()))?;
            let more = setup.requires;
            requires.services.extend(more.services);
            requires.flags.extend(more.flags);
            requires.env.extend(more.env);
            requires.providers.extend(more.providers);
            requires.chaos_providers.extend(more.chaos_providers);
            requires.redis.extend(more.redis);
            requires.fixtures.extend(more.fixtures);
            requires.forge_origin_ip |= more.forge_origin_ip;
            requires.fresh_environment |= more.fresh_environment;
        }
        for name in services {
            if !requires.services.contains(name) {
                requires.services.push(name.clone());
            }
        }
        Ok(Plan {
            file,
            stem: stem.to_string(),
            requires,
            has_clock: workbench.config.clock.is_some(),
            database: workbench.config.database_kind(),
        })
    }

    /// Every service that has to be up.
    pub fn services(&self) -> impl Iterator<Item = &str> {
        self.requires.services.iter().map(String::as_str)
    }

    pub fn blank(&self, i: usize) -> ScenarioRun {
        ScenarioRun::new(&self.file, &self.stem, i)
    }

    /// Why nothing makes this scenario happen in the service.
    pub fn cannot_run(&self, i: usize) -> Option<(Status, Option<Cause>, String)> {
        let has_clock = self.has_clock;
        let find = |(line, _, scene): (usize, String, Scenic)| {
            let why = match scene {
                Scenic::Calls(calls) => {
                    let several = calls.len() > 1;
                    calls.into_iter().find_map(|c| match c {
                        Begins::Nothing(why) => Some(why),
                        Begins::Passes(_) if !has_clock => Some(
                            "time starts this flow, and there is no `clock` in anabasis.yaml to \
                             move: add it, or write a `trigger`"
                                .into(),
                        ),
                        Begins::Passes(_) if several => {
                            Some("time does not pass at the same moment as something else".into())
                        }
                        _ => None,
                    })
                }
                Scenic::Provider(None, _) => Some(
                    "only a file of `providers/` can wait for the scenario to answer: \
                     `answers(bank, 'bank')`, without modes"
                        .into(),
                ),
                Scenic::Provider(Some(_), _) | Scenic::Until(_) | Scenic::Expect => None,
            }?;
            Some(format!("line {line}: {why}"))
        };
        let why = self
            .file
            .scenes(i, self.database)
            .into_iter()
            .find_map(find)?;
        Some((Status::NotRun, None, why))
    }

    /// Holds what the file sends and what its setup asks for to the rules of any spec.
    pub fn validate(&self, workbench: &Workbench, i: usize) -> Result<()> {
        if self.cannot_run(i).is_some() {
            return Ok(());
        }
        let (mut spec, _) = self.spec(i, None, Duration::from_secs(1));
        let gets = self.look(i, Asks::Start).asks(self.database).into_iter();
        let gets = gets.filter_map(|ask| match ask {
            Ask::Route {
                path,
                persona,
                headers,
            } => Some(HttpRequest {
                persona,
                headers: headers.into_iter().collect(),
                ..self.request(HttpMethod::Get, path)
            }),
            Ask::Tables { .. } | Ask::Selects(_) | Ask::StandIn(_) => None,
        });
        let gets = gets.enumerate().map(|(n, r)| http(format!("read {n}"), r));
        spec.steps.extend(gets);
        for s in &spec.requires.stand_ins {
            let (var, guard) = (&s.env_var, &workbench.config.env_guard);
            env_guard::validate_env(EnvOrigin::Env, var, "http://127.0.0.1:1", guard)
                .with_context(|| format!("providers/{}.ts: standsFor", s.name))?;
        }
        spec.validate()?;
        spec.validate_against_config(&workbench.config)
    }

    fn look(&self, scenario: usize, asks: Asks) -> Look {
        Look {
            file: self.file.clone(),
            scenario,
            asks,
        }
    }

    fn request(&self, method: HttpMethod, path: String) -> HttpRequest {
        HttpRequest {
            service: self.file.services().first().cloned(),
            provider: None,
            method,
            path,
            persona: None,
            headers: BTreeMap::new(),
            body: None,
            body_text: None,
            multipart: None,
            basic: None,
        }
    }

    /// The step that makes these flows begin.
    fn begin(&self, name: String, calls: Vec<Begins>, holds: bool, within: Duration) -> Step {
        let mut acts = Vec::new();
        for call in calls {
            acts.push(match call {
                Begins::Request(sent) => Act::Request(Box::new(HttpRequest {
                    persona: sent.persona,
                    headers: sent.headers.into_iter().collect(),
                    body: sent.body,
                    ..self.request(sent.method, sent.path)
                })),
                Begins::Sql { query, ids } => Act::Sql { query, given: ids },
                Begins::Command { all, id } => Act::Command { all, id },
                Begins::Passes(seconds) => {
                    return Step::Clock(ClockStep {
                        name,
                        role: Role::Setup,
                        action: ClockAction::Advance { seconds },
                        observe: None,
                    });
                }
                Begins::Nothing(_) => continue,
            });
        }
        let only_requests = acts.iter().all(|a| matches!(a, Act::Request(_)));
        // A call may stay in the middle.
        if holds || !only_requests {
            return Step::Send(SendStep { name, acts, within });
        }
        let requests = acts.into_iter().filter_map(|a| match a {
            Act::Request(r) => Some(*r),
            _ => None,
        });
        let mut requests: Vec<HttpRequest> = requests.collect();
        if requests.len() == 1 {
            return http(name, requests.remove(0));
        }
        Step::HttpConcurrent(HttpConcurrentStep {
            name,
            role: Role::Proof,
            requests,
            expect: HttpConcurrentExpect {
                status: any_status(),
                counts: BTreeMap::new(),
                body: Vec::new(),
                responses: Vec::new(),
            },
            interleave: None,
            observe: None,
        })
    }

    /// The steps of scenario `i`, and the step of the scenario that each one is of.
    pub fn spec(
        &self,
        i: usize,
        design: Option<&BTreeMap<usize, BTreeSet<Vec<bool>>>>,
        within: Duration,
    ) -> (ReproductionSpec, Vec<Option<usize>>) {
        let mut steps = Vec::new();
        let mut of_step = Vec::new();
        let mut requires = self.requires.clone();
        requires.stand_ins = self.file.stand_ins(i);
        let holds = requires.stand_ins.iter().any(|s| s.holds);
        let look = |name: String, asks: Asks| {
            Step::Look(LookStep {
                name,
                look: self.look(i, asks),
            })
        };
        steps.push(look(
            "the service starts as the file says".into(),
            Asks::Start,
        ));
        of_step.push(None);
        for (step, (line, text, scene)) in
            self.file.scenes(i, self.database).into_iter().enumerate()
        {
            let name = format!("line {line}: {text}");
            match scene {
                Scenic::Calls(calls) => {
                    steps.push(self.begin(name.clone(), calls, holds, within));
                    of_step.push(Some(step));
                    let design = design.map(|d| d.get(&step).cloned().unwrap_or_default());
                    steps.push(look(
                        format!("{name} (after it)"),
                        Asks::Answers { step, design },
                    ));
                }
                Scenic::Until(own) => {
                    let within = own.map_or(within, Duration::from_secs);
                    steps.push(look(name, Asks::Until { step, within }));
                }
                Scenic::Expect => steps.push(look(name, Asks::Expect { step })),
                Scenic::Provider(provider, answer) => {
                    steps.push(Step::Provider(ProviderStep {
                        name: name.clone(),
                        provider: provider.unwrap_or_default(),
                        answer,
                        within,
                        look: self.look(i, Asks::Rules),
                    }));
                    of_step.push(Some(step));
                    steps.push(look(format!("{name} (after it)"), Asks::Rules));
                }
            }
            of_step.push(Some(step));
        }
        let name = self.file.scenario_name(i).replace('_', "-");
        let spec = ReproductionSpec {
            id: format!("flow-{}", name.trim_matches('-')),
            title: self.file.scenario_text(i).0,
            source: self.file.label().to_string(),
            tags: Vec::new(),
            requires,
            formal: None,
            steps,
        };
        (spec, of_step)
    }
}

/// The look after a call judges its answer, whatever it is.
fn any_status() -> StatusExpect {
    StatusExpect::OneOf(StatusOneOf {
        one_of: (200..600).collect(),
    })
}

fn http(name: String, r: HttpRequest) -> Step {
    Step::Http(HttpStep {
        name,
        role: Role::Proof,
        service: r.service,
        provider: None,
        method: r.method,
        path: r.path,
        persona: r.persona,
        headers: r.headers,
        body: r.body,
        body_text: None,
        multipart: None,
        basic: None,
        expect: HttpExpect {
            status: any_status(),
            headers: Vec::new(),
            raw: None,
            body: Vec::new(),
        },
        save: BTreeMap::new(),
        observe: None,
    })
}
