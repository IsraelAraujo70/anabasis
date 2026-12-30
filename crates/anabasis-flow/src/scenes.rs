//! The scenarios of a flow file as a test needs them: what each step sends.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde_json::Value as Json;

use super::FlowFile;
use super::look::{bound, json_of, text_of};
use super::program::{SceneKind, Trigger};
use anabasis_core::config::DatabaseKind;
use anabasis_core::spec::HttpMethod;
use anabasis_core::stand_in::StandIn;

/// A step of a scenario.
pub enum Scenic {
    /// Flows that begin.
    Calls(Vec<Begins>),
    /// `called()`, or `answers(...)`, of what stands for a provider. `None` when nothing that
    /// `run` serves does.
    Provider(Option<String>, Option<String>),
    /// With how many seconds it waits, when the file says it.
    Until(Option<u64>),
    Expect,
}

/// What makes a flow begin.
pub enum Begins {
    Request(Sends),
    Sql {
        query: String,
        ids: Vec<String>,
    },
    Command {
        all: Vec<String>,
        id: Option<String>,
    },
    /// Time, in seconds.
    Passes(i64),
    /// Nothing that is known, and what to write.
    Nothing(String),
}

/// `10 minutes`, in seconds.
fn seconds(text: &str) -> Option<i64> {
    let (n, unit) = text.trim().split_once(' ')?;
    let one = match unit.trim().trim_end_matches('s') {
        "second" => 1,
        "minute" => 60,
        "hour" => 3_600,
        "day" => 86_400,
        _ => return None,
    };
    n.parse::<i64>().ok().filter(|n| *n > 0)?.checked_mul(one)
}

pub struct Sends {
    pub method: HttpMethod,
    pub path: String,
    pub body: Option<Json>,
    pub persona: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl FlowFile {
    pub fn label(&self) -> &str {
        &self.source.label
    }

    pub fn scenarios(&self) -> usize {
        self.program.scenarios.len()
    }

    /// The name of a scenario after that of the file, as `check` has it.
    pub fn scenario_name(&self, i: usize) -> &str {
        let of = |c: &&super::tla::ModelCheck| c.scenario == Some(i);
        let check = self.model.checks.iter().find(of);
        &check.expect("each scenario has its check").name
    }

    /// What it says, its line, and whether it is a `regression`.
    pub fn scenario_text(&self, i: usize) -> (String, usize, bool) {
        let s = &self.program.scenarios[i];
        (s.label.clone(), self.source.place(s.at).line, s.regression)
    }

    /// The file of a scenario, and so of its steps, when it is not the one that was asked for.
    pub fn scenario_file(&self, i: usize) -> Option<String> {
        self.source.spot(self.program.scenarios[i].at).1
    }

    /// Each `never`, with its line and its file when it is not the one that was asked for.
    pub fn nevers(&self) -> Vec<super::Spot> {
        let nevers = self.program.nevers.iter();
        nevers
            .map(|n| {
                let (line, file) = self.source.spot(n.at);
                (n.label.clone(), line, file)
            })
            .collect()
    }

    pub fn services(&self) -> &[String] {
        &self.program.services
    }

    /// The files with what exists before a test, each from the folder of the file that says it.
    pub fn setups(&self) -> impl Iterator<Item = PathBuf> + '_ {
        let files = self.program.files.iter();
        files.map(|(at, name)| self.source.dir_of(*at).join(name))
    }

    /// Whether it says where something of the service is read.
    pub fn reads_service(&self) -> bool {
        self.program.readings.iter().any(|r| r.of.is_some())
    }

    /// The steps of a scenario, each with its line and its text.
    /// `kind` is the database that their SQL is for.
    pub fn scenes(&self, i: usize, kind: DatabaseKind) -> Vec<(usize, String, Scenic)> {
        let steps = self.program.scenarios[i].steps.iter();
        steps
            .map(|s| {
                let place = self.source.place(s.at);
                let scene = match &s.kind {
                    SceneKind::Calls(all) => Scenic::Calls(
                        (all.iter())
                            .map(|(f, id)| self.begins(*f, id.as_deref(), kind))
                            .collect(),
                    ),
                    SceneKind::Called(p) => Scenic::Provider(self.stands_for(*p), None),
                    SceneKind::Answers(p, word) => {
                        Scenic::Provider(self.stands_for(*p), Some(word.clone()))
                    }
                    SceneKind::Until(_, within) => Scenic::Until(*within),
                    SceneKind::Expect { .. } => Scenic::Expect,
                };
                (place.line, place.text, scene)
            })
            .collect()
    }

