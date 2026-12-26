//! The action map: its file format, and what is refused in one.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_yaml::{Mapping, Value as Yaml};

use crate::spec::{
    Actor, FormalMode, FormalProbe, FormalSpec, MAX_FORMAL_HIDDEN, ObserveDefaults, ObserveSpec,
    Requires, StatusExpect, nothing_read, reads_something, validate_refused,
};

use super::names::name_problems;
use super::short_form::{full_step, wait_step};
use super::step_check::step_problems;

/// Internal steps the checker may place between two observations, unless `formal.hidden` says
/// another number. What makes them safe is the list of names; the number only bounds the search.
const DEFAULT_HIDDEN: u32 = 16;

/// How each action of the model happens when a test drives the service.
#[derive(Debug, Clone)]
pub struct ActionMap {
    /// Prefix used when generating reproduction `id` values.
    pub id_prefix: String,
    /// Optional `source:` metadata override copied into generated specs.
    pub source: Option<String>,
    /// `requires:` block copied into generated specs.
    pub requires: Requires,
    /// Base `formal:` block copied into generated specs.
    pub formal: FormalTemplate,
    /// Optional concurrent-grouping rules (`http_concurrent`).
    pub concurrency: ConcurrencyConfig,
    pub actions: BTreeMap<String, MappedAction>,
}

/// Who makes an action happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// The test asks the service for it.
    Call,
    /// The service does it by itself. The test can only wait for it, when the map says how.
    Internal,
    /// The test does it, standing in for something outside the service.
    Simulated,
}

/// One action of the model, as the map declares it.
#[derive(Debug, Clone)]
pub struct MappedAction {
    pub how: How,
    /// Step templates in the long form of a reproduction spec. Empty for an internal action
    /// without a wait, which leaves nothing to run.
    pub steps: Vec<Yaml>,
    /// The step of `steps` after which the action has happened, where it is observed.
    pub observed: usize,
    /// A 2xx may come without the action's effect: an idempotent replay, or a `202` answered
    /// before the work is done.
    pub effect_optional: bool,
    /// Statuses that mean the API refused the action. Any 4xx when left out.
    pub refused: Option<Vec<u16>>,
    /// Whether `explore` also asks for the action where the model forbids it. Turn it off when
    /// the model forbids it only to stay small, and the API may rightly accept it.
    pub try_forbidden: bool,
}

impl MappedAction {
    /// The one step of a call that is a single HTTP request.
    pub(crate) fn single_request(&self) -> Option<&Yaml> {
        match self.steps.as_slice() {
            [step] if self.how == How::Call => {
                (step.get("type").and_then(Yaml::as_str) == Some("http")).then_some(step)
            }
            _ => None,
        }
    }
}

/// The file as written, before the steps are read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MapFile {
    #[serde(default)]
    id_prefix: Option<String>,
    #[serde(default)]
    source: Option<String>,
    /// A reproduction spec whose `requires` and `formal` this map starts from.
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    requires: Yaml,
    #[serde(default)]
    formal: Yaml,
    #[serde(default)]
    concurrency: ConcurrencyConfig,
    #[serde(default)]
    calls: Mapping,
    #[serde(default)]
    internal: Vec<Yaml>,
    #[serde(default)]
    simulated: Mapping,
}

/// What a call may say besides its steps.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallOptions {
    #[serde(default)]
    effect_optional: bool,
    #[serde(default, with = "crate::spec::status_list::optional")]
    refused: Option<Vec<u16>>,
    #[serde(default = "default_true")]
    try_forbidden: bool,
    /// Lets a `GET` be a call, when it does change the service (a confirmation link).
    #[serde(default)]
    has_effect: bool,
}

const CALL_OPTIONS: [&str; 4] = ["effect_optional", "refused", "try_forbidden", "has_effect"];

fn default_true() -> bool {
    true
}

