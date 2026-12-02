//! Runs a model checker on a generated model: a probe that stops at the
//! first event, and when there is one, a run that explores the whole state
//! space where a step that is the first to do an event prints it with the
//! states that led to it (`docs/model.md`, "Running the checker"); this
//! module reads those back.
//!
//! A [`Budget`] bounds both: a run that reaches its distinct states, or the
//! deadline, stops, and the exploration says so ([`Over`]).

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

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
                .and_then(Value::as_int)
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
    /// Set when the budget stopped the exploration: then nothing says the
    /// state space was explored, and `found` may miss events.
    pub over: Option<Over>,
}

/// How far one exploration may go.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Distinct states of one run.
    pub states: u64,
    /// When the exploration, every run in it, has to end.
    pub deadline: Instant,
}

/// Which limit of the [`Budget`] stopped an exploration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// A run reached this many distinct states.
    States(u64),
    /// The deadline passed.
    Time,
    /// The deadline passed while the model was being built.
    Building,
    /// One process starts in this many cases (one per choice of the rows
    /// it names), more than the distinct states of a run.
    Cases(u64),
}

struct Outcome {
    /// What the checker printed: the events and their traces.
    stdout: String,
    distinct: u64,
    /// `NoEvent` failed ([`tla::Pass::Probe`]).
    violated: bool,
    /// The run reached its distinct states, or its deadline.
    over: Option<Over>,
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

/// Writes the model into `dir` and runs `checker` on it: for a user
/// promise, a probe that stops at the first event, and only when it found
/// one (always, for an entity), the run that reports them all, with their
/// traces when `traces` ([`tla::Pass`]; without, each [`Found::trace`] is
/// empty). Each run is held to `budget`: the first one that reaches it ends
/// the exploration with [`Exploration::over`] set.
pub fn explore(
    model: &Model,
    dir: &Path,
    checker: &Checker,
    budget: Budget,
    traces: bool,
) -> Result<Exploration, RunError> {
    let name = tla::module_name(model);
    let write = |file: String, text: String| {
        fs::write(dir.join(&file), text).map_err(|e| RunError(format!("{file}: {e}")))
    };
    write(
        format!("{}.tla", tla::budget_module_name(model)),
        tla::budget_module(model, budget.states),
    )?;
    let mut result = Exploration::default();
    let mut run_pass = |pass: tla::Pass| -> Result<Option<Outcome>, RunError> {
        write(format!("{name}.tla"), tla::spec(model, pass))?;
        write(format!("{name}.cfg"), tla::cfg(model, pass))?;
        if Instant::now() >= budget.deadline {
            result.over = Some(Over::Time);
            return Ok(None);
        }
        let outcome = run(checker, dir, &name, budget.deadline)?;
        result.runs += 1;
        result.distinct = outcome.distinct;
        result.over = outcome.over;
        Ok(Some(outcome))
    };
    // A model of an entity's built-in promises always has events (the
    // statuses it reaches): no probe.
    let probed = model.promise.is_some();
    if probed {
        match run_pass(tla::Pass::Probe)? {
            Some(probe) if probe.over.is_none() && probe.violated => {}
            _ => return Ok(result),
        }
    }
    let pass = if traces {
        tla::Pass::Report
    } else {
        tla::Pass::Events
    };
    let Some(outcome) = run_pass(pass)? else {
        return Ok(result);
    };
    // A run stopped by its distinct states printed what it found until then.
    result.found = found(&outcome.stdout, &tla::trace_vars(model), traces)
        .map_err(|e| RunError(format!("{name}: {e}\n{}", outcome.stdout)))?;
    if probed && result.over.is_none() && result.found.is_empty() {
        return Err(RunError(format!(
            "{name}: the probe found an event and the full run printed none\n{}",
            outcome.stdout
        )));
    }
    Ok(result)
}

/// Every event in the order the checker printed it: each tuple
/// `<<mark, events, trace>>` holds the events a step was the first to do and
/// the states from the initial one to that step (none without `traces`).
fn found(stdout: &str, vars: &[String], traces: bool) -> Result<Vec<Found>, String> {
    // TLC breaks a long value over lines, `<< "anabasis-found",`.
    let mark = format!("\"{}\"", tla::FOUND_MARK);
    let mut out: Vec<Found> = Vec::new();
    let mut rest = stdout;
    while let Some(found_at) = rest.find(&mark) {
        let at = rest[..found_at]
            .trim_end()
            .strip_suffix("<<")
            .map(str::len)
            .ok_or("a printed mark outside a tuple")?;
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
        if trace.is_empty() == traces {
            return Err(format!(
                "a counterexample of {} states, {} traces",
                trace.len(),
                if traces { "with" } else { "without" }
            ));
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

fn run(checker: &Checker, dir: &Path, name: &str, deadline: Instant) -> Result<Outcome, RunError> {
    match checker {
        Checker::Everystate { bin } => everystate(bin, dir, name, deadline),
        Checker::Tlc { java, jar } => tlc(java, jar, dir, name, deadline),
    }
}

/// The run that passed its deadline, killed.
const OVER_TIME: Outcome = Outcome {
    stdout: String::new(),
    distinct: 0,
    violated: false,
    over: Some(Over::Time),
};

/// Runs `cmd` to its end, or kills it at `deadline` (`None`), with every
/// process it started: a checker installed by npm is a launcher that runs
/// the real one as its child, which would keep the pipes open.
fn output_until(cmd: &mut Command, deadline: Instant) -> std::io::Result<Option<Output>> {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut *cmd, 0);
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read both pipes while waiting, so a full one cannot block the checker.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            buf
        })
    };
    let stdout = drain(child.stdout.take().map(|p| Box::new(p) as _));
    let stderr = drain(child.stderr.take().map(|p| Box::new(p) as _));
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            kill_tree(child.id());
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // Past the deadline the output is not read: a process the kill missed
    // may hold the pipes open, so the threads are left to it.
    let Some(status) = status else {
        return Ok(None);
    };
    Ok(Some(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    }))
}