    /// The file of `providers/` that stands for a provider.
    fn stands_for(&self, provider: usize) -> Option<String> {
        let mut all = self.program.stand_ins.iter();
        let found = all.find(|s| s.provider == provider && !s.has_modes)?;
        Some(found.name.clone())
    }

    /// What `run` serves while it makes a scenario: each file, holding its calls when the
    /// scenario says what it answers.
    pub fn stand_ins(&self, i: usize) -> Vec<StandIn> {
        let steps = &self.program.scenarios[i].steps;
        let speaks = |provider: usize| {
            steps.iter().any(|s| match &s.kind {
                SceneKind::Called(p) | SceneKind::Answers(p, _) => *p == provider,
                _ => false,
            })
        };
        let of = |s: &super::program::StandIn| {
            let file = self.providers.get(&s.name)?;
            Some(StandIn {
                name: s.name.clone(),
                env_var: file.env_var.clone(),
                routes: file.routes.clone(),
                holds: speaks(s.provider),
            })
        };
        self.program.stand_ins.iter().filter_map(of).collect()
    }

    fn begins(&self, flow: usize, id: Option<&str>, kind: DatabaseKind) -> Begins {
        let flow = &self.program.flows[flow];
        let r = match &flow.trigger {
            Some(Trigger::Request(r)) => r,
            Some(Trigger::Sql(sql)) => {
                let mut ids = Vec::new();
                let query = bound(kind, sql, id, &mut ids);
                return Begins::Sql { query, ids };
            }
            Some(Trigger::Command(all)) => {
                return Begins::Command {
                    all: all.clone(),
                    id: id.map(String::from),
                };
            }
            None => {
                let passes = flow.passes.as_deref();
                if let Some(seconds) = passes.and_then(seconds) {
                    return Begins::Passes(seconds);
                }
                let name = flow.name.as_deref().unwrap_or("it");
                return Begins::Nothing(format!(
                    "nothing tells how a test makes '{}' begin: write `trigger({name}, POST(...))`, \
                     `trigger({name}, sql('...'))` or `trigger({name}, command('...'))`",
                    flow.label
                ));
            }
        };
        Begins::Request(Sends {
            method: match r.method {
                "PUT" => HttpMethod::Put,
                "PATCH" => HttpMethod::Patch,
                "DELETE" => HttpMethod::Delete,
                _ => HttpMethod::Post,
            },
            path: text_of(&r.path, id),
            body: r.body.as_ref().map(|b| json_of(b, id)),
            persona: r.who.persona.clone(),
            headers: (r.who.headers.iter())
                .map(|(name, value)| (name.to_ascii_lowercase(), text_of(value, id)))
                .collect(),
        })
    }

    /// The question of what the design answers to the calls of a scenario, when these are the
    /// answers known so far.
    pub fn answers(
        &self,
        i: usize,
        known: &BTreeMap<usize, BTreeSet<Vec<bool>>>,
    ) -> (Vec<(String, String)>, &str) {
        let all = self.model.scenarios.as_ref().expect("it has scenarios");
        let ask = &all.answers[i];
        let modules = vec![
            (format!("{}.tla", ask.module), ask.with(known)),
            (format!("{}.tla", all.module), all.tla.clone()),
            (format!("{}.tla", self.model.module), self.model.tla.clone()),
        ];
        (modules, &ask.cfg)
    }

    /// The answer in the state that the question found.
    pub fn read_answers(&self, i: usize, state: &[(String, String)]) -> Option<(usize, Vec<bool>)> {
        self.model.scenarios.as_ref()?.answers[i].read(state)
    }
}
