//! What a run of a flow file found, for people and for programs (`flow-run.json`, a public
//! format: section 6.4.2 of the contract).
//!
//! Everything about the service comes from the evidence of the run (`steps.jsonl`), which was
//! redacted on its way to the disk.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cause::Cause;
use crate::config::DatabaseKind;
use crate::exit::{EXIT_FAIL, EXIT_INCONCLUSIVE, EXIT_INVALID_INPUT, EXIT_OK};
use crate::flow::FlowFile;
use crate::flow::look::{NotRead, Read, Said, Seen, Verdict};
use crate::interleave::InterleaveSummary;
use crate::redact;
use crate::runner::{Outcome, RunResult};

use super::{plan::Plan, seen_in};

/// Version of `flow-run.json`.
const VERSION: u32 = 1;
/// The most of a body that a person is shown.
const BODY_SHOWN: usize = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    /// Nobody knows: the environment, a limit, or nothing that could be read.
    Inconclusive,
    /// It needs something that `run` does not do.
    NotRun,
    /// The file is wrong: the design does not follow this path.
    Invalid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Scenario,
    Regression,
    Expect,
    Until,
}

/// A sentence of the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Place {
    pub text: String,
    pub file: String,
    pub line: usize,
}

/// Where the proof is: a line of `steps.jsonl`, from the folder of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Evidence {
    pub scenario: String,
    pub file: String,
    /// The `step` of the line.
    pub step: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FlowRun {
    pub version: u32,
    pub experimental: bool,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    pub status: Status,
    pub exit_code: u8,
    /// Folder of the report and of the evidence.
    pub out: String,
    pub scenarios: Vec<ScenarioRun>,
    /// Each `never` of the file, over all the scenarios that ran.
    pub rules: Vec<RuleRun>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScenarioRun {
    /// As in `check`, for `--name`.
    pub name: String,
    #[serde(flatten)]
    pub place: Place,
    pub kind: Kind,
    pub status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<Cause>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// How the requests of a `together` were ordered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order: Option<Order>,
    pub steps: Vec<StepRun>,
    /// Its `expect`s and `until`s.
    pub claims: Vec<ClaimRun>,
    pub rules: Vec<ScenarioRule>,
    /// Fields that nothing could read.
    pub not_read: Vec<NotRead>,
    pub warnings: Vec<String>,
    /// `steps.jsonl` and `replay.html`, from the folder of the report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replay: Option<String>,
    /// What its services wrote, when it did not pass.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub logs: Vec<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "by", rename_all = "snake_case")]
pub enum Order {
    Postgres(Chosen),
    Mysql(Chosen),
    /// The requests were sent together, and went as they arrived.
    Chance {
        times: usize,
        why: String,
    },
}

/// anabasis chose which request goes at each command of the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Chosen {
    /// Clean runs, each in another order.
    pub times: usize,
    /// Each request was stopped before each of its commands, with another one going first.
    pub every_switch: bool,
    /// The order of the run that this result describes, by request, from 1.
    pub orders: Vec<Vec<usize>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StepRun {
    pub line: usize,
    pub text: String,
    /// `ok`, `wrong`, `error` or `not_reached`.
    pub result: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub calls: Vec<Call>,
    /// What the service asked a provider, and what it was told.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<Asked>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Asked {
    pub name: String,
    /// `method`, `path` and `body`.
    pub call: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// `status` and `body`.
    #[serde(skip_serializing_if = "Value::is_null")]
    pub reply: Value,
}

/// What made a flow begin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Call {
    /// `http`, `sql`, `command` or `clock`.
    #[serde(default)]
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    /// The texts of `$1`, `$2`...
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// How much time passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seconds: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub body: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub response: Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ClaimRun {
    pub kind: Kind,
    #[serde(flatten)]
    pub place: Place,
    /// `held`, `broken`, `not_checked` or `not_reached`.
    pub status: &'static str,
    /// The service was read, and said yes or no.
    pub seen: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub found: Option<String>,
    pub read: Vec<Read>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

/// A `never` in one scenario.
#[derive(Debug, Clone, Serialize)]
pub struct ScenarioRule {
    #[serde(flatten)]
    pub place: Place,
    /// `held`, `not_tried`, `broken`, `not_checked` or `not_reached`.
    pub status: &'static str,
    pub seen: bool,
    /// Each way in which it could be broken, and whether the service came close to it.
    #[serde(skip)]
    tried: Vec<bool>,
    /// How many times the service was looked at, and how many of them could tell.
    pub looks: usize,
    pub checked: usize,
    /// What it read in the last look that says its `status`.
    pub read: Vec<Read>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Evidence>,
}

/// A `never` over all the scenarios.
#[derive(Debug, Clone, Serialize)]
pub struct RuleRun {
    #[serde(flatten)]
    pub place: Place,
    pub status: &'static str,
    /// How many scenarios say each `status`.
    pub scenarios: BTreeMap<&'static str, usize>,
    pub seen: bool,
    pub read: Vec<Read>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    pub evidence: Vec<Evidence>,
}

fn word(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Held => "held",
        Verdict::Broken => "broken",
        Verdict::NotChecked => "not_checked",
    }
}

/// What a rule may be, from what says the least. One thing that is not good is enough.
const RULE: [&str; 5] = ["not_reached", "not_tried", "held", "not_checked", "broken"];

fn rank(status: &str) -> usize {
    (RULE.iter().position(|s| *s == status)).expect("it is one of them")
}

/// Adds what another look, or another scenario, came close to.
fn add_tried(all: &mut Vec<bool>, more: &[bool]) {
    all.resize(all.len().max(more.len()), false);
    all.iter_mut().zip(more).for_each(|(all, one)| *all |= one);
}

/// `held` only when the service came close to each way of breaking the rule.
fn held(tried: &[bool]) -> &'static str {
    match !tried.is_empty() && tried.iter().all(|t| *t) {
        true => "held",
        false => "not_tried",
    }
}

