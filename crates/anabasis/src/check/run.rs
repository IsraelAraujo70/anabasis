//! Runs a model checker on a generated model until it finds nothing new.
//!
//! Each run stops at the first state whose `event` is not empty. The events
//! of that state go into `Seen` and the checker runs again, so every run
//! after the first explores until something it has not reported yet. The
//! last run finds nothing and explores the whole state space.
//!
//! A [`Budget`] bounds the loop: a run that reaches its distinct states, or
//! the deadline, stops it, and the exploration says so ([`Over`]).

use std::collections::{BTreeMap, BTreeSet};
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
}

struct Outcome {
    trace: Option<Vec<TraceState>>,
    distinct: u64,
    /// The run reached its distinct states, or its deadline.
    over: Option<Over>,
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
/// Each run is held to `budget`: the first one that reaches it ends the
/// exploration with [`Exploration::over`] set.
pub fn explore(
    model: &Model,
    dir: &Path,
    checker: &Checker,
    budget: Budget,
) -> Result<Exploration, RunError> {
    let name = tla::module_name(model);
    let write = |file: String, text: String| {
        fs::write(dir.join(&file), text).map_err(|e| RunError(format!("{file}: {e}")))
    };
    write(format!("{name}.tla"), tla::spec(model))?;
    write(
        format!("{name}.cfg"),
        format!("{}INVARIANT {}\n", tla::cfg(model), tla::BUDGET),
    )?;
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
            tla::seen_module(model, &seen, Some(budget.states)),
        )?;
        if Instant::now() >= budget.deadline {
            result.over = Some(Over::Time);
            return Ok(result);
        }
        let outcome = run(checker, dir, &name, budget.deadline)?;
        result.runs += 1;
        if let Some(over) = outcome.over {
            result.distinct = outcome.distinct;
            result.over = Some(over);
            return Ok(result);
        }
        let Some(trace) = outcome.trace else {
            result.distinct = outcome.distinct;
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

fn run(checker: &Checker, dir: &Path, name: &str, deadline: Instant) -> Result<Outcome, RunError> {
    match checker {
        Checker::Everystate { bin } => everystate(bin, dir, name, deadline),
        Checker::Tlc { java, jar } => tlc(java, jar, dir, name, deadline),
    }
}

/// The run that passed its deadline, killed.
const OVER_TIME: Outcome = Outcome {
    trace: None,
    distinct: 0,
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
    let invariant = json.get("name").and_then(|n| n.as_str());
    match json.get("status").and_then(|s| s.as_str()) {
        Some("ok") => Ok(Outcome {
            trace: None,
            distinct,
            over: None,
        }),
        // `invariant-init`: the initial states alone are over the budget.
        Some("invariant" | "invariant-init") if invariant == Some(tla::BUDGET) => Ok(Outcome {
            trace: None,
            distinct,
            over: Some(Over::States(distinct)),
        }),
        Some("invariant") if invariant == Some(tla::INVARIANT) => {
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
            Ok(Outcome {
                trace: Some(trace),
                distinct,
                over: None,
            })
        }
        other => Err(fail(&format!("unexpected status {other:?}"))),
    }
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
    let out = output_until(
        Command::new(java)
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
            over: None,
        });
    }
    // "is violated." on a step, "is violated by the initial state:" on an
    // initial state.
    if stdout.contains(&format!("Error: Invariant {} is violated", tla::BUDGET)) {
        return Ok(Outcome {
            trace: None,
            distinct,
            over: Some(Over::States(distinct)),
        });
    }
    if !stdout.contains(&format!("Error: Invariant {} is violated.", tla::INVARIANT)) {
        return Err(fail("neither a pass nor the invariant"));
    }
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
        over: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