impl ActionMap {
    /// Reads and validates an action map from disk. `base` is relative to its directory, and the
    /// default `id_prefix` is its file name.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read action map {}", path.display()))?;
        let dir = path.parent().unwrap_or(Path::new("."));
        let name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("synth");
        Self::parse(&text, dir, name)
            .with_context(|| format!("invalid action map in {}", path.display()))
    }

    /// Parses and validates an action map given as text.
    pub fn parse_str(yaml: &str) -> Result<Self> {
        Self::parse(yaml, Path::new("."), "synth")
    }

    fn parse(yaml: &str, dir: &Path, default_prefix: &str) -> Result<Self> {
        let raw: Yaml = serde_yaml::from_str(yaml).context("failed to parse action map YAML")?;
        if let Some(old) = raw.get("actions") {
            bail!("{}", how_to_migrate(old));
        }
        let file: MapFile =
            serde_yaml::from_value(raw).context("failed to parse action map YAML")?;

        let (mut requires, mut formal) = match &file.base {
            Some(base) => {
                base_blocks(&dir.join(base)).with_context(|| format!("action map base '{base}'"))?
            }
            None => (Yaml::Null, Yaml::Null),
        };
        if file.formal.get("hidden_actions").is_some() {
            bail!(
                "action map formal.hidden_actions: list these actions under 'internal' instead, \
                 the only list of what the service does by itself"
            );
        }
        for (block, over) in [(&mut requires, file.requires), (&mut formal, file.formal)] {
            if !over.is_null() {
                merge(block, over);
            }
        }

        let mut map = Self {
            id_prefix: file.id_prefix.unwrap_or_else(|| default_prefix.to_string()),
            source: file.source,
            requires: block(requires).context("action map requires")?,
            formal: block(formal).context("action map formal")?,
            concurrency: file.concurrency,
            actions: BTreeMap::new(),
        };
        // Everything that is wrong at once: each error found one run at a time costs a run.
        let mut problems = Vec::new();
        for (section, bodies, read) in [
            (
                "calls",
                file.calls,
                call as fn(Yaml) -> Result<MappedAction>,
            ),
            ("simulated", file.simulated, simulated),
        ] {
            for (name, body) in bodies {
                let name = action_name(name, section)?;
                match read(body) {
                    Ok(action) => {
                        problems.extend(map.add(name, action).err().map(|e| e.to_string()))
                    }
                    Err(e) => problems.push(format!("{section}.{name}: {e:#}")),
                }
            }
        }
        for item in file.internal {
            let added = internal(item).and_then(|(name, action)| map.add(name, action));
            problems.extend(added.err().map(|e| format!("{e:#}")));
        }
        match map.check_hidden() {
            Ok(()) => {
                // What an action that could not be read saves is not known.
                let all_read = problems.is_empty();
                problems.extend(step_problems(&map, None));
                if all_read {
                    problems.extend(name_problems(&map));
                }
            }
            Err(e) => problems.push(e.to_string()),
        }
        refuse(&problems)?;
        map.validate()?;
        Ok(map)
    }

    fn add(&mut self, name: String, action: MappedAction) -> Result<()> {
        if self.actions.insert(name.clone(), action).is_some() {
            bail!(
                "'{name}' is there twice: an action is in one of calls, internal and \
                 simulated, once"
            );
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        if self.id_prefix.trim().is_empty() {
            bail!("action map id_prefix cannot be empty");
        }
        if self.actions.values().all(|a| a.steps.is_empty()) {
            bail!("action map must declare at least one action under 'calls' or 'simulated'");
        }
        self.check_reads_state()?;
        if let Some(defaults) = &self.formal.observe_defaults {
            for probe in &defaults.probes {
                if !self.formal.probes.contains_key(probe) {
                    bail!(
                        "action map formal.observe_defaults.probes references unknown probe '{probe}'"
                    );
                }
            }
        }
        Ok(())
    }

    /// `formal.hidden` only makes sense with actions to hide.
    fn check_hidden(&self) -> Result<()> {
        let internal = self.actions.values().any(|a| a.how == How::Internal);
        match self.formal.hidden {
            Some(0) if internal => bail!(
                "action map formal.hidden is 0, which leaves no room for the actions under \
                 'internal'. Remove it: the default is {DEFAULT_HIDDEN}"
            ),
            Some(hidden) if hidden > 0 && !internal => bail!(
                "action map formal.hidden is {hidden}, but no action is under 'internal'. List there \
                 what the service does by itself, or remove it"
            ),
            Some(hidden) if hidden > MAX_FORMAL_HIDDEN => {
                bail!("action map formal.hidden is {hidden}; the most is {MAX_FORMAL_HIDDEN}")
            }
            _ => {}
        }
        Ok(())
    }

    /// Refuses an action whose observation would read nothing: any service would conform.
    fn check_reads_state(&self) -> Result<()> {
        let formal = &self.formal;
        let defaults = formal.observe_defaults.iter().map(|d| &d.state);
        let initial = formal.initial.iter().map(|i| &i.state);
        if defaults
            .chain(initial)
            .any(|s| s.values().any(reads_something))
        {
            return Ok(());
        }
        for (name, action) in &self.actions {
            let own = action.steps.get(action.observed);
            let state = own.and_then(|step| step.get("observe")?.get("state").cloned());
            let state: Value = serde_yaml::from_value(state.unwrap_or_default())?;
            if !action.steps.is_empty() && !reads_something(&state) {
                bail!(
                    "{} (or take both from a spec with 'base')",
                    nothing_read(name)
                );
            }
        }
        Ok(())
    }

    /// Refuses names that `model` does not have: a typo would leave the action undriven.
    pub(crate) fn check_names(&self, declared: &[String]) -> Result<()> {
        match self.actions.keys().find(|name| !declared.contains(name)) {
            Some(unknown) => bail!(
                "action map: '{unknown}' is not an action of the model. Its actions are: {}.",
                declared.join(", ")
            ),
            None => Ok(()),
        }
    }

    /// Whether nothing in a test shows `action`: the service does it, and the map has no wait.
    pub(crate) fn is_silent(&self, action: &str) -> bool {
        let found = self.actions.get(action);
        found.is_some_and(|a| a.how == How::Internal && a.steps.is_empty())
    }

    /// Why no test made from this map can exercise the service with `action`, if that is so.
    pub(crate) fn cannot_exercise(&self, action: &str) -> Option<&'static str> {
        match self.actions.get(action) {
            None => Some("not in the action map"),
            Some(a) if a.how == How::Simulated => {
                Some("simulated: the test does it, so it says nothing about the service")
            }
            Some(_) if self.is_silent(action) => Some(
                "internal, and the map does not say how to see it: give it a wait under 'internal'",
            ),
            Some(_) => None,
        }
    }

    /// The `formal:` block of a spec made from this map. `silent_run` is the longest run of
    /// internal actions the spec leaves unobserved.
    pub(crate) fn formal_spec(
        &self,
        spec: String,
        cfg: Option<String>,
        silent_run: usize,
    ) -> FormalSpec {
        let internal = self.actions.iter().filter(|(_, a)| a.how == How::Internal);
        let hidden_actions: Vec<String> = internal.map(|(name, _)| name.clone()).collect();
        let tpl = self.formal.clone();
        let hidden = if hidden_actions.is_empty() {
            tpl.hidden
        } else {
            let run = u32::try_from(silent_run).unwrap_or(u32::MAX);
            let wanted = tpl.hidden.unwrap_or(DEFAULT_HIDDEN).max(run);
            Some(wanted.min(MAX_FORMAL_HIDDEN))
        };
        FormalSpec {
            spec,
            cfg,
            specification: tpl.specification,
            init: tpl.init,
            next: tpl.next,
            constants: tpl.constants,
            invariants: tpl.invariants,
            hidden,
            hidden_actions,
            stutter: tpl.stutter,
            limit: tpl.limit,
            constraints: tpl.constraints,
            mode: tpl.mode,
            probes: tpl.probes,
            observe_defaults: tpl.observe_defaults,
            initial: tpl.initial,
        }
    }
}