/// Kills the process `pid` and every process it started.
fn kill_tree(pid: u32) {
    // The process group `output_until` gave it, with the shell's own
    // `kill` (slim images have no `kill` program); `dash` takes no `--`.
    #[cfg(unix)]
    let mut kill = {
        let mut c = Command::new("sh");
        c.args(["-c", "kill -KILL -\"$1\"", "sh", &pid.to_string()]);
        c
    };
    #[cfg(windows)]
    let mut kill = {
        let mut c = Command::new("taskkill");
        c.args(["/T", "/F", "/PID", &pid.to_string()]);
        c
    };
    let _ = kill
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

// One worker: `TLCGet` in the budget, and `PrintT` and `TLCSet` in
// `Report`, send everystate back to its sequential search anyway; the cores
// go to the models `check` runs side by side.
fn everystate(bin: &Path, dir: &Path, name: &str, deadline: Instant) -> Result<Outcome, RunError> {
    let out = output_until(
        Command::new(bin)
            .current_dir(dir)
            .args(["-json", "-workers", "1", "-config"])
            .arg(format!("{name}.cfg"))
            .arg(format!("{name}.tla")),
        deadline,
    )
    .map_err(|e| RunError(format!("cannot run {}: {e}", bin.display())))?;
    let Some(out) = out else {
        return Ok(OVER_TIME);
    };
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
    let invariant = json.get("name").and_then(|n| n.as_str());
    let (violated, over) = match json.get("status").and_then(|s| s.as_str()) {
        Some("ok") => (false, None),
        // `invariant-init`: the initial states alone are over the budget.
        Some("invariant" | "invariant-init") if invariant == Some(tla::BUDGET) => {
            (false, Some(Over::States(distinct)))
        }
        Some("invariant") if invariant == Some(tla::NO_EVENT) => (true, None),
        other => return Err(fail(&format!("unexpected status {other:?}"))),
    };
    Ok(Outcome {
        stdout,
        distinct,
        violated,
        over,
    })
}

fn tlc(
    java: &Path,
    jar: &Path,
    dir: &Path,
    name: &str,
    deadline: Instant,
) -> Result<Outcome, RunError> {
    let meta = dir.join(format!("{name}.states"));
    // TLC copies the standard modules (`Integers.tla`) out of its jar into
    // the JVM's temporary directory before parsing them; two TLC runs
    // sharing `/tmp` can read each other's half-written copy. Each run gets
    // its own.
    let tmp = dir.join(format!("{name}.tmp"));
    fs::create_dir_all(&tmp).map_err(|e| RunError(format!("{}: {e}", tmp.display())))?;
    // One worker: with several, which step is the first to do an event
    // depends on how the workers interleave.
    let out = output_until(
        Command::new(java)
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
            .arg(format!("{name}.tla")),
        deadline,
    )
    .map_err(|e| RunError(format!("cannot run {}: {e}", java.display())))?;
    let _ = fs::remove_dir_all(&meta);
    let _ = fs::remove_dir_all(&tmp);
    let Some(out) = out else {
        return Ok(OVER_TIME);
    };
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let distinct = stdout
        .lines()
        .find_map(|l| {
            let (_, rest) = l.split_once(" states generated, ")?;
            rest.split(' ').next()?.parse().ok()
        })
        .unwrap_or(0);
    // "is violated." on a step, "is violated by the initial state:" on an
    // initial state.
    let (violated, over) = if stdout.contains("Model checking completed. No error has been found.")
    {
        (false, None)
    } else if stdout.contains(&format!("Error: Invariant {} is violated", tla::BUDGET)) {
        (false, Some(Over::States(distinct)))
    } else if stdout.contains(&format!("Error: Invariant {} is violated.", tla::NO_EVENT)) {
        (true, None)
    } else {
        return Err(RunError(format!(
            "TLC on {name}: neither a complete run nor an invariant it checks\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )));
    };
    Ok(Outcome {
        stdout,
        distinct,
        violated,
        over,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    use super::super::model::{self, Model, Target};
    use super::super::{
        DEFAULT_INSTANCES, DEFAULT_ROWS, DEFAULT_SYMMETRY, DEFAULT_VALUES, Scope, slices_with,
    };
    use super::{
        Budget, Checker, Command, Duration, Event, Found, Instant, explore, found, output_until,
        run,
    };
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
                    "       IN  /\\ \\/ new = {}",
                    "       IN  /\\ ~TLCGet(2)\n           /\\ \\/ new = {}",
                    1,
                )
                .replacen(
                    "/\\ TLCSet(1, TLCGet(1) \\cup new)",
                    "/\\ TLCSet(1, TLCGet(1) \\cup new)\n                 /\\ TLCSet(2, TRUE)",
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
            let out = run(checker, dir, &name, far()).unwrap_or_else(|e| panic!("{e}"));
            let new = found(&out.stdout, &tla::trace_vars(model), true).unwrap();
            if new.is_empty() {
                return seen;
            }
            seen.extend(new);
        }
    }

    /// Each event and its counterexample, but `event` in its states: what a
    /// state records depends on what was found before it, and no report
    /// reads it.
    fn far() -> Instant {
        Instant::now() + Duration::from_secs(3600)
    }

    fn budget() -> Budget {
        Budget {
            states: 5_000_000,
            deadline: far(),
        }
    }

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
    /// counterexample, on the first model of every corpus slice (under the
    /// scope the project declares, as `check` builds it).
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
            let scope: Scope = project
                .config
                .scope
                .clone()
                .map(|v| v.try_into().unwrap())
                .unwrap_or_default();
            let slices = slices_with(
                &ir,
                DEFAULT_INSTANCES,
                DEFAULT_VALUES,
                DEFAULT_ROWS,
                DEFAULT_SYMMETRY,
                &scope,
            );
            for slice in slices {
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
                let once =
                    explore(&m, &dir, &checker, budget(), true).unwrap_or_else(|e| panic!("{e}"));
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

    #[test]
    fn a_run_past_its_deadline_is_killed() {
        let start = Instant::now();
        let out = output_until(
            Command::new("sleep").arg("30"),
            start + Duration::from_millis(200),
        )
        .expect("sleep runs");
        assert!(out.is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
        let out = output_until(
            Command::new("echo").arg("done"),
            Instant::now() + Duration::from_secs(30),
        )
        .expect("echo runs")
        .expect("echo ends in time");
        assert_eq!(out.stdout, b"done\n");
        // A child that outlives its parent's kill would hold the pipes open.
        let start = Instant::now();
        let out = output_until(
            Command::new("sh").args(["-c", "sleep 30; true"]),
            start + Duration::from_millis(200),
        )
        .expect("sh runs");
        assert!(out.is_none());
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    /// A process that left the group (`setsid`) survives the kill and holds
    /// the pipes: the deadline still ends the wait.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_out_of_the_group_does_not_hold_the_run() {
        let start = Instant::now();
        let out = output_until(
            Command::new("sh").args(["-c", "setsid sleep 3 & wait"]),
            start + Duration::from_millis(200),
        )
        .expect("sh runs");
        assert!(out.is_none());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }
}
