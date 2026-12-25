//! The scenarios of a flow file as a test needs them: what each step sends.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value as Json;

use super::FlowFile;
use super::look::{json_of, text_of};
use super::program::SceneKind;
use crate::spec::HttpMethod;

/// A step of a scenario.
pub(crate) enum Scenic {
    /// The name of each flow that begins, and its request when one starts it.
    Calls(Vec<(String, Option<Sends>)>),
    /// Something of a provider.
    Provider,
    Until,
    Expect,
}

pub(crate) struct Sends {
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

    /// Each `never`, with its line.
    pub fn nevers(&self) -> Vec<(String, usize)> {
        let nevers = self.program.nevers.iter();
        nevers
            .map(|n| (n.label.clone(), self.source.place(n.at).line))
            .collect()
    }

    pub fn services(&self) -> &[String] {
        &self.program.services
    }

    /// The files with what exists before a test, from the folder of this one.
    pub fn setups(&self) -> impl Iterator<Item = &str> {
        self.program.files.iter().map(|(_, name)| name.as_str())
    }

    /// Whether it says where something of the service is read.
    pub fn reads_service(&self) -> bool {
        self.program.readings.iter().any(|r| r.of.is_some())
    }

    /// The steps of a scenario, each with its line and its text.
    pub(crate) fn scenes(&self, i: usize) -> Vec<(usize, String, Scenic)> {
        let steps = self.program.scenarios[i].steps.iter();
        steps
            .map(|s| {
                let place = self.source.place(s.at);
                let scene = match &s.kind {
                    SceneKind::Calls(all) => Scenic::Calls(
                        (all.iter())
                            .map(|(f, id)| self.sends(*f, id.as_deref()))
                            .collect(),
                    ),
                    SceneKind::Called(_) | SceneKind::Answers(..) => Scenic::Provider,
                    SceneKind::Until(_) => Scenic::Until,
                    SceneKind::Expect { .. } => Scenic::Expect,
                };
                (place.line, place.text.to_string(), scene)
            })
            .collect()
    }

    fn sends(&self, flow: usize, id: Option<&str>) -> (String, Option<Sends>) {
        let flow = &self.program.flows[flow];
        let request = flow.request.as_ref().map(|r| Sends {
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
        });
        (flow.label.clone(), request)
    }

    /// The question of what the design answers to the calls of a scenario, when these are the
    /// answers known so far.
    pub(crate) fn answers(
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
    pub(crate) fn read_answers(
        &self,
        i: usize,
        state: &[(String, String)],
    ) -> Option<(usize, Vec<bool>)> {
        self.model.scenarios.as_ref()?.answers[i].read(state)
    }
}
