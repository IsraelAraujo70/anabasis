//! Runs one TLA+ model on the embedded checker (everystate) and reads the
//! verdict back as data. The checker's own command line (`-json`) does the
//! work, so a verdict is the one the `everystate` binary gives for the same
//! spec and configuration; only the limits (time, states) are ours.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use everystate::checker::Watch;
use everystate::host::{Host, HostRef, NativeHost};
use serde::de::{MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A thread of its own per check: the checker recurses deeply on big specs.
const CHECK_THREAD_STACK_BYTES: usize = 128 * 1024 * 1024;

/// Stack left unused when the checker's recursion guard fires.
const STACK_HEADROOM_BYTES: usize = 16 * 1024 * 1024;

/// Why a run was stopped before it had a verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    Timeout,
    MaxStates,
    MaxMemory,
}

impl BudgetKind {
    pub fn label(self) -> &'static str {
        match self {
            BudgetKind::Timeout => "timeout",
            BudgetKind::MaxStates => "max_states",
            BudgetKind::MaxMemory => "max_memory",
        }
    }
}

/// What the run found, before comparing it with what the manifest expected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actual {
    Pass,
    /// `kind` is `invariant`, `property`, `deadlock`, ...; `name` is what was violated.
    Violates {
        kind: String,
        name: String,
    },
    /// The checker failed while evaluating the model (not a verdict about it).
    Error(String),
    Budget(BudgetKind),
    /// The spec or configuration cannot be read or parsed.
    Invalid(String),
}

/// The variables of a state, in the order the spec declares them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Vars(pub Vec<(String, String)>);

impl Serialize for Vars {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(self.0.iter().map(|(k, v)| (k, v)))
    }
}

impl<'de> Deserialize<'de> for Vars {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Ordered;
        impl<'de> Visitor<'de> for Ordered {
            type Value = Vars;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of variable values")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Vars, A::Error> {
                let mut vars = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, String>()? {
                    vars.push((k, v));
                }
                Ok(Vars(vars))
            }
        }
        de.deserialize_map(Ordered)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceStep {
    /// The action taken to reach this state (`None` for the initial state).
    pub action: Option<String>,
    pub state: Vars,
}

#[derive(Debug, Clone)]
pub struct RunResult {
    pub actual: Actual,
    pub distinct: u64,
    pub generated: u64,
    pub depth: u64,
    pub trace: Vec<TraceStep>,
    /// When set, overrides `trace.len()` (used when an expected violation was
    /// witnessed via `Watch` without materializing a trace that would be dropped).
    pub trace_len_override: Option<usize>,
}

impl RunResult {
    pub(super) fn of(actual: Actual) -> RunResult {
        RunResult {
            actual,
            distinct: 0,
            generated: 0,
            depth: 0,
            trace: Vec::new(),
            trace_len_override: None,
        }
    }

    pub fn trace_len(&self) -> usize {
        self.trace_len_override.unwrap_or(self.trace.len())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub timeout: Option<Duration>,
    /// The search may reach this many distinct states and no more.
    pub max_states: Option<u64>,
    /// Ceiling on the process's resident + swapped memory, in bytes.
    pub max_memory: Option<u64>,
    pub check_deadlock: bool,
    /// Threads the search may use (`0` counts as 1). They change how long a
    /// check takes, never what it finds: the checker expands states in the same
    /// order with any number of them.
    pub workers: usize,
}

/// Texts by file name. The folder does not count: the checker makes the path of
/// a module absolute before it reads it, and not that of a configuration.
type Files = Vec<(String, String)>;

#[derive(Default)]
struct Given {
    files: Files,
    /// What is not in `files` does not exist.
    closed: bool,
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The checker's host: the real file system, output kept in memory, and the
/// limits asked for through `cancelled` (the checker polls it while it runs, and
/// passes the answer on to its workers).
struct CheckHost {
    inner: NativeHost,
    given: Given,
    out: Rc<RefCell<String>>,
    deadline: Option<Instant>,
    max_states: Option<u64>,
    memory: Option<MemoryLimit>,
    watch: Option<Arc<Watch>>,
    tripped: Rc<Cell<Option<BudgetKind>>>,
}

/// A limit on what the process holds. Asking the system costs more than the
/// other limits, so it is asked now and then.
struct MemoryLimit {
    bytes: u64,
    next: Cell<Instant>,
}

const MEMORY_EVERY: Duration = Duration::from_millis(20);

impl MemoryLimit {
    /// Absolute ceiling on the process's resident + swapped memory.
    ///
    /// A relative delta stacks across sequential checks (when freed pages stay
    /// resident) and across concurrent `--jobs`, letting the process exceed the
    /// configured limit and hit the OS/cgroup OOM killer.
    fn new(limit: u64) -> Option<MemoryLimit> {
        everystate::memlimit::used()?;
        Some(MemoryLimit {
            bytes: limit,
            next: Cell::new(Instant::now()),
        })
    }

    fn passed_now(&self) -> bool {
        self.next.set(Instant::now() + MEMORY_EVERY);
        everystate::memlimit::used().is_some_and(|used| used > self.bytes)
    }