/// The error for all that is wrong with a map, one line each.
pub(crate) fn refuse(problems: &[String]) -> Result<()> {
    match problems {
        [] => Ok(()),
        [only] => bail!("{only}"),
        all => bail!("{} problems:\n  {}", all.len(), all.join("\n  ")),
    }
}

fn action_name(name: Yaml, section: &str) -> Result<String> {
    match name {
        Yaml::String(name) if !name.trim().is_empty() => Ok(name),
        _ => bail!("action map {section}: every key has to be the name of an action"),
    }
}

/// The steps of a body: `steps:`, or the body itself as the only step.
fn steps_of(mut body: Mapping) -> Result<Vec<Yaml>> {
    let steps = match body.remove("steps") {
        Some(Yaml::Sequence(steps)) => {
            if let Some((other, _)) = body.iter().next() {
                bail!(
                    "'{}' goes inside one of the steps",
                    other.as_str().unwrap_or("?")
                );
            }
            steps
        }
        Some(_) => bail!("'steps' has to be a list"),
        None if body.is_empty() => bail!("no step to run"),
        None => vec![Yaml::Mapping(body)],
    };
    let full = |(i, step)| full_step(step).with_context(|| format!("step {}", i + 1));
    steps.into_iter().enumerate().map(full).collect()
}

