//! Runs a model checker on a generated model: a probe that stops at the
//! first event, and when there is one, a run that explores the whole state
//! space where a step that is the first to do an event prints it with the
//! states that led to it (`docs/model.md`, "Running the checker"); this
//! module reads those back.

use std::collections::BTreeMap;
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
    /// What the checker printed: the events and their traces.
    stdout: String,
    distinct: u64,
    /// `NoEvent` failed ([`tla::Pass::Probe`]).
    violated: bool,
}

/// The memory one checker may take: TLC's heap is three quarters of it, and
/// `check` runs no more checkers at once than the available memory holds.
pub const MEMORY_PER_CHECKER_MB: u64 = 2048;

/// A run cannot go on: the checker failed or printed something unexpected.
#[derive(Debug)]
pub struct RunError(pub String);

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RunError {}

/// Writes the model into `dir` and runs `checker` on it, with up to
/// `workers` threads (everystate; TLC runs on one): for a user promise, a
/// probe that stops at the first event, and only when it found one (always,
/// for an entity), the run that reports them all ([`tla::Pass`]).
pub fn explore(
    model: &Model,
    dir: &Path,
    checker: &Checker,
    workers: usize,
) -> Result<Exploration, RunError> {
    let name = tla::module_name(model);
    let write = |pass: tla::Pass| -> Result<(), RunError> {
        for (file, text) in [
            (format!("{name}.tla"), tla::spec(model, pass)),
            (format!("{name}.cfg"), tla::cfg(model, pass)),
        ] {
            fs::write(dir.join(&file), text).map_err(|e| RunError(format!("{file}: {e}")))?;
        }
        Ok(())
    };
    // A model of an entity's built-in promises always has events (the
    // statuses it reaches): no probe.
    let mut runs = 0;
    if model.promise.is_some() {
        write(tla::Pass::Probe)?;
        let probe = run(checker, dir, &name, workers)?;
        runs += 1;
        if !probe.violated {
            return Ok(Exploration {
                found: Vec::new(),
                runs,
                distinct: probe.distinct,
            });
        }
    }
    write(tla::Pass::Report)?;
    let outcome = run(checker, dir, &name, workers)?;
    let found = found(&outcome.stdout, &tla::trace_vars(model))
        .map_err(|e| RunError(format!("{name}: {e}\n{}", outcome.stdout)))?;
    if runs == 1 && found.is_empty() {
        return Err(RunError(format!(
            "{name}: the probe found an event and the full run printed none\n{}",
            outcome.stdout
        )));
    }
    Ok(Exploration {
        found,
        runs: runs + 1,
        distinct: outcome.distinct,
    })
}

