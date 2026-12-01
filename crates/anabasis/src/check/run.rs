//! Runs a model checker on a generated model until it finds nothing new.
//!
//! Each run stops at the first state whose `event` is not empty. The events
//! of that state go into `Seen` and the checker runs again, so every run
//! after the first explores until something it has not reported yet. The
//! last run finds nothing and explores the whole state space.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;

use super::model::Model;
use super::tla::{self, Event, EventKind};
use super::value::{self, Value};

/// Which model checker runs the models.
#[derive(Debug, Clone)]
pub enum Checker {
    /// `everystate`, with its `-json` output.
    Everystate { bin: PathBuf },
    /// TLC from `tla2tools.jar`, the reference.
    Tlc { java: PathBuf, jar: PathBuf },
}

impl Checker {
    pub fn name(&self) -> &'static str {
        match self {
            Checker::Everystate { .. } => "everystate",
            Checker::Tlc { .. } => "TLC",
        }
    }
}

/// One state of a counterexample.
#[derive(Debug, Clone)]
pub struct TraceState {
    pub vars: BTreeMap<String, Value>,
}

impl TraceState {
    /// `(process id, instance, action id)` of the step that led here; zeros
    /// for the initial state.
    pub fn step(&self) -> (usize, usize, usize) {
        let get = |f: &str| {
            self.vars
                .get("step")
                .and_then(|s| s.field(f))
                .and_then(|v| match v {
                    // A run of a model with symmetry is a model value.
                    Value::Str(s) => super::tla::run_number(s).map(|n| n as i64),
                    other => other.as_int(),
                })
                .unwrap_or(0) as usize
        };
        (get("p"), get("k"), get("a"))
    }
}

pub type Trace = Rc<Vec<TraceState>>;

#[derive(Debug, Clone)]
pub struct Found {
    pub event: Event,
    /// From the initial state to the step that did it.
    pub trace: Trace,
    /// For an `eventually` promise's counterexample, which goes on forever:
    /// `Some(None)` when nothing happens after the last state, `Some(Some(i))`
    /// when the behaviour goes from the last state back to state `i`.
    pub lasso: Option<Option<usize>>,
}

#[derive(Debug, Clone, Default)]
pub struct Exploration {
    pub found: Vec<Found>,
    pub runs: usize,
    /// Distinct states (as the fingerprint counts them) of the last run,
    /// which explores everything.
    pub distinct: u64,
}

struct Outcome {
    trace: Option<Vec<TraceState>>,
    distinct: u64,
    /// Where a liveness counterexample loops (see [`Found::lasso`]).
    lasso: Option<Option<usize>>,
}

/// A run cannot go on: the checker failed or printed something unexpected.
#[derive(Debug)]
pub struct RunError(pub String);

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RunError {}

const MAX_RUNS: usize = 10_000;

/// Writes the model into `dir` and runs `checker` on it until no run finds
/// anything new.
pub fn explore(model: &Model, dir: &Path, checker: &Checker) -> Result<Exploration, RunError> {
    let name = tla::module_name(model);
    let write = |file: String, text: String| {
        fs::write(dir.join(&file), text).map_err(|e| RunError(format!("{file}: {e}")))
    };
    write(format!("{name}.tla"), tla::spec(model))?;
    write(format!("{name}.cfg"), tla::cfg(model))?;
    let mut seen: Vec<Event> = Vec::new();
    let mut known: BTreeSet<Event> = BTreeSet::new();
    let mut result = Exploration::default();
    loop {
        if result.runs == MAX_RUNS {
            return Err(RunError(format!(
                "{name}: no end after {MAX_RUNS} runs of {}",
                checker.name()
            )));
        }
        write(
            format!("{}.tla", tla::seen_module_name(model)),
            tla::seen_module(model, &seen),
        )?;
        let outcome = run(checker, dir, &name, false)?;
        result.runs += 1;
        let Some(trace) = outcome.trace else {
            result.distinct = outcome.distinct;
            if model
                .promise
                .as_ref()
                .is_some_and(|p| p.kind == crate::ir::PromiseKind::Eventually)
            {
                liveness(model, dir, checker, &name, &mut result)?;
            }
            return Ok(result);
        };
        let last = trace
            .last()
            .ok_or_else(|| RunError(format!("{name}: an empty counterexample")))?;
        let events = events_of(last).map_err(|e| RunError(format!("{name}: {e}")))?;
        let trace = Rc::new(trace);
        let mut new = 0;
        for event in events {
            if known.insert(event.clone()) {
                new += 1;
                seen.push(event.clone());
                result.found.push(Found {
                    event,
                    trace: trace.clone(),
                    lasso: None,
                });
            }
        }
        if new == 0 {
            return Err(RunError(format!(
                "{name}: {} reported events it had already seen",
                checker.name()
            )));
        }
    }
}