fn mapping(body: Yaml) -> Result<Mapping> {
    match body {
        Yaml::Mapping(map) => Ok(map),
        _ => bail!("write the step here, or a list of them under 'steps'"),
    }
}

/// The step with an `observe` of its own, which has to be one that `allowed` accepts, or `default`.
fn observed_step(steps: &[Yaml], default: usize, allowed: impl Fn(usize) -> bool) -> Result<usize> {
    let mut own = (0..steps.len()).filter(|&i| steps[i].get("observe").is_some());
    let Some(explicit) = own.next() else {
        return Ok(default);
    };
    if own.next().is_some() {
        bail!("only one step may have 'observe': the one after which the action has happened");
    }
    if !allowed(explicit) {
        bail!("'observe' has to be on a step after which the action has happened");
    }
    let observe = &steps[explicit]["observe"];
    if let Some(key) = ["action", "params", "burst"]
        .into_iter()
        .find(|key| observe.get(key).is_some())
    {
        bail!(
            "remove observe.{key}: the map already ties the step to its action. 'observe' is \
             only for 'probes' and 'state', when they are not the ones of formal.initial"
        );
    }
    Ok(explicit)
}

fn actors(steps: &[Yaml]) -> Result<Vec<Option<Actor>>> {
    steps.iter().map(Actor::of_yaml).collect()
}

fn call(body: Yaml) -> Result<MappedAction> {
    let mut body = mapping(body)?;
    let mut options = Mapping::new();
    for key in CALL_OPTIONS {
        if let Some(value) = body.remove(key) {
            options.insert(key.into(), value);
        }
    }
    let options: CallOptions = serde_yaml::from_value(Yaml::Mapping(options))?;
    validate_refused(options.refused.as_deref())?;
    let steps = steps_of(body)?;
    let mut actors = actors(&steps)?;
    if options.has_effect {
        let get = (0..steps.len()).rfind(|&i| {
            actors[i] == Some(Actor::Reader)
                && steps[i].get("type").and_then(Yaml::as_str) == Some("http")
                && steps[i].get("service").is_some()
        });
        let Some(get) = get else {
            bail!("has_effect is for a GET to the service, and there is none here");
        };
        actors[get] = Some(Actor::Service);
    }
    let last = |actor| actors.iter().rposition(|a| *a == Some(actor));
    let Some(request) = last(Actor::Service) else {
        if last(Actor::Test).is_some() {
            bail!(
                "no step asks the service for anything: the test itself does the action. Move it \
                 to 'simulated', which is reported apart from what the service was tested with"
            );
        }
        bail!(
            "it only reads, so nothing makes the action happen. If the service does it by itself \
             (a consumer, a job, a part of another request), write its name in the list \
             'internal', with a wait when a read can show it: internal: [Name] or internal: \
             [{{ Name: {{ sql: ..., expect: [...] }} }}]. If the test can cause it, write that \
             request here. (A GET that does change the service takes has_effect: true.)"
        );
    };
    if last(Actor::Test).is_some_and(|write| write > request) {
        bail!(
            "a step that writes as the test comes after the last request to the service, and \
             would change what is observed. Put it before the request, or in an action of its own"
        );
    }
    // A wait after the request is there because the answer comes before the effect.
    let is_wait = |i: &usize| steps[*i].get("type").and_then(Yaml::as_str) == Some("wait_until");
    let effect = (request + 1..steps.len()).rfind(is_wait).unwrap_or(request);
    let observed = observed_step(&steps, effect, |i| i >= request && actors[i].is_some())?;
    let status = steps[observed].get("expect").and_then(|e| e.get("status"));
    let status = status.and_then(|s| serde_yaml::from_value::<StatusExpect>(s.clone()).ok());
    if let Some(StatusExpect::OneOf(list)) = status.filter(StatusExpect::is_mixed)
        && options.refused.is_none()
        && let Some(refusal) = list.one_of.iter().find(|s| (400..500).contains(*s))
    {
        bail!(
            "expect accepts a success and {refusal}, and {refusal} can mean two things: the API \
             refused, and the action did not happen, or the action itself ends that way, such as a \
             withdrawal that the model records as rejected. Say which with refused, the list of \
             the statuses that are refusals: refused: [{refusal}], or refused: [] when none is. A \
             status left out of it does not tell whether the action happened: the values read do"
        );
    }
    if (options.effect_optional || options.refused.is_some())
        && steps[observed].get("type").and_then(Yaml::as_str) != Some("http")
    {
        bail!(
            "effect_optional and refused read the answer of the request that is observed, and this \
             call is observed at step {}, which is not a request",
            observed + 1
        );
    }
    Ok(MappedAction {
        how: How::Call,
        steps,
        observed,
        effect_optional: options.effect_optional,
        refused: options.refused,
        try_forbidden: options.try_forbidden,
    })
}