fn read_by(seen: &Seen, said: &Said) -> Vec<Read> {
    let of = |r: &&Read| said.looked_at.contains(&r.what);
    seen.reads.iter().filter(of).cloned().collect()
}

/// The lines of `steps.jsonl`.
fn lines(file: &Path) -> Result<Vec<Value>> {
    let text = std::fs::read_to_string(file)
        .with_context(|| format!("failed to read '{}'", file.display()))?;
    let lines = text.lines().map(serde_json::from_str);
    lines
        .collect::<Result<_, _>>()
        .with_context(|| format!("'{}' is not evidence", file.display()))
}

/// Whether the environment was up, and the run began.
pub(super) fn began(file: &Path) -> Result<bool> {
    Ok(lines(file)?.iter().any(|l| l["type"] == "environment"))
}

fn relative(path: &Path, out: &Path) -> String {
    let path = path.strip_prefix(out).unwrap_or(path);
    path.to_string_lossy().replace('\\', "/")
}

impl Call {
    fn shown(&self) -> String {
        match self.by.as_str() {
            "sql" => {
                let with = match self.with.is_empty() {
                    true => String::new(),
                    false => format!(" with {:?}", self.with),
                };
                format!("SQL {}{with}", self.sql.as_deref().unwrap_or("?"))
            }
            "command" => format!("$ {}", self.command.join(" ")),
            "clock" => format!("the clock goes on {} s", self.seconds.unwrap_or(0)),
            _ => {
                let body = match &self.body {
                    Value::Null => String::new(),
                    body => format!(" {}", short(body)),
                };
                let who = (self.persona.as_ref()).map_or(String::new(), |p| format!(" as {p}"));
                let of = |t: &Option<String>| t.clone().unwrap_or("?".into());
                format!("{} {}{who}{body}", of(&self.method), of(&self.path))
            }
        }
    }
}

pub(super) fn calls_of(line: &Value) -> Vec<Call> {
    if line["type"] == "clock" {
        return vec![Call {
            by: "clock".into(),
            seconds: line["sent"]["action"]["advance"]["seconds"].as_i64(),
            status: line["received"]["status"].as_u64().map(|s| s as u16),
            response: line["received"]["body"].clone(),
            ..Call::default()
        }];
    }
    let one = |sent: &Value, received: &Value| {
        let call: Option<Call> = serde_json::from_value(sent.clone()).ok();
        call.map(|call| Call {
            by: match (&call.sql, call.command.is_empty()) {
                (Some(_), _) => "sql".into(),
                (None, false) => "command".into(),
                (None, true) => "http".into(),
            },
            status: received["status"].as_u64().map(|s| s as u16),
            response: match &received["body"] {
                Value::Null if received["done"].is_null() => received["error"].clone(),
                Value::Null => received["done"].clone(),
                body => body.clone(),
            },
            ..call
        })
    };
    match (&line["sent"], &line["received"]) {
        (Value::Array(sent), received) => (sent.iter().enumerate())
            .filter_map(|(k, sent)| one(sent, &received[k]))
            .collect(),
        (sent, received) => one(sent, received).into_iter().collect(),
    }
}