/// Every event in the order the checker printed it: each tuple
/// `<<mark, events, trace>>` holds the events a step was the first to do and
/// the states from the initial one to that step.
fn found(stdout: &str, vars: &[String]) -> Result<Vec<Found>, String> {
    let mark = format!("<<\"{}\"", tla::FOUND_MARK);
    let mut out: Vec<Found> = Vec::new();
    let mut rest = stdout;
    while let Some(at) = rest.find(&mark) {
        let (value, len) = value::parse_prefix(&rest[at..])
            .map_err(|e| format!("cannot read what the checker printed: {e}"))?;
        rest = &rest[at + len..];
        let [_, events, states] = value.items() else {
            return Err("a printed event that is not <<mark, events, trace>>".into());
        };
        let trace = states
            .items()
            .iter()
            .map(|state| {
                // A state is printed as text (`ToString`), a tuple of the
                // variables' values.
                let text = state.as_str().ok_or("a trace state that is not text")?;
                let (state, len) = value::parse_prefix(text)
                    .map_err(|e| format!("cannot read the trace state {text}: {e}"))?;
                if !text[len..].trim().is_empty() {
                    return Err(format!("trailing text after the trace state {text}"));
                }
                let values = state.items();
                if values.len() != vars.len() {
                    return Err(format!(
                        "a trace state with {} values for {} variables",
                        values.len(),
                        vars.len()
                    ));
                }
                Ok(TraceState {
                    vars: vars.iter().cloned().zip(values.iter().cloned()).collect(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        if trace.is_empty() {
            return Err("an empty counterexample".into());
        }
        let trace = Rc::new(trace);
        let events = events_of(events)?;
        for event in events {
            if out.iter().any(|f| f.event == event) {
                return Err(format!("the event {event:?} was printed twice"));
            }
            out.push(Found {
                event,
                trace: trace.clone(),
            });
        }
    }
    Ok(out)
}

fn events_of(event: &Value) -> Result<Vec<Event>, String> {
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
        return Err("a step printed without events".into());
    }
    Ok(out)
}

fn run(checker: &Checker, dir: &Path, name: &str, workers: usize) -> Result<Outcome, RunError> {
    match checker {
        Checker::Everystate { bin } => everystate(bin, dir, name, workers),
        Checker::Tlc { java, jar } => tlc(java, jar, dir, name),
    }
}

fn everystate(bin: &Path, dir: &Path, name: &str, workers: usize) -> Result<Outcome, RunError> {
    let out = Command::new(bin)
        .current_dir(dir)
        .arg("-json")
        .arg("-workers")
        .arg(workers.max(1).to_string())
        .arg("-config")
        .arg(format!("{name}.cfg"))
        .arg(format!("{name}.tla"))
        .output()
        .map_err(|e| RunError(format!("cannot run {}: {e}", bin.display())))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let fail = |why: &str| {
        RunError(format!(
            "everystate on {name}: {why}\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        ))
    };
    // What the model prints comes first; the JSON result is the last line.
    let last = stdout.trim_end().lines().last().unwrap_or("");
    let json: serde_json::Value = serde_json::from_str(last)
        .map_err(|e| fail(&format!("not the JSON it should print ({e})")))?;
    let distinct = json.get("distinct").and_then(|d| d.as_u64()).unwrap_or(0);
    let violated = match json.get("status").and_then(|s| s.as_str()) {
        Some("ok") => false,
        Some("invariant") if json.get("name").and_then(|n| n.as_str()) == Some(tla::NO_EVENT) => {
            true
        }
        other => return Err(fail(&format!("unexpected status {other:?}"))),
    };
    Ok(Outcome {
        stdout,
        distinct,
        violated,
    })
}

fn tlc(java: &Path, jar: &Path, dir: &Path, name: &str) -> Result<Outcome, RunError> {
    let meta = dir.join(format!("{name}.states"));
    // TLC copies the standard modules (`Integers.tla`) out of its jar into
    // the JVM's temporary directory before parsing them; two TLC runs
    // sharing `/tmp` can read each other's half-written copy. Each run gets
    // its own.
    let tmp = dir.join(format!("{name}.tmp"));
    fs::create_dir_all(&tmp).map_err(|e| RunError(format!("{}: {e}", tmp.display())))?;
    // One worker: with several, which step is the first to do an event
    // depends on how the workers interleave.
    let out = Command::new(java)
        .current_dir(dir)
        .arg(format!("-Djava.io.tmpdir={}", tmp.display()))
        .arg(format!("-Xmx{}m", MEMORY_PER_CHECKER_MB * 3 / 4))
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
    let violated = stdout.contains(&format!("Error: Invariant {} is violated.", tla::NO_EVENT));
    if !violated && !stdout.contains("Model checking completed. No error has been found.") {
        return Err(RunError(format!(
            "TLC on {name}: neither a complete run nor `{}`\n{stdout}\n{}",
            tla::NO_EVENT,
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let distinct = stdout
        .lines()
        .find_map(|l| {
            let (_, rest) = l.split_once(" states generated, ")?;
            rest.split(' ').next()?.parse().ok()
        })
        .unwrap_or(0);
    Ok(Outcome {
        stdout,
        distinct,
        violated,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    use super::super::model::{self, Model, Target};
    use super::super::{DEFAULT_INSTANCES, DEFAULT_VALUES, slices};
    use super::{Checker, Event, Found, explore, found, run};
    use crate::check::tla;
    use crate::ir::Ir;

    /// The rerun loop `check` ran before one run sufficed: each run stops at
    /// the first step that does an event no earlier run found (the register
    /// starts with those, and a flag in register 2 drops every step after the
    /// first print), and the next run starts knowing it.
    fn explore_loop(model: &Model, dir: &Path, checker: &Checker) -> Vec<Found> {
        let name = tla::module_name(model);
        let mut seen: Vec<Found> = Vec::new();
        loop {
            let known: Vec<String> = seen
                .iter()
                .map(|f| {
                    format!(
                        "[k |-> \"{}\", at |-> \"{}\", from |-> \"{}\", to |-> \"{}\"]",
                        f.event.kind.tag(),
                        f.event.at,
                        f.event.from,
                        f.event.to
                    )
                })
                .collect();
            let spec = tla::spec(model, tla::Pass::Report)
                .replacen(
                    "ASSUME TLCSet(1, {})",
                    &format!(
                        "ASSUME TLCSet(1, {{{}}}) /\\ TLCSet(2, FALSE)",
                        known.join(", ")
                    ),
                    1,
                )
                .replacen(
                    "    IN /\\ \\/ new = {}",
                    "    IN /\\ ~TLCGet(2)\n       /\\ \\/ new = {}",
                    1,
                )
                .replacen(
                    "/\\ TLCSet(1, TLCGet(1) \\cup new)",
                    "/\\ TLCSet(1, TLCGet(1) \\cup new)\n             /\\ TLCSet(2, TRUE)",
                    1,
                );
            assert_eq!(
                spec.matches("TLCGet(2)").count(),
                1,
                "{name}: the loop's spec"
            );
            fs::write(dir.join(format!("{name}.tla")), spec).unwrap();
            fs::write(
                dir.join(format!("{name}.cfg")),
                tla::cfg(model, tla::Pass::Report),
            )
            .unwrap();
            let out = run(checker, dir, &name, 1).unwrap_or_else(|e| panic!("{e}"));
            let new = found(&out.stdout, &tla::trace_vars(model)).unwrap();
            if new.is_empty() {
                return seen;
            }
            seen.extend(new);
        }
    }

    /// Each event and its counterexample, but `event` in its states: what a
    /// state records depends on what was found before it, and no report
    /// reads it.
    fn by_event(found: &[Found]) -> BTreeMap<Event, Vec<String>> {
        found
            .iter()
            .map(|f| {
                let states = f
                    .trace
                    .iter()
                    .map(|s| {
                        let mut vars = s.vars.clone();
                        vars.remove("event");
                        format!("{vars:?}")
                    })
                    .collect();
                (f.event.clone(), states)
            })
            .collect()
    }

    /// One run reports every event the rerun loop finds, each with the same
    /// counterexample, on the first model of every corpus slice.
    #[test]
    fn one_run_reports_what_the_rerun_loop_finds() {
        let checker = Checker::everystate();
        let projects = anabasis_corpus::load(&anabasis_corpus::cases_dir()).unwrap();
        let dir = std::env::temp_dir().join(format!("anabasis-loop-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut events = 0;
        for project in projects {
            let path = project.dir.join("expected-ir.json");
            let ir: Ir = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            for slice in slices(&ir, DEFAULT_INSTANCES, DEFAULT_VALUES) {
                let (target, values, rows) = match (slice.promise(), slice.values) {
                    (Some(p), Some(v)) => (Target::Promise(p), v, slice.rows),
                    _ => (Target::Status, DEFAULT_VALUES, 1),
                };
                let mut m = model::compile(
                    &slice.ir,
                    slice.entity(),
                    slice.instances,
                    values,
                    target,
                    rows,
                );
                m.symmetry = slice.symmetry;
                let once = explore(&m, &dir, &checker, 1).unwrap_or_else(|e| panic!("{e}"));
                let looped = explore_loop(&m, &dir, &checker);
                assert_eq!(
                    by_event(&once.found),
                    by_event(&looped),
                    "{} {}",
                    project.id(),
                    slice.key()
                );
                events += looped.len();
            }
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(
            events > 100,
            "only {events} events: the corpus did not load"
        );
    }
}