fn not_a_call(how: How, steps: Vec<Yaml>, observed: usize) -> MappedAction {
    MappedAction {
        how,
        steps,
        observed,
        effect_optional: false,
        refused: None,
        try_forbidden: false,
    }
}

fn simulated(body: Yaml) -> Result<MappedAction> {
    let body = mapping(body)?;
    if let Some(key) = CALL_OPTIONS.into_iter().find(|key| body.contains_key(key)) {
        bail!("'{key}' is about the answer of the service, so it only goes in 'calls'");
    }
    let steps = steps_of(body)?;
    let actors = actors(&steps)?;
    if actors.contains(&Some(Actor::Service)) {
        bail!("a step asks the service (a request, a command or a message): move it to 'calls'");
    }
    let Some(write) = actors.iter().rposition(|a| *a == Some(Actor::Test)) else {
        bail!(
            "it only reads, so nothing makes the action happen. If the service does it by itself, \
             write its name in the list 'internal'"
        );
    };
    let observed = observed_step(&steps, write, |i| actors[i] == Some(Actor::Test))?;
    Ok(not_a_call(How::Simulated, steps, observed))
}

fn internal(item: Yaml) -> Result<(String, MappedAction)> {
    let (name, wait) = match item {
        Yaml::String(name) => (name, None),
        Yaml::Mapping(map) if map.len() == 1 => {
            let (name, wait) = map.into_iter().next().expect("one entry");
            (action_name(name, "internal")?, Some(wait))
        }
        _ => bail!(
            "internal: every item is the name of an action, or 'Name: {{ <read> }}' \
             with the read that shows it"
        ),
    };
    let steps = match wait {
        None => Vec::new(),
        Some(wait) => {
            let step = wait_step(wait).with_context(|| format!("internal.{name}"))?;
            observed_step(std::slice::from_ref(&step), 0, |_| true)
                .with_context(|| format!("internal.{name}"))?;
            vec![step]
        }
    };
    Ok((name, not_a_call(How::Internal, steps, 0)))
}

/// Reads one of the blocks shared with reproduction specs. Left out, it is the default one.
fn block<T: DeserializeOwned + Default>(value: Yaml) -> Result<T> {
    match value {
        Yaml::Null => Ok(T::default()),
        value => Ok(serde_yaml::from_value(value)?),
    }
}

/// `requires` and `formal` of a reproduction spec. What may go unobserved is not taken: that is
/// what the map's own `internal` says.
fn base_blocks(path: &Path) -> Result<(Yaml, Yaml)> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut spec: Yaml = serde_yaml::from_str(&text)?;
    let Some(formal) = spec.get_mut("formal").and_then(Yaml::as_mapping_mut) else {
        bail!("it has to be a reproduction spec with a 'formal' block");
    };
    formal.remove("hidden");
    formal.remove("hidden_actions");
    let formal = Yaml::Mapping(std::mem::take(formal));
    Ok((spec.get("requires").cloned().unwrap_or_default(), formal))
}