impl ScenarioRun {
    pub(super) fn new(file: &FlowFile, stem: &str, i: usize) -> Self {
        let (text, line, regression) = file.scenario_text(i);
        let place = |(text, line, other): (String, usize, Option<String>)| Place {
            text,
            file: other.unwrap_or_else(|| file.label().to_string()),
            line,
        };
        let scenario_file = file.scenario_file(i);
        let steps = file.scenes(i, DatabaseKind::default());
        ScenarioRun {
            name: format!("{stem}.{}", file.scenario_name(i)),
            place: place((text, line, scenario_file.clone())),
            kind: match regression {
                true => Kind::Regression,
                false => Kind::Scenario,
            },
            status: Status::NotRun,
            cause: None,
            message: None,
            order: None,
            claims: (steps.iter())
                .filter_map(|(line, text, scene)| {
                    let kind = match scene {
                        crate::flow::Scenic::Until(_) => Kind::Until,
                        crate::flow::Scenic::Expect => Kind::Expect,
                        _ => return None,
                    };
                    Some(ClaimRun {
                        kind,
                        place: place((text.clone(), *line, scenario_file.clone())),
                        status: "not_reached",
                        seen: false,
                        expected: None,
                        found: None,
                        read: Vec::new(),
                        why: None,
                        evidence: None,
                    })
                })
                .collect(),
            steps: (steps.into_iter())
                .map(|(line, text, _)| StepRun {
                    line,
                    text,
                    result: "not_reached",
                    calls: Vec::new(),
                    provider: None,
                })
                .collect(),
            rules: (file.nevers().into_iter())
                .map(|never| ScenarioRule {
                    place: place(never),
                    status: "not_reached",
                    seen: false,
                    tried: Vec::new(),
                    looks: 0,
                    checked: 0,
                    read: Vec::new(),
                    why: None,
                    evidence: None,
                })
                .collect(),
            not_read: Vec::new(),
            warnings: Vec::new(),
            evidence: None,
            replay: None,
            logs: Vec::new(),
            duration_ms: 0,
        }
    }

    pub(super) fn stop(&mut self, status: Status, cause: Option<Cause>, why: String) {
        self.status = status;
        self.cause = cause;
        self.message = Some(redact::text(&why, &[]));
    }

