//! Runs a model checker on a generated model: a probe that stops at the
//! first event, and when there is one, a run that explores the whole state
//! space where a step that is the first to do an event prints it with the
//! states that led to it (`docs/model.md`, "Running the checker"); this
//! module reads those back.
//!
//! A [`Budget`] bounds both: a run that reaches its distinct states, or the
//! deadline, stops, and the exploration says so ([`Over`]).

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime};

use everystate::host::{Host, HostRef};

use super::model::Model;
use super::tla::{self, Event, EventKind};
use super::value::{self, Value};

/// Which model checker runs the models.
#[derive(Debug, Clone)]
pub enum Checker {
    /// everystate (`crates/everystate`), called as a library.
    Everystate,
    /// TLC from `tla2tools.jar`, the reference.
    Tlc { java: PathBuf, jar: PathBuf },
}

impl Checker {
    pub fn name(&self) -> &'static str {
        match self {
            Checker::Everystate => "everystate",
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
    if Instant::now() >= budget.deadline {
        return Ok(Exploration {
            over: Some(Over::Time),
            ..Exploration::default()
        });
    }
    // Fail fast before formatting/parsing an intractable TLA+ spec (e.g. a
    // havoc-polluted entity with dozens of processes or thousands of actions
    // whose symmetry group or AST parse would blow RAM outside the deadline).
    let total_actions: usize = model.procs.iter().map(|p| p.actions.len()).sum();
    if total_actions > 2_500 || model.procs.len() > 48 {
        return Ok(Exploration {
            over: Some(Over::States(budget.states)),
            ..Exploration::default()
        });
    }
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
    let raw = found(&outcome.stdout, &tla::trace_vars(model), traces)
        .map_err(|e| RunError(format!("{name}: {e}\n{}", outcome.stdout)))?;
    result.found = expand_places(model, raw);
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
    let mut seen: BTreeSet<Event> = BTreeSet::new();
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
            if !seen.insert(event.clone()) {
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

/// Expands compact place tokens (`*<pid>.<stmt>`) emitted by collapsed
/// havoc-only statements back to every distinct place they stand for, keeping
/// the first trace found for each `(kind, at, from, to)` event (#110).
fn expand_places(model: &Model, raw: Vec<Found>) -> Vec<Found> {
    let mut tokens: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for proc in &model.procs {
        for (i, stmt) in proc.stmts.iter().enumerate() {
            if !stmt.places.is_empty() {
                // Places of one helper reached from several processes differ
                // only in their call path: one event each, in sorted order.
                let places: BTreeSet<String> =
                    stmt.places.iter().map(|pl| pl.at.to_string()).collect();
                tokens.insert(tla::place_token(proc.pid, i), places.into_iter().collect());
            }
        }
    }
    if tokens.is_empty() {
        return raw;
    }
    let mut seen: BTreeSet<Event> = BTreeSet::new();
    let mut out: Vec<Found> = Vec::with_capacity(raw.len());
    for item in raw {
        if let Some(places) = tokens.get(&item.event.at) {
            for at in places {
                let event = Event {
                    kind: item.event.kind,
                    at: at.clone(),
                    from: item.event.from.clone(),
                    to: item.event.to.clone(),
                };
                if seen.insert(event.clone()) {
                    out.push(Found {
                        event,
                        trace: item.trace.clone(),
                    });
                }
            }
        } else if seen.insert(item.event.clone()) {
            out.push(item);
        }
    }
    out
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
        Checker::Everystate => everystate(dir, name, deadline),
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
/// process it started, which would keep the pipes open.
pub(crate) fn output_until(
    cmd: &mut Command,
    deadline: Instant,
) -> std::io::Result<Option<Output>> {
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

/// The stack of an everystate thread: evaluating a deeply recursive
/// definition needs far more than a thread gets by default. everystate
/// reports an error 64 MB before the end instead of overflowing.
const EVERYSTATE_STACK: usize = 1 << 30;

/// What everystate reads and writes through: the files of `dir`, what the
/// model prints (`PrintT`), kept, and the deadline it stops at.
struct RunHost {
    dir: PathBuf,
    printed: RefCell<String>,
    deadline: Option<Instant>,
}

impl Host for RunHost {
    fn read_file(&self, path: &str) -> Result<Vec<u8>, String> {
        fs::read(self.dir.join(path)).map_err(|e| format!("{path} ({e})"))
    }
    fn write_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
        Err(format!("{path} (a model writes no file)"))
    }
    fn append_file(&self, path: &str, _: &[u8]) -> Result<(), String> {
        Err(format!("{path} (a model writes no file)"))
    }
    fn exists(&self, path: &str) -> bool {
        self.dir.join(path).exists()
    }
    fn env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
    fn exec(
        &self,
        _: &[String],
        _: Option<&[(String, String)]>,
    ) -> Result<(i32, String, String), String> {
        Err("a model runs no command".into())
    }
    fn print(&self, s: &str) {
        self.printed.borrow_mut().push_str(s);
    }
    fn now_ms(&self) -> f64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0.0, |d| d.as_secs_f64() * 1000.0)
    }
    fn cwd(&self) -> String {
        self.dir.to_string_lossy().into_owned()
    }
    fn cancelled(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
    fn has_cancel(&self) -> bool {
        self.deadline.is_some()
    }
}

/// Runs `f` on a thread of its own, with a host on the files of `dir` that
/// stops everystate at `deadline`, and returns its result with what it
/// printed. A thread per run gives each run everystate's per-thread state (its
/// string table among it) fresh, as a process of its own did, and wraps it in
/// [`everystate::arena::run`] so the run's leaked AST, module and evaluator
/// allocations are freed when it ends.
pub(crate) fn on_everystate<T: Send + 'static>(
    dir: &Path,
    deadline: Option<Instant>,
    f: impl FnOnce(HostRef) -> T + Send + 'static,
) -> Result<(T, String), RunError> {
    // everystate resolves the modules against `cwd`, which must be absolute
    // (`check --out models` hands a relative one).
    let dir = std::path::absolute(dir).map_err(|e| RunError(format!("{}: {e}", dir.display())))?;
    std::thread::Builder::new()
        .name("everystate".into())
        .stack_size(EVERYSTATE_STACK)
        .spawn(move || {
            everystate::eval::set_stack_limit(EVERYSTATE_STACK - (64 << 20));
            let host = Rc::new(RunHost {
                dir,
                printed: RefCell::new(String::new()),
                deadline,
            });
            let out = everystate::arena::run(|| f(host.clone()));
            (out, host.printed.take())
        })
        .map_err(|e| RunError(format!("cannot start an everystate thread: {e}")))?
        .join()
        .map_err(|panic| {
            let why = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("no message");
            RunError(format!("everystate panicked: {why}"))
        })
}

/// The text of an error everystate stopped at before its search.
pub(crate) fn setup_error(e: &everystate::intern::Fail) -> String {
    match e {
        everystate::intern::Fail::Tla(t) => t.msg.clone(),
        everystate::intern::Fail::Check { message, .. } => message.clone(),
        everystate::intern::Fail::Found => "internal error".into(),
    }
}

/// What one everystate run returns: its status and the invariant it names,
/// or the error that stopped it before the search.
struct Verdict {
    status: &'static str,
    invariant: Option<String>,
    message: Option<String>,
    distinct: u64,
}

// One worker: `TLCGet` in the budget, and `PrintT` and `TLCSet` in
// `Report`, send everystate back to its sequential search anyway; the cores
// go to the models `check` runs side by side.
fn everystate(dir: &Path, name: &str, deadline: Instant) -> Result<Outcome, RunError> {
    let root = name.to_owned();
    let (verdict, stdout) = on_everystate(dir, Some(deadline), move |host| {
        let setup = || {
            let cfg = host
                .read_file(&format!("{root}.cfg"))
                .map_err(|e| format!("cannot read the configuration: {e}"))?;
            let cfg = everystate::cfg::parse_config(&String::from_utf8_lossy(&cfg))
                .map_err(|e| setup_error(&e))?;
            let resolve = everystate::cli::file_resolver(
                host.clone(),
                vec![host.cwd()],
                Rc::new(RefCell::new(Vec::new())),
            );
            everystate::model::build_model(&root, resolve, &cfg, host.clone())
                .map_err(|e| setup_error(&e))
        };
        let model = match setup() {
            Ok(model) => model,
            Err(message) => {
                return Verdict {
                    status: "setup",
                    invariant: None,
                    message: Some(message),
                    distinct: 0,
                };
            }
        };
        let options = everystate::checker::CheckOptions {
            check_deadlock: model.check_deadlock,
            record_graph: false,
            lncheck: everystate::checker::LnCheck::default(),
            par: None,
            store: None,
        };
        let (res, _) =
            everystate::liveness::model_check(&model, options, &mut everystate::checker::NoEvents);
        Verdict {
            status: res.status,
            invariant: res.name.clone(),
            message: res.message.clone(),
            distinct: res.distinct,
        }
    })?;
    let fail = |why: String| {
        RunError(format!(
            "everystate on {name}: {why}{}\n{stdout}",
            verdict
                .message
                .as_deref()
                .map(|m| format!("\n{m}"))
                .unwrap_or_default()
        ))
    };
    // A run the deadline stopped (the host's `cancelled`) returns nothing
    // about the model; one that ended past it counts as over time too, as
    // the killed binary did.
    if Instant::now() >= deadline {
        return Ok(OVER_TIME);
    }
    let invariant = verdict.invariant.as_deref();
    let (violated, over) = match verdict.status {
        "ok" => (false, None),
        // `invariant-init`: the initial states alone are over the budget.
        "invariant" | "invariant-init" if invariant == Some(tla::BUDGET) => {
            (false, Some(Over::States(verdict.distinct)))
        }
        "invariant" if invariant == Some(tla::NO_EVENT) => (true, None),
        other => return Err(fail(format!("unexpected status {other:?}"))),
    };
    Ok(Outcome {
        stdout,
        distinct: verdict.distinct,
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
                return super::expand_places(model, seen);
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
                let mut m = model::compile_collapsed(
                    slice.ir(),
                    slice.entity(),
                    slice.instances,
                    values,
                    target,
                    rows,
                    false,
                    None,
                )
                .expect("corpus model compiles");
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

    /// Writes a module `name` with no variables but `x` and runs everystate
    /// on it: what it printed.
    fn print_run(dir: &Path, name: &str, body: &str) -> String {
        fs::write(
            dir.join(format!("{name}.tla")),
            format!(
                "---- MODULE {name} ----\nEXTENDS TLC\nVARIABLE x\n{body}\nSpec == Init /\\ [][Next]_x\n===="
            ),
        )
        .unwrap();
        fs::write(
            dir.join(format!("{name}.cfg")),
            "SPECIFICATION Spec\nCHECK_DEADLOCK FALSE\n",
        )
        .unwrap();
        super::everystate(dir, name, far())
            .unwrap_or_else(|e| panic!("{e}"))
            .stdout
    }

    /// String ids decide the order of values: a run must see them in its own
    /// first-seen order, whatever ran before it in the process, as a process
    /// of its own did.
    #[test]
    fn a_run_orders_strings_as_if_it_ran_alone() {
        let dir = std::env::temp_dir().join(format!("anabasis-strings-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // A run that meets the strings in the other order, first in the process.
        print_run(&dir, "Before", "Init == x = \"fig\"\nNext == x' = \"pear\"");
        let next =
            "Init == x = \"\"\nNext == x = \"\" /\\ x' \\in {\"pear\", \"fig\"} /\\ PrintT(x')";
        let out = print_run(&dir, "After", next);
        assert_eq!(out.matches('"').count(), 4, "{out}");
        // Its own first-seen order: "pear" before "fig".
        assert!(out.find("pear") < out.find("fig"), "{out}");
        let _ = fs::remove_dir_all(&dir);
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

    /// Prefix `UNION`, `SUBSET` and `DOMAIN` bind tighter than a set
    /// operator after them, as in SANY (#140): each spec, written without
    /// the parentheses (`EXPR` below), gives the verdict and the distinct
    /// states it gives with them, on everystate and on TLC, once with an
    /// invariant that holds and once with one that fails.
    #[test]
    fn prefix_set_operators_bind_tighter_than_a_set_operator_after_them() {
        let mut checkers = vec![Checker::everystate()];
        match Checker::tlc() {
            Ok(tlc) => checkers.push(tlc),
            Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
            Err(_) => eprintln!("TLC skipped: ANABASIS_TLC_JAR is not set"),
        }
        // (name, spec, without parentheses, with them, invariant that holds, one that fails)
        let union = "EXTENDS Naturals, FiniteSets\nVARIABLE x\n\
            Succ(n) == {(n + 1) % 6, (2 * n) % 6}\n\
            RECURSIVE Reach(_, _)\n\
            Reach(F, Seen) == IF F = {} THEN Seen ELSE LET New == EXPR IN Reach(New, Seen \\cup New)\n\
            Init == x = {0}\nNext == x' \\in {x \\cup {m} : m \\in Reach(x, x)}";
        let subset = "EXTENDS Naturals, FiniteSets\nVARIABLE x\n\
            Init == x = {}\nNext == x' \\in EXPR";
        // `...` is a user-defined infix operator of precedence 9-9, as `..`:
        // what prefix `DOMAIN` used to conflict with
        let domain = "EXTENDS Naturals, Sequences\nVARIABLE x\n\
            A ... B == A \\cup B\n\
            Init == x = <<>>\nNext == Len(x) < 3 /\\ x' \\in {Append(x, v) : v \\in EXPR}";
        let cases = [
            (
                "Union",
                union,
                "UNION {Succ(n) : n \\in F} \\ Seen",
                "(UNION {Succ(n) : n \\in F}) \\ Seen",
                "0 \\in x",
                "Cardinality(x) < 4",
            ),
            (
                "Subset",
                subset,
                "SUBSET (x \\cup {Cardinality(x)}) \\cap SUBSET (0..3)",
                "(SUBSET (x \\cup {Cardinality(x)})) \\cap (SUBSET (0..3))",
                "x \\subseteq 0..3",
                "Cardinality(x) < 3",
            ),
            (
                "Domain",
                domain,
                "(DOMAIN x \\ {1}) \\cup (DOMAIN x ... {0})",
                "((DOMAIN x) \\ {1}) \\cup ((DOMAIN x) ... {0})",
                "Len(x) <= 3",
                "Len(x) < 3",
            ),
        ];
        let dir = std::env::temp_dir().join(format!("anabasis-prefix-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        for (name, spec, bare, paren, holds, fails) in cases {
            for (inv, invariant) in [("Holds", holds), ("Fails", fails)] {
                let mut seen = Vec::new();
                for checker in &checkers {
                    for (form, e) in [("Bare", bare), ("Paren", paren)] {
                        let module = format!("{name}{inv}{form}");
                        let body = spec.replace("EXPR", e);
                        fs::write(
                            dir.join(format!("{module}.tla")),
                            format!(
                                "---- MODULE {module} ----\n{body}\n{} == {invariant}\n====\n",
                                tla::NO_EVENT
                            ),
                        )
                        .unwrap();
                        fs::write(
                            dir.join(format!("{module}.cfg")),
                            format!(
                                "INIT Init\nNEXT Next\nINVARIANT {}\nCHECK_DEADLOCK FALSE\n",
                                tla::NO_EVENT
                            ),
                        )
                        .unwrap();
                        let out = run(checker, &dir, &module, far())
                            .unwrap_or_else(|e| panic!("{} on {module}: {e}", checker.name()));
                        seen.push((checker.name(), form, out.violated, out.distinct));
                    }
                }
                let (_, _, violated, distinct) = seen[0];
                assert_eq!(violated, inv == "Fails", "{name}{inv}: {seen:?}");
                assert!(distinct > 1, "{name}{inv}: {seen:?}");
                assert!(
                    seen.iter()
                        .all(|&(_, _, v, d)| (v, d) == (violated, distinct)),
                    "{name}{inv}: {seen:?}"
                );
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_places_expands_tokens_and_keeps_first_trace_per_place() {
        use std::rc::Rc;

        use super::super::model::{Place, Proc, Stmt, StmtKind};
        use super::{EventKind, TraceState, expand_places};
        use crate::ir::Loc;

        let loc = |file: &str, line: u32| Loc {
            file: file.into(),
            line,
            column: 1,
        };
        let ir: Ir = serde_json::from_value(serde_json::json!({
            "ir": 17,
            "entities": [{
                "name": "Doc",
                "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:1:1"},
                "default": "OPEN",
                "terminal": ["DONE"],
                "generated": ["id"],
                "states": [
                    {"name": "OPEN", "at": "prisma/schema.prisma:2:1"},
                    {"name": "DONE", "at": "prisma/schema.prisma:3:1"},
                ],
            }],
            "processes": [],
            "transition_tables": [],
            "uncovered": [],
        }))
        .unwrap();
        let mut model = model::compile(&ir, &ir.entities[0], 1, (-1, 1), Target::Status, 1);
        let mk_stmt = |line: u32, places: Vec<Place>| Stmt {
            kind: StmtKind::Havoc,
            at: loc("src/legacy.ts", line),
            via: Vec::new(),
            in_tx: false,
            atomic: false,
            needs_born: false,
            needs_set: None,
            parent: false,
            in_loop: false,
            places,
        };
        model.procs.push(Proc {
            pid: 2,
            id: "Legacy.a".into(),
            fields: Vec::new(),
            stmts: vec![
                // Token *2.0 stands for shared helper + unique place A (duplicate helper loc deduped)
                mk_stmt(
                    10,
                    vec![
                        Place {
                            process: "Legacy.a".into(),
                            at: loc("src/helper.ts", 50),
                            via: vec![loc("src/legacy.ts", 10)],
                        },
                        Place {
                            process: "Legacy.b".into(),
                            at: loc("src/helper.ts", 50),
                            via: vec![loc("src/legacy.ts", 20)],
                        },
                        Place {
                            process: "Legacy.b".into(),
                            at: loc("src/legacy.ts", 21),
                            via: Vec::new(),
                        },
                    ],
                ),
                // Token *2.1 also reaches shared helper + unique place C
                mk_stmt(
                    11,
                    vec![
                        Place {
                            process: "Legacy.a".into(),
                            at: loc("src/helper.ts", 50),
                            via: vec![loc("src/legacy.ts", 11)],
                        },
                        Place {
                            process: "Legacy.c".into(),
                            at: loc("src/legacy.ts", 31),
                            via: Vec::new(),
                        },
                    ],
                ),
            ],
            actions: Vec::new(),
        });

        let trace = |tag: i64| {
            let mut vars = BTreeMap::new();
            vars.insert("tag".into(), super::super::value::Value::Int(tag));
            Rc::new(vec![TraceState { vars }])
        };
        let t_direct = trace(1);
        let t_tok0 = trace(2);
        let t_tok1 = trace(3);
        let t_direct_late = trace(4);

        let raw = vec![
            // Direct event hits helper first for OPEN->DONE
            Found {
                event: Event {
                    kind: EventKind::Stale,
                    at: "src/helper.ts:50:1".into(),
                    from: "OPEN".into(),
                    to: "DONE".into(),
                },
                trace: t_direct.clone(),
            },
            // Token *2.0 hits helper + legacy:21 for OPEN->DONE (helper must keep t_direct!)
            Found {
                event: Event {
                    kind: EventKind::Stale,
                    at: tla::place_token(2, 0),
                    from: "OPEN".into(),
                    to: "DONE".into(),
                },
                trace: t_tok0.clone(),
            },
            // Token *2.0 hits helper + legacy:21 first for DONE->OPEN
            Found {
                event: Event {
                    kind: EventKind::Terminal,
                    at: tla::place_token(2, 0),
                    from: "DONE".into(),
                    to: "OPEN".into(),
                },
                trace: t_tok0.clone(),
            },
            // Token *2.1 hits helper + legacy:31 for DONE->OPEN (helper must keep t_tok0!)
            Found {
                event: Event {
                    kind: EventKind::Terminal,
                    at: tla::place_token(2, 1),
                    from: "DONE".into(),
                    to: "OPEN".into(),
                },
                trace: t_tok1.clone(),
            },
            // Late direct event at helper for DONE->OPEN (must keep t_tok0!)
            Found {
                event: Event {
                    kind: EventKind::Terminal,
                    at: "src/helper.ts:50:1".into(),
                    from: "DONE".into(),
                    to: "OPEN".into(),
                },
                trace: t_direct_late,
            },
            // Reach event passes through untouched
            Found {
                event: Event {
                    kind: EventKind::Reach,
                    at: "-".into(),
                    from: "-".into(),
                    to: "OPEN".into(),
                },
                trace: t_tok0.clone(),
            },
        ];

        let expanded = expand_places(&model, raw);
        let tags: Vec<(EventKind, &str, &str, &str, i64)> = expanded
            .iter()
            .map(|f| {
                let tag = f.trace[0].vars["tag"].as_int().unwrap();
                (
                    f.event.kind,
                    f.event.at.as_str(),
                    f.event.from.as_str(),
                    f.event.to.as_str(),
                    tag,
                )
            })
            .collect();
        assert_eq!(
            tags,
            vec![
                (EventKind::Stale, "src/helper.ts:50:1", "OPEN", "DONE", 1),
                (EventKind::Stale, "src/legacy.ts:21:1", "OPEN", "DONE", 2),
                (EventKind::Terminal, "src/helper.ts:50:1", "DONE", "OPEN", 2),
                (EventKind::Terminal, "src/legacy.ts:21:1", "DONE", "OPEN", 2),
                (EventKind::Terminal, "src/legacy.ts:31:1", "DONE", "OPEN", 3),
                (EventKind::Reach, "-", "-", "OPEN", 2),
            ]
        );
        // Expanded places from the same token share the Rc trace without cloning states.
        assert!(Rc::ptr_eq(&expanded[2].trace, &expanded[3].trace));
    }
}