/// Puts `over` on top of `base`: mappings merge key by key, and anything else is replaced. So are
/// a probe and a projection, which only make sense whole. A key set to `null` is taken out.
fn merge(base: &mut Yaml, over: Yaml) {
    let whole = |v: &Yaml| {
        ["type", "from"]
            .iter()
            .any(|k| v.get(k).is_some_and(Yaml::is_string))
    };
    match (base, over) {
        (Yaml::Mapping(base), Yaml::Mapping(over)) => {
            for (key, value) in over {
                if value.is_null() {
                    base.remove(&key);
                    continue;
                }
                match base.get_mut(&key) {
                    Some(old) if !whole(old) && !whole(&value) => merge(old, value),
                    _ => {
                        base.insert(key, value);
                    }
                }
            }
        }
        (base, over) => *base = over,
    }
}

/// The error for a map of anabasis v2, which had every action under `actions`.
fn how_to_migrate(old: &Yaml) -> String {
    let mut groups: [(&str, Vec<String>); 3] = [
        ("calls", vec![]),
        ("internal", vec![]),
        ("simulated", vec![]),
    ];
    for (name, body) in old.as_mapping().into_iter().flatten() {
        let steps = body.get("steps").and_then(Yaml::as_sequence);
        let actors: Vec<_> = steps.into_iter().flatten().map(Actor::of_yaml).collect();
        let has = |actor| {
            actors
                .iter()
                .any(|a| matches!(a, Ok(Some(found)) if *found == actor))
        };
        let group = match (has(Actor::Service), has(Actor::Test)) {
            (true, _) => 0,
            (_, true) => 2,
            _ => 1,
        };
        groups[group]
            .1
            .push(name.as_str().unwrap_or("?").to_string());
    }
    let mut text = "this action map has the format of anabasis v2 ('actions'). A map now says how \
                    each action happens. Going by the steps, yours would be:"
        .to_string();
    let notes = [
        "the test asks the service; drop observe.action and observe.params, the map fills them",
        "the service does it by itself; no steps, or the read to wait for",
        "the test does it in place of something outside the service",
    ];
    for ((section, names), note) in groups.iter().zip(notes) {
        if !names.is_empty() {
            text.push_str(&format!("\n  {section}: {}  # {note}", names.join(", ")));
        }
    }
    text.push_str(
        "\nformal.hidden_actions is now 'internal'. See section 5.4 of docs/contract.md.",
    );
    text
}

/// Optional base `formal:` configuration of an action map.
///
/// Mirrors [`crate::spec::FormalSpec`] while allowing `spec` to be omitted when supplied via
/// `--spec` on the CLI, and without `hidden_actions`: that is what `internal` lists.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormalTemplate {
    #[serde(default)]
    pub spec: Option<String>,
    #[serde(default)]
    pub cfg: Option<String>,
    #[serde(default)]
    pub specification: Option<String>,
    #[serde(default)]
    pub init: Option<String>,
    #[serde(default)]
    pub next: Option<String>,
    #[serde(default)]
    pub constants: BTreeMap<String, Value>,
    #[serde(default)]
    pub invariants: Vec<String>,
    #[serde(default)]
    pub hidden: Option<u32>,
    #[serde(default)]
    pub stutter: Option<bool>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub constraints: Option<bool>,
    #[serde(default)]
    pub mode: FormalMode,
    #[serde(default)]
    pub probes: BTreeMap<String, FormalProbe>,
    #[serde(default)]
    pub observe_defaults: Option<ObserveDefaults>,
    #[serde(default)]
    pub initial: Option<ObserveSpec>,
}

/// Rules for grouping consecutive HTTP trace steps into `http_concurrent`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConcurrencyConfig {
    /// Enables concurrent grouping without requiring `--concurrent` on the CLI.
    #[serde(default)]
    pub enabled: bool,
    /// TLA+ actions eligible to merge into `http_concurrent` when occurring
    /// consecutively in a trace. When empty and concurrency is enabled, any
    /// consecutive run of the same HTTP-mapped action is eligible.
    #[serde(default)]
    pub same_action_groups: Vec<String>,
}