    /// Takes what a run found. `of_step` says of which step of the scenario each step was.
    pub(super) fn fill(
        &mut self,
        plan: &Plan,
        i: usize,
        of_step: &[Option<usize>],
        result: &RunResult,
        out: &Path,
    ) -> Result<()> {
        let mut fresh = plan.blank(i);
        fresh.warnings.append(&mut self.warnings);
        *self = fresh;
        self.duration_ms = u64::try_from(result.duration_ms).unwrap_or(u64::MAX);
        self.cause = result.cause;
        self.message = (result.outcome != Outcome::Pass).then(|| result.summary.clone());
        self.status = match result.outcome {
            Outcome::Pass => Status::Passed,
            Outcome::Fail => Status::Failed,
            Outcome::Inconclusive => Status::Inconclusive,
        };
        self.warnings.extend(result.warning.clone());
        self.replay = result.replay.as_deref().map(|p| relative(p, out));
        if result.outcome != Outcome::Pass {
            let logs = (plan.services())
                .map(|name| result.evidence_dir.join(format!("service-{name}.log")))
                .filter(|log| log.metadata().is_ok_and(|m| m.len() > 0));
            self.logs = logs.map(|log| relative(&log, out)).collect();
        }
        if !result.steps_file.is_file() {
            return Ok(());
        }
        let file = relative(&result.steps_file, out);
        self.evidence = Some(file.clone());
        for line in lines(&result.steps_file)? {
            let step = line["step"].as_u64().unwrap_or(0);
            let at = (step as usize).checked_sub(1).and_then(|s| of_step.get(s));
            let at = at.copied().flatten();
            if let Some(at) = at {
                let of = &mut self.steps[at];
                of.result = match line["verdict"].as_str() {
                    Some("match") => "ok",
                    Some("mismatch") => "wrong",
                    _ => "error",
                };
                match line["type"].as_str() {
                    Some("look") => {
                        for held in line["received"]["still_held"]
                            .as_array()
                            .into_iter()
                            .flatten()
                        {
                            let text = |v: &Value| v.as_str().unwrap_or("?").to_string();
                            self.warnings.push(format!(
                                "line {}: '{}' still held {} {} when this gave up. An instance that \
                                 takes one message at a time takes no other until that is answered: \
                                 for two at once, name two instances in `service(...)`",
                                of.line,
                                text(&held["provider"]),
                                text(&held["call"]["method"]),
                                text(&held["call"]["path"]),
                            ));
                        }
                    }
                    Some("provider") => {
                        let (sent, received) = (&line["sent"], &line["received"]);
                        of.provider = Some(Asked {
                            name: sent["provider"].as_str().unwrap_or_default().into(),
                            call: received["call"].clone(),
                            answer: sent["answer"].as_str().map(String::from),
                            reply: received["reply"].clone(),
                        })
                        .filter(|asked| !asked.call.is_null());
                        self.late(&received["responses"], of_step);
                    }
                    _ => of.calls = calls_of(&line),
                }
            }
            if let Some(seen) = seen_in(&line) {
                let evidence = Evidence {
                    scenario: self.name.clone(),
                    file: file.clone(),
                    step,
                };
                self.take(at, seen, &evidence);
            }
        }
        self.tell_of_limits(plan.has_rate_limit);
        self.hold_to_proof();
        Ok(())
    }

    /// A 429 counts as a refusal of the design, and most often the rule of the design never ran.
    pub(super) fn tell_of_limits(&mut self, has_rate_limit: bool) {
        let hint = match has_rate_limit {
            false => {
                "`http_rate_limit: { max, per_ms }` in anabasis.yaml makes `run` keep to the limit"
            }
            true => {
                "it came with `http_rate_limit` in anabasis.yaml, so its `max` or `per_ms` may not \
                 be what the service takes, or the limit is another one, or more calls went at \
                 once than it takes"
            }
        };
        for step in &self.steps {
            let http = step.calls.iter().filter(|c| c.by == "http");
            for call in http.filter(|c| c.status == Some(429)) {
                let warning = format!(
                    "line {}: {} {} was answered 429. A rate limit may have said it, and not the \
                     rule that the design has there: {hint}",
                    step.line,
                    call.method.as_deref().unwrap_or_default(),
                    call.path.as_deref().unwrap_or_default(),
                );
                if !self.warnings.contains(&warning) {
                    self.warnings.push(warning);
                }
            }
        }
    }

    /// Responses to calls of steps before, which a stand-in held.
    fn late(&mut self, responses: &Value, of_step: &[Option<usize>]) {
        for r in responses.as_array().into_iter().flatten() {
            let number = |name: &str| r[name].as_u64().map(|n| n as usize);
            let step = number("step").and_then(|s| *of_step.get(s.checked_sub(1)?)?);
            let (Some(step), Some(request)) = (step, number("request")) else {
                continue;
            };
            let line = self.steps[step].line;
            let Some(call) = self.steps[step].calls.get_mut(request) else {
                continue;
            };
            call.status = r["status"].as_u64().map(|s| s as u16);
            call.response = match &r["body"] {
                Value::Null if !r["done"].is_null() => r["done"].clone(),
                Value::Null => r["error"].clone(),
                body => body.clone(),
            };
            if r["done"].is_null() && call.status.is_none_or(|s| s >= 500) {
                let status = call.status.map_or("nothing".into(), |s| s.to_string());
                self.warnings.push(format!(
                    "line {line}: the service answered {status} once the provider had answered"
                ));
            }
        }
    }