/// An `eventually` promise, once every event is seen: one more run with its
/// property, which gives one behaviour that breaks it, if any. It is placed
/// at the step into the state the behaviour stops in or loops back to.
fn liveness(
    model: &Model,
    dir: &Path,
    checker: &Checker,
    name: &str,
    result: &mut Exploration,
) -> Result<(), RunError> {
    fs::write(dir.join(format!("{name}.cfg")), tla::cfg_liveness(model))
        .map_err(|e| RunError(format!("{name}.cfg: {e}")))?;
    let outcome = run(checker, dir, name, true)?;
    result.runs += 1;
    result.distinct = outcome.distinct;
    let Some(trace) = outcome.trace else {
        return Ok(());
    };
    // The step into the state the behaviour stops in, or loops back to:
    // after it, the row never keeps the promise again.
    let entry = match outcome.lasso {
        Some(Some(i)) if i > 0 => &trace[i],
        _ => trace.last().unwrap_or(&trace[0]),
    };
    let (pid, _, aid) = entry.step();
    let at = model
        .procs
        .iter()
        .find(|p| p.pid == pid)
        .and_then(|p| {
            let a = p.actions.iter().find(|a| a.id == aid)?;
            Some(p.stmts[a.stmt].at.to_string())
        })
        .ok_or_else(|| RunError(format!("{name}: a liveness counterexample with no step")))?;
    result.found.push(Found {
        event: Event {
            kind: EventKind::Promise,
            at,
            from: "-".into(),
            to: "-".into(),
        },
        trace: Rc::new(trace),
        lasso: outcome.lasso,
    });
    Ok(())
}

fn events_of(state: &TraceState) -> Result<Vec<Event>, String> {
    let event = state
        .vars
        .get("event")
        .ok_or("no `event` in the last state")?;
    let mut out = Vec::new();
    for item in event.items() {
        let get = |f: &str| {
            item.field(f)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("an event without `{f}`"))
        };
        let tag = get("k")?;
        let kind = EventKind::from_tag(&tag).ok_or_else(|| format!("unknown event `{tag}`"))?;
        out.push(Event {
            kind,
            at: get("at")?,
            from: get("from")?,
            to: get("to")?,
        });
    }
    if out.is_empty() {
        return Err("the invariant failed on a state without events".into());
    }
    Ok(out)
}

/// One run of the checker; with `live`, the configuration has the property
/// of an `eventually` promise, whose counterexample is a lasso.
fn run(checker: &Checker, dir: &Path, name: &str, live: bool) -> Result<Outcome, RunError> {
    match checker {
        Checker::Everystate { bin } => everystate(bin, dir, name, live),
        Checker::Tlc { java, jar } => tlc(java, jar, dir, name, live),
    }
}