    fn passed(&self) -> bool {
        let now = Instant::now();
        if now < self.next.get() {
            return false;
        }
        self.passed_now()
    }
}

impl Host for CheckHost {
    fn read_file(&self, path: &str) -> Result<Vec<u8>, String> {
        let files = &self.given.files;
        match files.iter().find(|(name, _)| name == file_name(path)) {
            Some((_, text)) => Ok(text.clone().into_bytes()),
            None if self.given.closed => Err(format!("'{path}' is not in the model")),
            None => self.inner.read_file(path),
        }
    }
    fn write_file(&self, path: &str, data: &[u8]) -> Result<(), String> {
        self.inner.write_file(path, data)
    }
    fn append_file(&self, path: &str, data: &[u8]) -> Result<(), String> {
        self.inner.append_file(path, data)
    }
    fn exists(&self, path: &str) -> bool {
        let files = &self.given.files;
        files.iter().any(|(name, _)| name == file_name(path))
            || (!self.given.closed && self.inner.exists(path))
    }
    fn env(&self) -> Vec<(String, String)> {
        self.inner.env()
    }
    fn exec(
        &self,
        command: &[String],
        env: Option<&[(String, String)]>,
    ) -> Result<(i32, String, String), String> {
        self.inner.exec(command, env)
    }
    fn print(&self, s: &str) {
        self.out.borrow_mut().push_str(s);
    }
    fn now_ms(&self) -> f64 {
        self.inner.now_ms()
    }
    fn cwd(&self) -> String {
        self.inner.cwd()
    }
    fn cancelled(&self) -> bool {
        if self.watch.as_ref().is_some_and(|w| w.should_stop()) {
            return true;
        }
        if self.tripped.get().is_some() {
            return true;
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            self.tripped.set(Some(BudgetKind::Timeout));
            return true;
        }
        if self.memory.as_ref().is_some_and(MemoryLimit::passed) {
            self.tripped.set(Some(BudgetKind::MaxMemory));
            return true;
        }
        if let Some(max) = self.max_states {
            let distinct = everystate::eval::ev().stats.distinct.get();
            if u64::try_from(distinct).is_ok_and(|d| d > max) {
                self.tripped.set(Some(BudgetKind::MaxStates));
                return true;
            }
        }
        false
    }
    fn state_limit(&self) -> Option<u64> {
        self.max_states
    }
    fn has_cancel(&self) -> bool {
        self.deadline.is_some()
            || self.max_states.is_some()
            || self.memory.is_some()
            || self.watch.is_some()
    }
}

/// Checks `spec` against `cfg` within `limits`. Never panics: a failure of the
/// checker itself comes back as [`Actual::Error`].
pub fn run_model(spec: &Path, cfg: &Path, limits: Limits) -> RunResult {
    for (label, path) in [("spec", spec), ("configuration", cfg)] {
        if !path.is_file() {
            return RunResult::of(Actual::Invalid(format!(
                "the {label} '{}' does not exist",
                path.display()
            )));
        }
    }
    run(spec, cfg, Given::default(), limits, None)
}

/// Checks a model given as text: its modules by file name, the one to run first,
/// and its configuration.
pub fn run_text(modules: Vec<(String, String)>, cfg: &str, limits: Limits) -> RunResult {
    run_given(modules, cfg, limits, None, false)
}

/// As [`run_text`], for a model that is whole in `modules`: nothing else is read from the disk, so
/// what it finds depends on nothing that is not given here. `watch` has rules that are looked at
/// without ending the search.
pub(super) fn run_closed(
    modules: Vec<(String, String)>,
    cfg: &str,
    limits: Limits,
    watch: Option<Arc<Watch>>,
) -> RunResult {
    run_given(modules, cfg, limits, watch, true)
}

fn run_given(
    modules: Vec<(String, String)>,
    cfg: &str,
    limits: Limits,
    watch: Option<Arc<Watch>>,
    closed: bool,
) -> RunResult {
    let Some((main, _)) = modules.first() else {
        return RunResult::of(Actual::Invalid("there is no module".into()));
    };
    let name = main.clone();
    let mut files = modules;
    files.push(("model.cfg".into(), cfg.into()));
    run(
        Path::new(&name),
        Path::new("model.cfg"),
        Given { files, closed },
        limits,
        watch,
    )
}

fn run(
    spec: &Path,
    cfg: &Path,
    given: Given,
    limits: Limits,
    watch: Option<Arc<Watch>>,
) -> RunResult {
    let spec = spec.to_string_lossy().into_owned();
    let cfg = cfg.to_string_lossy().into_owned();
    let handle = std::thread::Builder::new()
        .name("anabasis-check".into())
        .stack_size(CHECK_THREAD_STACK_BYTES)
        .spawn(move || everystate::arena::run(|| run_in_arena(&spec, &cfg, given, limits, watch)));
    let handle = match handle {
        Ok(h) => h,
        Err(e) => {
            return RunResult::of(Actual::Error(format!(
                "failed to start the checker thread: {e}"
            )));
        }
    };
    let result = match handle.join() {
        Ok(result) => result,
        Err(payload) => {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            RunResult::of(Actual::Error(format!("the checker panicked: {detail}")))
        }
    };
    if limits.max_memory.is_some() {
        everystate::memlimit::reclaim();
    }
    result
}

fn run_in_arena(
    spec: &str,
    cfg: &str,
    given: Given,
    limits: Limits,
    watch: Option<Arc<Watch>>,
) -> RunResult {
    // Without a limit, runaway recursion in a spec overflows the thread and aborts the whole process.
    everystate::eval::set_stack_limit(CHECK_THREAD_STACK_BYTES - STACK_HEADROOM_BYTES);
    let out = Rc::new(RefCell::new(String::new()));
    let tripped = Rc::new(Cell::new(None));
    let deadline = limits.timeout.and_then(|t| Instant::now().checked_add(t));
    let memory = limits.max_memory.and_then(MemoryLimit::new);
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return RunResult::of(Actual::Budget(BudgetKind::Timeout));
    }
    if memory.as_ref().is_some_and(MemoryLimit::passed_now) {
        everystate::memlimit::reclaim();
        if memory.as_ref().is_some_and(MemoryLimit::passed_now) {
            return RunResult::of(Actual::Budget(BudgetKind::MaxMemory));
        }
    }
    let host: HostRef = Rc::new(CheckHost {
        inner: NativeHost,
        given,
        out: out.clone(),
        deadline,
        max_states: limits.max_states,
        memory,
        watch: watch.clone(),
        tripped: tripped.clone(),
    });
    let mut argv = vec!["-json".to_string(), "-config".to_string(), cfg.to_string()];
    if !limits.check_deadlock {
        argv.push("-deadlock".to_string());
    }
    if limits.workers > 1 {
        argv.extend(["-workers".to_string(), limits.workers.to_string()]);
    }
    argv.push(spec.to_string());
    let code = everystate::cli::run_cli_with_watch(&argv, host, &[], watch.clone());
    let text = out.borrow().clone();
    let watch_stopped = watch.as_ref().is_some_and(|w| w.should_stop());
    interpret_with_watch(&text, code, tripped.get(), limits.max_states, watch_stopped)
}

/// The checker's `-json` result line.
#[derive(Deserialize)]
struct RawResult {
    status: String,
    name: Option<String>,
    message: Option<String>,
    #[serde(default)]
    distinct: u64,
    #[serde(default)]
    generated: u64,
    #[serde(default)]
    depth: u64,
    #[serde(default)]
    trace: Vec<TraceStep>,
}

/// Reads the checker's `-json` line. `tripped` is the limit that stopped the run, if any.
///
/// A run past a limit has no verdict, whatever it printed: evaluations fail once
/// it is stopped, and an operator that catches errors could turn that into a
/// violation or a pass. The state limit is also held against the final count,
/// as the checker only polls it now and then, and how often depends on the
/// number of workers.
#[cfg(test)]
pub(super) fn interpret(
    output: &str,
    exit_code: i32,
    tripped: Option<BudgetKind>,
    max_states: Option<u64>,
) -> RunResult {
    interpret_with_watch(output, exit_code, tripped, max_states, false)
}

fn interpret_with_watch(
    output: &str,
    exit_code: i32,
    tripped: Option<BudgetKind>,
    max_states: Option<u64>,
    watch_stopped: bool,
) -> RunResult {
    let Some(line) = output
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
    else {
        return match tripped {
            Some(kind) => RunResult::of(Actual::Budget(kind)),
            None => RunResult::of(Actual::Error(format!(
                "the checker printed no result (exit {exit_code})"
            ))),
        };
    };
    let raw: RawResult = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => {
            return RunResult::of(Actual::Error(format!(
                "unreadable checker result (exit {exit_code}): {e}"
            )));
        }
    };
    let status = raw.status;
    let message = raw.message.unwrap_or_default();
    let violation = |kind: &str| Actual::Violates {
        kind: kind.to_string(),
        name: raw.name.clone().unwrap_or_else(|| status.clone()),
    };
    let over = max_states.is_some_and(|max| raw.distinct > max);
    let stopped = tripped.or(over.then_some(BudgetKind::MaxStates));
    let actual = match status.as_str() {
        _ if stopped.is_some() => Actual::Budget(stopped.expect("checked")),
        "ok" => Actual::Pass,
        "invariant" | "invariant-init" => violation("invariant"),
        "liveness" | "action-property" | "implied-init" => violation("property"),
        "deadlock" => Actual::Violates {
            kind: "deadlock".into(),
            name: "Deadlock".into(),
        },
        "setup-error" => Actual::Invalid(message),
        "cancelled" if watch_stopped => Actual::Pass,
        "cancelled" => Actual::Budget(BudgetKind::Timeout),
        other => Actual::Error(if message.is_empty() {
            format!("the checker stopped with '{other}' (exit {exit_code})")
        } else {
            message
        }),
    };
    RunResult {
        actual,
        distinct: raw.distinct,
        generated: raw.generated,
        depth: raw.depth,
        trace: if stopped.is_some() {
            Vec::new()
        } else {
            raw.trace
        },
        trace_len_override: None,
    }
}