    fn take(&mut self, at: Option<usize>, seen: Seen, evidence: &Evidence) {
        // The first look only compares the start.
        let claim = at.and_then(|at| {
            let line = &self.steps[at];
            let same = |c: &&mut ClaimRun| {
                c.place.line == line.line && c.place.text == line.text && c.status == "not_reached"
            };
            self.claims.iter_mut().find(same)
        });
        if let (Some(claim), Some(said)) = (claim, &seen.claim) {
            claim.status = word(said.verdict);
            claim.seen = said.verdict != Verdict::NotChecked;
            claim.expected.clone_from(&said.expected);
            claim.found.clone_from(&said.found);
            claim.read = read_by(&seen, said);
            claim.why.clone_from(&said.why);
            claim.evidence = Some(evidence.clone());
        }
        for (rule, said) in self.rules.iter_mut().zip(&seen.rules) {
            rule.looks += 1;
            if said.verdict != Verdict::NotChecked {
                rule.checked += 1;
                rule.seen = true;
            }
            let came_close = rule.tried.contains(&true);
            add_tried(&mut rule.tried, &said.tried);
            let status = match said.verdict {
                Verdict::Held => held(&rule.tried),
                other => word(other),
            };
            // Once that nobody can tell is enough for it not to be held.
            if rule.status == "broken" || rank(status) < rank(rule.status) {
                continue;
            }
            // A look that came close shows more than the ones after it.
            let close = came_close && !said.tried.contains(&true);
            if close && rule.status == status && said.verdict == Verdict::Held {
                continue;
            }
            rule.status = status;
            rule.read = read_by(&seen, said);
            rule.why.clone_from(&said.why);
            rule.evidence = Some(evidence.clone());
        }
        self.not_read = seen.not_read;
    }

    /// A green needs that something of what it says was read in a row that is there.
    fn hold_to_proof(&mut self) {
        let unchecked = self.claims.iter().filter(|c| c.status == "not_checked");
        let unchecked: Vec<String> = unchecked
            .map(|c| {
                let why = c.why.as_deref().unwrap_or_default();
                format!(
                    "not checked, line {}: `{}`: {why}",
                    c.place.line, c.place.text
                )
            })
            .collect();
        if self.status == Status::Passed {
            let real = |read: &[Read]| read.iter().any(|r| !r.no_row);
            let said = match self.claims.is_empty() {
                true => self.rules.iter().any(|r| r.seen),
                false => self.claims.iter().any(|c| c.seen),
            };
            let any_row = (self.claims.iter()).any(|c| real(&c.read))
                || self.rules.iter().any(|r| real(&r.read));
            if !(said && any_row) {
                let what = match (said, self.claims.is_empty()) {
                    (true, _) => "no row that it is about is in the service",
                    (false, true) => "no `never` could be read in the service",
                    (false, false) => "nothing that it expects could be read in the service",
                };
                self.status = Status::Inconclusive;
                self.cause = Some(Cause::Spec);
                self.message = Some(format!(
                    "nothing failed, but {what}, so this shows nothing: see `readFrom`"
                ));
            }
        }
        self.warnings.extend(unchecked);
    }