fn everystate(bin: &Path, dir: &Path, name: &str, live: bool) -> Result<Outcome, RunError> {
    let out = Command::new(bin)
        .current_dir(dir)
        .args(["-json", "-workers", "1", "-config"])
        .arg(format!("{name}.cfg"))
        .arg(format!("{name}.tla"))
        .output()
        .map_err(|e| RunError(format!("cannot run {}: {e}", bin.display())))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let fail = |why: &str| {
        RunError(format!(
            "everystate on {name}: {why}\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        ))
    };
    let json: serde_json::Value = serde_json::from_str(stdout.trim())
        .map_err(|e| fail(&format!("not the JSON it should print ({e})")))?;
    let distinct = json.get("distinct").and_then(|d| d.as_u64()).unwrap_or(0);
    match json.get("status").and_then(|s| s.as_str()) {
        Some("ok") => Ok(Outcome {
            trace: None,
            distinct,
            lasso: None,
        }),
        Some(status @ ("invariant" | "liveness"))
            if json.get("name").and_then(|n| n.as_str())
                == Some(if status == "invariant" {
                    tla::INVARIANT
                } else {
                    tla::LIVENESS
                })
                && (status == "invariant" || live) =>
        {
            let steps = json
                .get("trace")
                .and_then(|t| t.as_array())
                .ok_or_else(|| fail("no trace"))?;
            let mut trace = Vec::new();
            for step in steps {
                let state = step
                    .get("state")
                    .and_then(|s| s.as_object())
                    .ok_or_else(|| fail("a trace step without a state"))?;
                let mut vars = BTreeMap::new();
                for (k, v) in state {
                    let text = v.as_str().ok_or_else(|| fail("a value that is not text"))?;
                    let parsed = value::parse(text)
                        .map_err(|e| fail(&format!("cannot read `{k}` = {text}: {e}")))?;
                    vars.insert(k.clone(), parsed);
                }
                trace.push(TraceState { vars });
            }
            // A loop back ends with a state equal to an earlier one: drop
            // it, and say which one it is.
            let lasso = (status == "liveness").then(|| {
                let looped = json.get("loopTo").and_then(|l| l.as_i64()).unwrap_or(-1) >= 0;
                let last = trace.last().map(|t| t.vars.clone());
                match last {
                    Some(last) if looped && trace.len() > 1 => {
                        let back = trace[..trace.len() - 1]
                            .iter()
                            .position(|t| same_state(&t.vars, &last));
                        if back.is_some() {
                            trace.pop();
                        }
                        back
                    }
                    _ => None,
                }
            });
            Ok(Outcome {
                trace: Some(trace),
                distinct,
                lasso,
            })
        }
        other => Err(fail(&format!("unexpected status {other:?}"))),
    }
}

fn tlc(java: &Path, jar: &Path, dir: &Path, name: &str, live: bool) -> Result<Outcome, RunError> {
    let meta = dir.join(format!("{name}.states"));
    // TLC copies the standard modules (`Integers.tla`) out of its jar into
    // the JVM's temporary directory before parsing them; two TLC runs
    // sharing `/tmp` can read each other's half-written copy. Each run gets
    // its own.
    let tmp = dir.join(format!("{name}.tmp"));
    fs::create_dir_all(&tmp).map_err(|e| RunError(format!("{}: {e}", tmp.display())))?;
    let out = Command::new(java)
        .current_dir(dir)
        .arg(format!("-Djava.io.tmpdir={}", tmp.display()))
        .args(["-XX:+UseParallelGC", "-cp"])
        .arg(jar)
        .args([
            "tlc2.TLC",
            "-workers",
            "1",
            "-deadlock",
            "-cleanup",
            "-metadir",
        ])
        .arg(&meta)
        .arg("-config")
        .arg(format!("{name}.cfg"))
        .arg(format!("{name}.tla"))
        .output()
        .map_err(|e| RunError(format!("cannot run {}: {e}", java.display())))?;
    let _ = fs::remove_dir_all(&meta);
    let _ = fs::remove_dir_all(&tmp);
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let fail = |why: &str| {
        RunError(format!(
            "TLC on {name}: {why}\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        ))
    };
    let distinct = stdout
        .lines()
        .find_map(|l| {
            let (_, rest) = l.split_once(" states generated, ")?;
            rest.split(' ').next()?.parse().ok()
        })
        .unwrap_or(0);
    if stdout.contains("Model checking completed. No error has been found.") {
        return Ok(Outcome {
            trace: None,
            distinct,
            lasso: None,
        });
    }
    let temporal = live && stdout.contains("Error: Temporal properties were violated.");
    if !temporal && !stdout.contains(&format!("Error: Invariant {} is violated.", tla::INVARIANT)) {
        return Err(fail("neither a pass nor the invariant"));
    }
    // `Back to state N: <...>`, or `State N: Stuttering`.
    let lasso = temporal.then(|| {
        stdout.lines().find_map(|l| {
            let rest = l.strip_prefix("Back to state ")?;
            let n: usize = rest.split(':').next()?.trim().parse().ok()?;
            n.checked_sub(1)
        })
    });
    let mut trace = Vec::new();
    let mut current: Option<BTreeMap<String, Value>> = None;
    let mut pending: Option<(String, String)> = None;
    let flush = |pending: &mut Option<(String, String)>,
                 current: &mut Option<BTreeMap<String, Value>>|
     -> Result<(), RunError> {
        if let Some((var, text)) = pending.take() {
            let v = value::parse(&text).map_err(|e| {
                RunError(format!("TLC on {name}: cannot read `{var}` = {text}: {e}"))
            })?;
            if let Some(state) = current.as_mut() {
                state.insert(var, v);
            }
        }
        Ok(())
    };
    for line in stdout.lines() {
        if line.starts_with("Back to state ") || line.contains(": Stuttering") {
            flush(&mut pending, &mut current)?;
            if let Some(state) = current.take() {
                trace.push(TraceState { vars: state });
            }
            break;
        }
        if line.starts_with("State ") && line.contains(": <") {
            flush(&mut pending, &mut current)?;
            if let Some(state) = current.take() {
                trace.push(TraceState { vars: state });
            }
            current = Some(BTreeMap::new());
        } else if let Some(rest) = line.strip_prefix("/\\ ") {
            flush(&mut pending, &mut current)?;
            if let Some((var, text)) = rest.split_once(" = ") {
                pending = Some((var.to_owned(), text.to_owned()));
            }
        } else if line.trim().is_empty() || line.contains("states generated") {
            flush(&mut pending, &mut current)?;
            if let Some(state) = current.take() {
                trace.push(TraceState { vars: state });
            }
        } else if let Some((_, text)) = pending.as_mut() {
            text.push(' ');
            text.push_str(line.trim());
        }
    }
    flush(&mut pending, &mut current)?;
    if let Some(state) = current.take() {
        trace.push(TraceState { vars: state });
    }
    if trace.is_empty() {
        return Err(fail("no counterexample"));
    }
    Ok(Outcome {
        trace: Some(trace),
        distinct,
        lasso,
    })
}

/// The same state, as the fingerprint sees it (`step` aside).
fn same_state(a: &BTreeMap<String, Value>, b: &BTreeMap<String, Value>) -> bool {
    let strip = |m: &BTreeMap<String, Value>| {
        m.iter()
            .filter(|(k, _)| k.as_str() != "step")
            .map(|(k, v)| (k.clone(), format!("{v:?}")))
            .collect::<Vec<_>>()
    };
    strip(a) == strip(b)
}