    /// For the terminal.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let (mark, word) = match self.status {
            Status::Passed => ("✓", "passed"),
            Status::Failed => ("✗", "FAILED"),
            Status::Inconclusive => ("?", "INCONCLUSIVE"),
            Status::NotRun => ("-", "NOT RUN"),
            Status::Invalid => ("!", "INVALID"),
        };
        let _ = writeln!(
            out,
            "{mark} {} — {word}  ({}:{})",
            self.place.text, self.place.file, self.place.line
        );
        if self.status != Status::Passed {
            let at = (self.steps.iter()).find(|s| s.result == "wrong" || s.result == "error");
            if let Some(at) = at {
                let _ = writeln!(out, "    {}:{}  {}", self.place.file, at.line, at.text);
            }
            let broken = self.rules.iter().filter(|r| r.status == "broken");
            let mut told = false;
            for r in broken {
                told = true;
                let _ = writeln!(
                    out,
                    "    never '{}' ({}:{}) happened",
                    r.place.text, r.place.file, r.place.line
                );
                push_reads(&mut out, &r.read);
            }
            for c in self.claims.iter().filter(|c| c.status == "broken") {
                told = true;
                match (&c.expected, &c.found) {
                    (Some(expected), Some(found)) => {
                        let _ = writeln!(out, "    expected {expected}, found {found}");
                    }
                    _ => out.push_str("    it did not come true\n"),
                }
                push_reads(&mut out, &c.read);
            }
            if let Some(message) = self.message.as_ref().filter(|_| !told) {
                let _ = writeln!(out, "    {message}");
            }
            if self.steps.iter().any(|s| !s.calls.is_empty()) {
                out.push_str("    calls\n");
            }
            for step in &self.steps {
                let line = step.line;
                if let Some(asked) = &step.provider {
                    let text = |name: &str| asked.call[name].as_str().unwrap_or("?");
                    let answer = match &asked.answer {
                        Some(word) => {
                            format!(
                                "'{word}' ({} {})",
                                asked.reply["status"],
                                short(&asked.reply["body"])
                            )
                        }
                        None => "held".into(),
                    };
                    let _ = writeln!(
                        out,
                        "      line {line}  {} ← {} {} {} → {answer}",
                        asked.name,
                        text("method"),
                        text("path"),
                        short(&asked.call["body"])
                    );
                }
                for c in &step.calls {
                    let status = match (c.status, c.by.as_str()) {
                        (Some(s), _) => s.to_string(),
                        (None, "http") => "no answer".into(),
                        (None, _) => String::new(),
                    };
                    let (what, response) = (c.shown(), short(&c.response));
                    let _ = writeln!(out, "      line {line}  {what} → {status} {response}");
                }
            }
        } else {
            let mut read = BTreeSet::new();
            let claims = self.claims.iter().flat_map(|c| &c.read);
            read.extend(claims.map(|r| format!("{} = {}", r.what, r.value)));
            if !read.is_empty() {
                let read: Vec<_> = read.into_iter().collect();
                let _ = writeln!(out, "    read {}", read.join(", "));
            }
            let of = |status: &str| self.rules.iter().filter(|r| r.status == status).count();
            let untried = match of("not_tried") {
                0 => String::new(),
                n => format!(", {n} not put to the test"),
            };
            let (held, all) = (of("held"), self.rules.len());
            let _ = writeln!(out, "    {held} of {all} `never` held{untried}");
        }
        match &self.order {
            Some(order @ (Order::Postgres(chosen) | Order::Mysql(chosen))) => {
                let Chosen { times, orders, .. } = chosen;
                let database = match order {
                    Order::Mysql(_) => "MySQL",
                    _ => "Postgres",
                };
                let every = match chosen.every_switch {
                    true => ", with every single switch",
                    false => "",
                };
                let _ = writeln!(out, "    order: chosen in {database}, {times} runs{every}");
                if self.status == Status::Failed {
                    let _ = writeln!(out, "      it fails in the order {orders:?}");
                }
            }
            Some(Order::Chance { times, why }) => {
                let _ = writeln!(
                    out,
                    "    order: by chance, {times} time(s), because {why}. It depends on who \
                     arrives first: `--tries N` repeats it"
                );
            }
            None => {}
        }
        for r in self.rules.iter().filter(|r| r.status == "not_checked") {
            let why = r.why.as_deref().unwrap_or_default();
            let _ = writeln!(out, "    not checked: never '{}': {why}", r.place.text);
        }
        for w in &self.warnings {
            let _ = writeln!(out, "    warning: {w}");
        }
        for log in &self.logs {
            let _ = writeln!(out, "    log:    {log}");
        }
        if let (Some(replay), true) = (&self.replay, self.status != Status::Passed) {
            let _ = writeln!(out, "    replay: {replay}");
            let _ = writeln!(
                out,
                "    again:  anabasis run {} --name '{}'",
                self.place.file, self.name
            );
        }
        out
    }
}

fn push_reads(out: &mut String, reads: &[Read]) {
    for r in reads {
        let row = if r.no_row { "  (there is no row)" } else { "" };
        let _ = writeln!(out, "      {} = {}  ← {}{row}", r.what, r.value, r.from);
    }
}

fn short(v: &Value) -> String {
    let text = match v {
        Value::Null => String::new(),
        other => other.to_string(),
    };
    match text.char_indices().nth(BODY_SHOWN) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text,
    }
}

impl Order {
    pub(super) fn controlled(kind: DatabaseKind, summary: &InterleaveSummary) -> Order {
        let chosen = Chosen {
            times: summary.schedules,
            every_switch: !summary.reach.is_empty() && summary.reach.iter().all(|r| r.complete()),
            orders: (summary.bursts.iter())
                .map(|b| b.report.order.clone())
                .collect(),
        };
        match kind {
            DatabaseKind::Postgres => Order::Postgres(chosen),
            DatabaseKind::Mysql => Order::Mysql(chosen),
        }
    }
}

impl FlowRun {
    pub(super) fn new(
        file: &FlowFile,
        label: String,
        sha: Option<String>,
        out: &Path,
        scenarios: Vec<ScenarioRun>,
    ) -> Self {
        let rules = (file.nevers().into_iter().enumerate())
            .map(|(n, (text, line, other))| {
                let all: Vec<&ScenarioRule> = scenarios.iter().map(|s| &s.rules[n]).collect();
                let mut tried = Vec::new();
                all.iter().for_each(|r| add_tried(&mut tried, &r.tried));
                let mut counts = BTreeMap::new();
                all.iter()
                    .for_each(|r| *counts.entry(r.status).or_insert(0) += 1);
                let worst = all.iter().map(|r| r.status).max_by_key(|s| rank(s));
                // One scenario may come close to one way of breaking it, and another to the other.
                let status = match worst.unwrap_or("not_reached") {
                    "held" | "not_tried" => held(&tried),
                    other => other,
                };
                let same: Vec<_> = match (all.iter()).any(|r| r.status == status) {
                    true => all.iter().filter(|r| r.status == status).collect(),
                    false => all.iter().filter(|r| r.tried.contains(&true)).collect(),
                };
                let of = same.first();
                RuleRun {
                    place: Place {
                        text,
                        file: other.unwrap_or_else(|| label.clone()),
                        line,
                    },
                    status,
                    scenarios: counts,
                    seen: all.iter().any(|r| r.seen),
                    read: of.map(|r| r.read.clone()).unwrap_or_default(),
                    why: of.and_then(|r| r.why.clone()),
                    evidence: same.iter().filter_map(|r| r.evidence.clone()).collect(),
                }
            })
            .collect();
        let has = |status: Status| scenarios.iter().any(|s| s.status == status);
        let (status, exit_code) = if has(Status::Invalid) {
            (Status::Invalid, EXIT_INVALID_INPUT)
        } else if has(Status::Failed) {
            (Status::Failed, EXIT_FAIL)
        } else if has(Status::Inconclusive) || has(Status::NotRun) {
            (Status::Inconclusive, EXIT_INCONCLUSIVE)
        } else {
            (Status::Passed, EXIT_OK)
        };
        FlowRun {
            version: VERSION,
            experimental: true,
            file: label,
            sha,
            status,
            exit_code,
            out: out.to_string_lossy().into_owned(),
            scenarios,
            rules,
        }
    }

    /// Each `never` over all the scenarios, for the terminal.
    pub fn render_rules(&self) -> String {
        let mut out = String::new();
        if self.rules.is_empty() {
            return out;
        }
        out.push_str("rules, over all the scenarios\n");
        for r in &self.rules {
            let (mark, word) = match r.status {
                "held" => ("✓", "held"),
                "not_tried" => (
                    "·",
                    "not put to the test: nothing came close to breaking it",
                ),
                "broken" => ("✗", "BROKEN"),
                "not_checked" => ("?", "NOT CHECKED"),
                _ => ("-", "not reached"),
            };
            let counts = r
                .scenarios
                .iter()
                .map(|(status, n)| format!("{status} {n}"));
            let counts = counts.collect::<Vec<_>>().join(", ");
            let _ = writeln!(
                out,
                "{mark} never '{}' — {word}  (scenarios: {counts})",
                r.place.text
            );
            if let Some(why) = r.why.as_ref().filter(|_| r.status == "not_checked") {
                let _ = writeln!(out, "    {why}");
            }
        }
        out
    }

    /// Writes `flow-run.json` in the folder of the evidence.
    pub(super) fn write(&self, out: &Path) -> Result<()> {
        let text = redact::redact_text(&serde_json::to_string_pretty(self)?);
        anabasis_core::files::write_atomic(&out.join("flow-run.json"), &text)
    }
}
