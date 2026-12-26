//! Command-line driver (port of main.ts). Accepts TLC's flags and prints TLC-compatible output,
//! including `-tool` framing, `-dump`, the XMLExporter emulation and the `java` command-line shim.
use crate::cfg::parse_config;
use crate::checker::*;
use crate::eval::StateRef;
use crate::host::{timestamp, HostRef};
use crate::intern::*;
use crate::liveness::model_check;
use crate::memlimit::{self, Limit};
use crate::model::*;
use crate::ast::{Res, E, K, N};
use crate::modules::{def_level, for_children, Def, Loader, SourceResolver, Sym};
use std::collections::HashMap;
use crate::pprint::ppr;
use crate::stdlib::{build_stdlib, global_defs};
use crate::value::fmt;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

// ---- path helpers (pure string operations: no file-system access) ----
/// On Windows, backslashes are separators too; everything is handled with forward slashes, which
/// Windows file APIs accept.
fn norm(p: &str) -> String {
    if cfg!(windows) { p.replace('\\', "/") } else { p.to_string() }
}
/// A Windows drive prefix such as `C:` at the start of a path.
fn drive(p: &str) -> Option<&str> {
    let b = p.as_bytes();
    if cfg!(windows) && b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() { Some(&p[..2]) } else { None }
}
pub fn path_join(a: &str, b: &str) -> String {
    let (a, b) = (norm(a), norm(b));
    if b.starts_with('/') || drive(&b).is_some() || a.is_empty() {
        return b;
    }
    if a.ends_with('/') { format!("{}{}", a, b) } else { format!("{}/{}", a, b) }
}
pub fn path_resolve(cwd: &str, p: &str) -> String {
    let full = path_join(cwd, p);
    let (prefix, rest) = match drive(&full) {
        Some(d) => (d.to_string(), &full[2..]),
        None => (String::new(), &full[..]),
    };
    let mut parts: Vec<&str> = vec![];
    for seg in rest.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    format!("{}/{}", prefix, parts.join("/"))
}
fn last_sep(p: &str) -> Option<usize> {
    if cfg!(windows) { p.rfind(|c| c == '/' || c == '\\') } else { p.rfind('/') }
}
pub fn dirname(p: &str) -> String {
    match last_sep(p) {
        Some(0) => "/".to_string(),
        Some(i) => p[..i].to_string(),
        None => ".".to_string(),
    }
}
pub fn basename<'a>(p: &'a str, ext: &str) -> &'a str {
    let b = match last_sep(p) {
        Some(i) => &p[i + 1..],
        None => p,
    };
    if !ext.is_empty() && b.ends_with(ext) && b.len() > ext.len() { &b[..b.len() - ext.len()] } else { b }
}

fn commas(n: f64) -> String {
    let s = format!("{}", n.round() as i64);
    let (neg, digits) = match s.strip_prefix('-') {
        Some(d) => (true, d.to_string()),
        None => (false, s),
    };
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    if neg { format!("-{}", out) } else { out }
}

/// The value of a variable in TLC syntax; `null` for a variable the state leaves unassigned (only the
/// last state of a simulation trace that an action did not completely specify has such variables).
pub(crate) fn var_text(s: &StateRef, i: usize) -> String {
    if s.is_undef(i) { "null".to_string() } else { fmt(&s.get(i)) }
}
pub fn state_text(model: &Model, s: &StateRef) -> String {
    let vars = &model.vars;
    if vars.len() == 1 {
        return format!("{} = {}\n", vars[0].name, ppr(&var_text(s, 0)));
    }
    let mut out = String::new();
    for (i, v) in vars.iter().enumerate() {
        out += &format!("/\\ {} = {}\n", v.name, ppr(&var_text(s, i)));
    }
    out
}
/// The Java stand-in announces itself as TLC 2.19 (the tla2tools 1.7.4 release), which names a step after
/// the operator alone: `Run`. TLC since 1.8.0, which the `everystate` command follows, adds the arguments:
/// `Run(TRUE)`. Either way the error trace and the edges of `-dump dot,actionlabels` use the same name.
pub static TLC_2_19_NAMES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
fn action_args(a: &Action) -> &str {
    if TLC_2_19_NAMES.load(std::sync::atomic::Ordering::Relaxed) {
        ""
    } else {
        &a.params
    }
}
/// TLC's message 2116 (MP.java): the properties that the counterexample violates, by name. TLC 2.19 did
/// not name them, and neither does TLC when it finds none violated on the states it prints.
fn temporal_violated(names: &[String]) -> String {
    if TLC_2_19_NAMES.load(std::sync::atomic::Ordering::Relaxed) {
        return "Temporal properties were violated.\n".to_string();
    }
    match names {
        [] => "Temporal properties were violated.\n".to_string(),
        [one] => format!("Temporal property {} was violated.\n", one),
        [a, b] => format!("Temporal properties {} and {} were violated.\n", a, b),
        [first @ .., last] => format!("Temporal properties {}, and {} were violated.\n", first.join(", "), last),
    }
}
/// The arguments in the label of an edge of `-dump dot,actionlabels`: TLC takes them from the action's
/// context, which has one value for a name (`P(a)!Op(a, b)` is `P!Op(0,77,1)` in a trace, `P!Op(0,1)` here).
fn edge_args(a: &Action) -> std::borrow::Cow<'_, str> {
    let context = a.context();
    if context.len() == a.param_vals.len() || TLC_2_19_NAMES.load(std::sync::atomic::Ordering::Relaxed) {
        return action_args(a).into();
    }
    let shown: Vec<String> = context.iter().map(|(_, v)| if matches!(v, crate::value::Value::Undef) { "?".to_string() } else { fmt(v) }).collect();
    format!("({})", shown.join(",")).into()
}
pub fn action_label(a: Option<&Action>) -> String {
    match a {
        None => "<Initial predicate>".to_string(),
        Some(a) => format!("<{}{} line {}, col {} to line {}, col {} of module {}>", a.name, action_args(a), a.loc[0], a.loc[1], a.loc[2], a.loc[3], a.module),
    }
}

pub(crate) struct Reporter {
    pub(crate) tool: bool,
    pub(crate) host: HostRef,
    /// Simulation mode only: the label of the first state of a trace (TLC names the initial predicate
    /// there instead of printing `<Initial predicate>`).
    pub(crate) init_label: RefCell<Option<String>>,
    /// `-coverage`: the report, printed in front of the final state counts (once)
    pub(crate) coverage: RefCell<Option<Vec<CoverLine>>>,
    /// What the warnings say about the options given that have no effect here
    pub(crate) warnings: Vec<String>,
}
impl Reporter {
    fn new(tool: bool, host: HostRef, warnings: Vec<String>) -> Reporter {
        Reporter { tool, host, init_label: RefCell::new(None), coverage: RefCell::new(None), warnings }
    }
    /// Prints the `-json` result `o`, with the member `warnings` when there are any: the run prints
    /// nothing else, so a warning has no other place.
    pub(crate) fn json(&self, o: &str) {
        let mut o = o.to_string();
        if !self.warnings.is_empty() {
            let mut w = String::from(",\"warnings\":[");
            for (i, t) in self.warnings.iter().enumerate() {
                if i > 0 {
                    w.push(',');
                }
                json_str(t, &mut w);
            }
            w.push(']');
            o.insert_str(o.len() - 1, &w);
        }
        self.host.print(&format!("{}\n", o));
    }
    // cls: 0 none, 1 error, 2 bug, 3 warning, 4 state
    pub(crate) fn msg(&self, code: u32, cls: u32, text: &str) {
        if self.tool {
            self.host.print(&format!("@!@!@STARTMSG {}:{} @!@!@\n{}\n@!@!@ENDMSG {} @!@!@\n", code, cls, text, code));
        } else {
            let prefix = match cls {
                1 => "Error: ",
                3 => "Warning: ",
                4 => "State ",
                _ => "",
            };
            self.host.print(&format!("{}{}\n", prefix, text));
        }
    }
    /// The text of a message that reports an exception TLC has a message of its own for: in `-tool`
    /// mode TLC frames that one inside it (2117, the state of a counterexample that it cannot find again).
    fn inner_message<'a>(&self, text: &'a str) -> std::borrow::Cow<'a, str> {
        const LOST: &str = "Failed to recover the next state from its fingerprint.";
        match text.strip_suffix(LOST) {
            Some(before) if self.tool && before.ends_with("EvalException\n: ") => format!("{}@!@!@STARTMSG 2117:0 @!@!@\n{}\n@!@!@ENDMSG 2117 @!@!@", before, LOST).into(),
            _ => text.into(),
        }
    }
    fn plain(&self, text: &str) {
        self.host.print(&format!("{}\n", text));
    }
    pub(crate) fn now(&self) -> String {
        timestamp(self.host.now_ms())
    }
    /// The last line of a run that started at `t0`.
    fn finished(&self, t0: f64) {
        let ms = (self.host.now_ms() - t0).max(0.0) as i64;
        let s = ms / 1000;
        let dur = if self.tool {
            format!("{}ms", ms)
        } else if s < 60 {
            format!("{:02}s", s)
        } else if s < 3600 {
            format!("{:02}min {:02}s", s / 60, s % 60)
        } else {
            format!("{:02}h {:02}min", s / 3600, (s % 3600) / 60)
        };
        self.msg(2186, 0, &format!("Finished in {} at ({})", dur, self.now()));
    }
    /// TLC's coverage report (`CostModelCreator.report`), as far as it is about the initial predicates
    /// and the actions: see CONFORMANCE.md for the lines of TLC's that are left out.
    /// `t0`: when the run started (TLC has another last line after five minutes).
    pub(crate) fn coverage(&self, t0: f64) {
        let Some(lines) = self.coverage.borrow_mut().take() else { return };
        self.msg(2201, 0, &format!("The coverage statistics at {} (see https://explain.tlapl.us/module-coverage-statistics for how to interpret the following statistics).", self.now()));
        for l in &lines {
            self.msg(if l.init { 2773 } else { 2772 }, 0, &format!("{}: {}:{}", l.label, l.distinct, l.generated));
        }
        if self.host.now_ms() - t0 > 300_000.0 {
            self.msg(2777, 0, "End of statistics (please note that for performance reasons large models\nare best checked with coverage and cost statistics disabled).");
        } else {
            self.msg(2202, 0, "End of statistics.");
        }
    }
}

/// The `coverage` member of the `-json` result: the lines of the report.
fn coverage_json(lines: &[CoverLine]) -> String {
    let mut o = String::from(",\"coverage\":[");
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            o.push(',');
        }
        o += "{\"label\":";
        json_str(&l.label, &mut o);
        if l.init {
            o += ",\"init\":true";
        }
        o += &format!(",\"distinct\":{},\"generated\":{}}}", l.distinct, l.generated);
    }
    o.push(']');
    o
}

pub(crate) fn exit_code(status: &str) -> i32 {
    match status {
        "ok" => 0,
        "assumption" => 10,
        "deadlock" => 11,
        "invariant" | "invariant-init" => 12,
        "action-property" | "implied-init" | "liveness" => 13,
        "incomplete" => 75,
        _ => 255,
    }
}

/// TLC's exit status for the result of a run (EC.errorConstantToExitStatus).
pub(crate) fn exit_of(res: &CheckResult) -> i32 {
    if let Some(x) = res.exit {
        return x;
    }
    if res.call_stack.is_some() {
        return 75;
    }
    match res.code {
        Some(2111) => 76,
        Some(2253) => 77,
        // initial states and no action to expand them with
        Some(2115) => 75,
        // an assumption or postcondition that is false or cannot be evaluated
        Some(2105 | 2404 | 2405 | 2780) => 10,
        // TLC: a temporal counterexample completed during the search ends the run like an invariant violation
        _ if res.finite => 12,
        _ => exit_code(res.status),
    }
}

fn json_str(s: &str, o: &mut String) {
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '\x08' => o.push_str("\\b"),
            '\x0c' => o.push_str("\\f"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
}

/// The exit status of a run that came to a verdict, and not to an error.
pub(crate) fn is_verdict(exit: i32) -> bool {
    matches!(exit, 0 | 10..=13)
}

/// `-json -continue`: TLC forgets the violations it goes on after. The result here is the `first` one,
/// with the counts of the whole run `res`, unless that ended with an error.
pub(crate) fn or_violation(res: CheckResult, first: Option<CheckResult>) -> CheckResult {
    match first {
        Some(v) if is_verdict(exit_of(&res)) => CheckResult { generated: res.generated, distinct: res.distinct, queue: res.queue, depth: res.depth, print_summary: res.print_summary, ..v },
        _ => res,
    }
}

/// How far a search has come.
#[derive(Clone, Copy, Default)]
struct Counts {
    generated: u64,
    distinct: u64,
    queue: u64,
    depth: u32,
}
impl Counts {
    fn json(&self) -> String {
        format!(",\"generated\":{},\"distinct\":{},\"queue\":{},\"depth\":{}", self.generated, self.distinct, self.queue, self.depth)
    }
}

/// The `-json` result line (also what the WebAssembly API returns).
pub fn result_json(model: &Model, res: &CheckResult, extended: bool) -> String {
    let counts = Counts { generated: res.generated, distinct: res.distinct, queue: res.queue, depth: res.depth };
    result_json_with(model, res, extended, &counts.json())
}

/// `result_json` with the given text for the state counts (simulation mode reports its own).
pub fn result_json_with(model: &Model, res: &CheckResult, extended: bool, counts: &str) -> String {
    let mut o = String::with_capacity(256);
    o.push_str("{\"status\":");
    json_str(res.status, &mut o);
    if let Some(n) = &res.name {
        o.push_str(",\"name\":");
        json_str(n, &mut o);
    }
    if let Some(m) = &res.message {
        o.push_str(",\"message\":");
        json_str(m, &mut o);
    }
    o.push_str(counts);
    if let Some(l) = res.loop_to {
        o.push_str(&format!(",\"loopTo\":{}", l));
    }
    if extended {
        if res.status == "liveness" {
            o.push_str(",\"loopAction\":");
            match res.loop_action {
                Some(a) => json_str(&model.actions[a].name, &mut o),
                None => o.push_str("null"),
            }
        }
        if let Some(c) = res.code {
            o.push_str(&format!(",\"code\":{}", c));
        }
        o.push_str(",\"vars\":[");
        for (j, v) in model.vars.iter().enumerate() {
            if j > 0 {
                o.push(',');
            }
            json_str(&v.name.to_string(), &mut o);
        }
        o.push(']');
    }
    if let Some(tr) = &res.trace {
        o.push_str(",\"trace\":[");
        for (i, t) in tr.iter().enumerate() {
            if i > 0 {
                o.push(',');
            }
            o.push_str("{\"action\":");
            match t.action {
                Some(a) => json_str(&model.actions[a].name, &mut o),
                None => o.push_str("null"),
            }
            o.push_str(",\"state\":{");
            for (j, v) in model.vars.iter().enumerate() {
                if j > 0 {
                    o.push(',');
                }
                json_str(&v.name.to_string(), &mut o);
                o.push(':');
                json_str(&var_text(&t.state, j), &mut o);
            }
            o.push_str("}}");
        }
        o.push(']');
    }
    o.push('}');
    o
}

pub fn setup_error_json(e: &Fail) -> (String, i32) {
    let (kind, msg) = match e {
        Fail::Tla(t) => (t.kind, t.msg.clone()),
        Fail::Check { message, .. } => ("error", message.clone()),
        Fail::Found => ("error", "internal error".to_string()),
    };
    let mut o = String::from("{\"status\":\"setup-error\",\"kind\":");
    json_str(kind, &mut o);
    o.push_str(",\"message\":");
    json_str(&msg, &mut o);
    o.push('}');
    let code = match kind {
        "config" | "real" => 151,
        "number" => 255,
        "tautology" => 77,
        _ => 150,
    };
    (o, code)
}

struct CliEvents<'r> {
    rep: &'r Reporter,
    json: bool,
    first: bool,
    /// When the search began, then when the last progress line was printed
    last_progress: f64,
    /// The counts the search last gave, for the message of `-Xmx`
    counts: Arc<Mutex<Counts>>,
    t0: f64,
    /// `-json -continue`: the first violation
    violation: Option<CheckResult>,
}
impl CliEvents<'_> {
    /// TLC's line in front of whatever it says about the initial states, once.
    fn computing_init(&mut self) {
        if std::mem::take(&mut self.first) {
            self.rep.msg(2189, 0, "Computing initial states...");
        }
    }
}
impl Events for CliEvents<'_> {
    fn violation(&mut self, model: &Model, r: CheckResult) {
        if self.json {
            self.violation.get_or_insert(r);
        } else {
            self.computing_init();
            report(self.rep, model, &r, self.t0);
        }
    }
    fn wants_violation(&self) -> bool {
        self.violation.is_none()
    }
    fn init_done(&mut self, init_generated: u64, init_distinct: u64) {
        *self.counts.lock().unwrap() = Counts { generated: init_generated, distinct: init_distinct, queue: init_distinct, depth: 1 };
        self.last_progress = self.rep.host.now_ms();
        if self.json {
            return;
        }
        self.computing_init();
        let rep = self.rep;
        if init_generated == init_distinct {
            rep.msg(2190, 0, &format!("Finished computing initial states: {} distinct state{} generated at {}.", init_distinct, if init_distinct == 1 { "" } else { "s" }, rep.now()));
        } else {
            rep.msg(
                2191,
                0,
                &format!("Finished computing initial states: {} state{} generated, with {} of them distinct at {}.", init_generated, if init_generated == 1 { "" } else { "s" }, init_distinct, rep.now()),
            );
        }
    }
    fn progress(&mut self, depth: u32, generated: u64, distinct: u64, queue: u64) {
        *self.counts.lock().unwrap() = Counts { generated, distinct, queue, depth };
        let now = self.rep.host.now_ms();
        if self.json || now - self.last_progress <= 60000.0 {
            return;
        }
        self.last_progress = now;
        let rep = self.rep;
        rep.msg(
            2200,
            0,
            &format!("Progress({}) at {}: {} states generated, {} distinct states found, {} states left on queue.", depth, rep.now(), commas(generated as f64), commas(distinct as f64), commas(queue as f64)),
        );
    }
    fn note(&mut self, text: &str) {
        if !self.json {
            self.rep.plain(text);
        }
    }
    fn liveness(&mut self, phase: &str, branches: usize, depth: u32, generated: u64, distinct: u64) {
        if self.json {
            return;
        }
        let rep = self.rep;
        match phase {
            "branches" => rep.msg(2212, 0, &format!("Implied-temporal checking--satisfiability problem has {} branches.", branches)),
            // "start": the check of the complete graph at the end; "current": a periodic check of the
            // graph of the `distinct` states expanded so far (TLC prints no progress line before that
            // one); "off": -lncheck off, the end of the search without a check
            "start" | "current" | "off" => {
                if !rep.tool && phase != "current" {
                    rep.msg(
                        2200,
                        0,
                        &format!("Progress({}) at {}: {} states generated, {} distinct states found, 0 states left on queue.", depth, rep.now(), commas(generated as f64), commas(distinct as f64)),
                    );
                }
                if phase != "off" {
                    rep.msg(
                        2192,
                        0,
                        &format!(
                            "Checking {}temporal properties for the {} state space with {} total distinct states at ({})",
                            if branches > 1 { format!("{} branches of ", branches) } else { String::new() },
                            if phase == "start" { "complete" } else { "current" },
                            distinct as usize * branches,
                            rep.now()
                        ),
                    );
                }
            }
            _ => rep.msg(2267, 0, &format!("Finished checking temporal properties in 00s at {}", rep.now())),
        }
    }
}

const USAGE: &str = concat!("everystate ", env!("CARGO_PKG_VERSION"), " - a TLA+ model checker (TLC-compatible command line)\n\nUsage: everystate [options] SPEC[.tla]\n\n  -config FILE        configuration file (default: SPEC.cfg)\n  -deadlock           do not check for deadlock\n  -continue           report every violation of an invariant or an action property and go on;\n                      as in TLC the exit status is then 0 (with -json: that of the first violation)\n  -simulate [num=N][,file=PREFIX]   random simulation: generate N behaviors instead of all states\n                      (without num=N it runs until an error is found; with -json the default is 1000)\n  -generate [num=N]   like -simulate, but each step makes one successor by random choices instead of\n                      all successors of an action (TLC's generator, for statistics over behaviors)\n  -depth N            simulation: maximal length of a behavior (default 100)\n  -seed N, -aril N    simulation: seed of the random choices (the same seed repeats the run)\n  -tool               machine-readable output (TLC's -tool message framing)\n  -dump [dot[,actionlabels]] FILE   write the reachable state graph\n  -dump projected:VAR FILE   write the state graph merged on the values of variable VAR, as JSON\n                      (FILE.json: the initial values, and the changes of VAR with their actions)\n  -json               print a single JSON result object instead of TLC-style output\n  -workers N|auto     search with N threads (auto: one per core); the result is the same as with 1\n  -XmxSIZE            stop with exit status 255 when the check needs more memory than SIZE, such as\n                      -Xmx512m or -Xmx4g (TLC's java option; without it there is no limit)\n  -store sqlite:FILE  keep the states found in the SQLite database FILE instead of in memory\n                      (one worker; needs a build with the sqlite feature)\n  -lncheck default|final|off   when temporal properties are checked: during the search and at the\n                      end (default), at the end only (final), never (off)\n  -DTLA-Library=DIR[:DIR...]   more directories to look for modules in (TLC's java option)\n  -fp N, -metadir DIR, ...   accepted for compatibility\n\n       everystate conform [options] -trace TRACE SPEC[.tla]\n\n  checks that a recorded run of the real system (JSON Lines) is a behaviour of the spec;\n  exit status 0 conforms, 20 does not conform (see: everystate conform -help)\n\nExit status: 0 success, 10 assumption, 11 deadlock, 12 safety, 13 liveness, 14 Assert, 75 evaluation error, 150 parse error, 151 config error.\n");

/// `-store sqlite:FILE`: the provider that keeps the states in that database.
#[cfg(feature = "sqlite")]
fn open_store(file: &str) -> Result<Box<dyn crate::store::StateStore>, String> {
    // EVERYSTATE_STORE_CHUNK: bytes per chunk (test hook)
    let chunk = std::env::var("EVERYSTATE_STORE_CHUNK").ok().and_then(|v| v.parse().ok());
    Ok(Box::new(crate::store::sql::File::open(file, chunk)?))
}
#[cfg(not(feature = "sqlite"))]
fn open_store(_: &str) -> Result<Box<dyn crate::store::StateStore>, String> {
    Err("this build has no SQLite state store".into())
}

/// The number of cores, which is what `-workers auto` means.
fn cores() -> usize {
    #[cfg(not(target_arch = "wasm32"))]
    return std::thread::available_parallelism().map_or(1, |n| n.get());
    #[cfg(target_arch = "wasm32")]
    1
}

/// `-workers N` with N > 1. EVERYSTATE_PAR_MIN (smallest level searched in parallel; setting it also
/// starts the workers at once) and EVERYSTATE_PAR_CHUNK (states per unit of work) are test hooks.
#[cfg(not(target_arch = "wasm32"))]
fn par_config(workers: usize, root_name: &str, cfg_text: String, sources: Vec<(String, String)>) -> Option<ParConfig> {
    if workers < 2 {
        return None;
    }
    let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<usize>().ok());
    let min = num("EVERYSTATE_PAR_MIN");
    Some(ParConfig {
        workers,
        factory: crate::par::model_factory(root_name.to_string(), cfg_text, sources),
        min_frontier: min.unwrap_or(64).max(1),
        eager: min.is_some(),
        chunk: num("EVERYSTATE_PAR_CHUNK").unwrap_or(0),
    })
}
#[cfg(target_arch = "wasm32")]
fn par_config(_: usize, _: &str, _: String, _: Vec<(String, String)>) -> Option<ParConfig> {
    None
}

/// Refuses a `-Xmx` option that has no size, as the JVM does: on standard error, with exit status 1.
fn invalid_heap_size(option: &str) -> i32 {
    eprintln!("Invalid maximum heap size: {}", option);
    1
}

/// `-Xmx`: from now until `memlimit::lift`, a run that exceeds the limit ends as TLC does when its heap
/// is full (EC.SYSTEM_OUT_OF_MEMORY), with one more line that names the limit.
#[cfg(not(target_arch = "wasm32"))]
fn limit_memory(limit: Limit, rep: &Reporter, json: bool, t0: f64, sim: Option<crate::simulate::SimOptions>, counts: Arc<Mutex<Counts>>) {
    let (tool, warnings) = (rep.tool, rep.warnings.clone());
    memlimit::watch(limit.bytes, move || {
        let rep = Reporter::new(tool, Rc::new(crate::host::NativeHost), warnings);
        // (kept locked: should standard output block, the search waits at its next count)
        let counts = counts.lock().unwrap();
        let text = format!(
            "Java ran out of memory.  Running Java with a larger memory allocation\n\
             pool (heap) may fix this.  But it won't help if some state has an enormous\n\
             number of successor states, or if TLC must compute the value of a huge set.\n\
             java.lang.OutOfMemoryError: everystate exceeded {}{}.",
            limit.option,
            if counts.distinct > 1 { format!(" with at least {} distinct states", commas(counts.distinct as f64)) } else { String::new() }
        );
        if json {
            let mut o = String::from("{\"status\":\"error\",\"message\":");
            json_str(&text, &mut o);
            o += &sim.map_or_else(|| counts.json(), |s| crate::simulate::counts_json(&Default::default(), &s));
            rep.json(&(o + "}"));
        } else {
            rep.msg(1001, 1, &text);
            rep.finished(t0);
        }
        exit_code("error")
    });
}

struct Dump {
    file: String,
    dot: bool,
    opts: String,
    /// `-dump projected:VAR`: the name, then the index of VAR once the model is built
    var: Option<String>,
    project: Option<usize>,
}

/// Module sources: the spec's directory, then the library paths, then the bundled modules.
pub fn file_resolver(host: HostRef, dirs: Vec<String>, parsed: Rc<RefCell<Vec<String>>>) -> SourceResolver {
    Box::new(move |name: &str| {
        for d in &dirs {
            let p = path_join(d, &format!("{}.tla", name));
            if host.exists(&p) {
                if let Ok(bytes) = host.read_file(&p) {
                    parsed.borrow_mut().push(p);
                    return Some(String::from_utf8_lossy(&bytes).into_owned());
                }
            }
        }
        crate::bundled::BUNDLED.iter().find(|(n, _)| *n == name).map(|(_, s)| s.to_string())
    })
}

pub fn run_cli(argv: &[String], host: HostRef, library_paths: &[String]) -> i32 {
    run_tlc(argv, host, library_paths, None, None)
}

/// anabasis: `run_cli` with optional non-stopping latched invariant observers (`Watch`).
pub fn run_cli_with_watch(argv: &[String], host: HostRef, library_paths: &[String], watch: Option<Arc<Watch>>) -> i32 {
    run_tlc(argv, host, library_paths, None, watch)
}

/// `limit`: the `-Xmx` among the options of the `java` stand-in.
fn run_tlc(argv: &[String], host: HostRef, library_paths: &[String], mut limit: Option<Limit>, watch: Option<Arc<Watch>>) -> i32 {
    // -DTLA-Library=DIR[:DIR...], as on the java command line of TLC: more directories to look for
    // modules in, after the spec's own
    if argv.iter().any(|a| a.starts_with("-DTLA-Library=")) {
        let mut libs = library_paths.to_vec();
        let mut rest: Vec<String> = vec![];
        for a in argv {
            match a.strip_prefix("-DTLA-Library=") {
                Some(l) => libs.extend(l.split([':', ';']).filter(|x| !x.is_empty()).map(|x| x.to_string())),
                None => rest.push(a.clone()),
            }
        }
        return run_tlc(&rest, host, &libs, limit, watch);
    }
    // `everystate conform ...`: trace conformance (a lone `conform` is still the spec conform.tla)
    if argv.len() > 1 && argv[0] == "conform" {
        return crate::conform::run_cli(&argv[1..], host, library_paths);
    }
    if argv.first().map(|a| a == "pcal").unwrap_or(false) {
        // `everystate pcal [options] File`: the PlusCal translator
        return crate::pcal::trans::run(&argv[1..], host);
    }
    let mut spec: Option<String> = None;
    let mut config: Option<String> = None;
    let (mut deadlock, mut tool, mut json) = (true, false, false);
    let mut dump: Option<Dump> = None;
    let mut workers: usize = 1;
    let mut coverage = false;
    let mut continuation = false;
    // EVERYSTATE_LNCHECK_FIRST: the number of expanded states at the first periodic liveness check (test hook)
    let mut lncheck = match std::env::var("EVERYSTATE_LNCHECK_FIRST").ok().and_then(|v| v.parse::<usize>().ok()) {
        Some(first) => LnCheck::Periodic { first },
        None => LnCheck::default(),
    };
    let mut sim = crate::simulate::SimArgs::default();
    // -store sqlite:FILE: the database the states are kept in; None = memory
    let mut store_file: Option<String> = None;
    let mut ignored: Vec<&str> = vec![];
    crate::community::FP_INDEX.store(0, std::sync::atomic::Ordering::Relaxed);
    let mut i = 0;
    while i < argv.len() {
        let a = argv[i].as_str();
        match a {
            "-workers" => {
                i += 1;
                workers = match argv.get(i).map(|s| s.as_str()) {
                    Some("auto") => cores(),
                    Some(n) => match n.parse::<usize>() {
                        Ok(n) if n >= 1 => n,
                        Ok(_) => {
                            host.print("Error: Error: at least one worker required.\n");
                            return 1;
                        }
                        Err(_) => {
                            host.print(&format!("Error: Error: worker number or 'auto' required. But encountered {}\n", n));
                            return 1;
                        }
                    },
                    None => {
                        host.print("Error: Error: expect an integer or 'auto' for -workers option.\n");
                        return 1;
                    }
                };
            }
            "-config" => {
                i += 1;
                config = argv.get(i).cloned();
                if config.is_none() {
                    host.print("Error: Error: expect a file name for -config option.\n");
                    return 1;
                }
            }
            "-coverage" => {
                // TLC: the minutes between two reports during the run. The report is printed at the end only.
                i += 1;
                match argv.get(i).map(|n| n.parse::<i32>()) {
                    Some(Ok(n)) if n.wrapping_mul(60000) >= 0 => coverage = true,
                    Some(Ok(_)) => {
                        host.print("Error: Error: expect a nonnegative integer for -coverage option.\n");
                        return 1;
                    }
                    Some(Err(_)) => {
                        host.print(&format!("Error: Error: An integer for coverage report interval required. But encountered {}\n", argv[i]));
                        return 1;
                    }
                    None => {
                        host.print("Error: Error: coverage report interval required.\n");
                        return 1;
                    }
                }
            }
            "-lncheck" => {
                // TLC (TLC.java, TLCGlobals.doLiveness): the value is lower-cased; final and seqfinal check
                // the temporal properties at the end only, off not at all, and every other word is the
                // default without a complaint.
                i += 1;
                match argv.get(i).map(|s| s.to_lowercase()).as_deref() {
                    Some("final") | Some("seqfinal") => lncheck = LnCheck::Final,
                    Some("off") => lncheck = LnCheck::Off,
                    Some(_) => {}
                    None => {
                        host.print("Error: Error: expect a strategy such as final for -lncheck option.\n");
                        return 1;
                    }
                }
            }
            "-store" => {
                i += 1;
                store_file = match argv.get(i).map(|s| s.as_str()) {
                    Some(f) if f.len() > 7 && f.starts_with("sqlite:") && cfg!(feature = "sqlite") => Some(f[7..].to_string()),
                    Some(f) if f.starts_with("sqlite:") && !cfg!(feature = "sqlite") => {
                        host.print("Error: Error: this build has no SQLite state store (build it with: cargo build --release --features sqlite).\n");
                        return 1;
                    }
                    _ => {
                        host.print("Error: Error: expect sqlite:FILE for -store option.\n");
                        return 1;
                    }
                };
            }
            "-deadlock" => deadlock = false,
            "-continue" => continuation = true,
            "-cdot" | "-Dtlc2.tool.impl.Tool.cdot=true" => crate::eval::CDOT.store(true, std::sync::atomic::Ordering::Relaxed),
            "-tool" => tool = true,
            "-json" => json = true,
            "-dump" => {
                i += 1;
                // TLC: `dot` with nothing after it is the name of the file
                let (x, file) = match (argv.get(i), argv.get(i + 1)) {
                    (Some(x), Some(f)) => (x.clone(), f.clone()),
                    (Some(x), None) if !x.starts_with("projected:") => (x.clone(), String::new()),
                    _ => {
                        host.print("Error: Error: A file name for dumping states required.\n");
                        return 1;
                    }
                };
                if (x == "dot" || x.starts_with("dot,")) && !file.is_empty() {
                    i += 1;
                    dump = Some(Dump { file, dot: true, opts: x.to_lowercase(), var: None, project: None });
                } else if let Some(v) = x.strip_prefix("projected:") {
                    i += 1;
                    dump = Some(Dump { file, dot: false, opts: String::new(), var: Some(v.to_string()), project: None });
                } else {
                    dump = Some(Dump { file: x, dot: false, opts: String::new(), var: None, project: None });
                }
            }
            "-dumpTrace" | "-loadTrace" => {
                ignored.push(a);
                i += 2;
            }
            "-simulate" | "-generate" | "-depth" | "-seed" | "-aril" => {
                if let Err(e) = sim.parse(argv, &mut i) {
                    host.print(&format!("{}\n", e));
                    return 1;
                }
            }
            "-h" | "-help" | "--help" => {
                host.print(USAGE);
                host.print(crate::pcal::USAGE);
                return 0;
            }
            "-version" | "--version" => {
                host.print(&format!("everystate {}\n", VERSION));
                return 0;
            }
            // TLC options that change what is checked or reported, and are not implemented
            "-difftrace" | "-view" => ignored.push(a),
            "-dfid" | "-recover" | "-inv" | "-invlevel" | "-postCondition" => {
                ignored.push(a);
                i += 1;
            }
            // the polynomial of TLC's fingerprints: only GraphViz!DotDiGraph shows them
            "-fp" => {
                i += 1;
                if let Some(n) = argv.get(i).and_then(|s| s.parse::<usize>().ok()).filter(|n| *n <= 130) {
                    crate::community::FP_INDEX.store(n, std::sync::atomic::Ordering::Relaxed);
                }
            }
            // TLC's bound on a set it builds. The value is checked as TLC checks it; the bounds here are fixed.
            "-maxSetSize" => {
                i += 1;
                match argv.get(i).map(|n| n.parse::<i32>()) {
                    Some(Ok(n)) if n > 0 => ignored.push(a),
                    Some(Ok(_)) => {
                        host.print(&format!("Error: Error: Value in interval [0, 2147483647] for maxSetSize required. But encountered {}\n", argv[i]));
                        return 1;
                    }
                    Some(Err(_)) => {
                        host.print(&format!("Error: Error: An integer for maxSetSize required. But encountered {}\n", argv[i]));
                        return 1;
                    }
                    None => {
                        host.print("Error: Error: maxSetSize required.\n");
                        return 1;
                    }
                }
            }
            // TLC options with a value and without an effect on the result here
            "-metadir" | "-fpmem" | "-checkpoint" | "-fpbits" | "-userFile" | "-suppressMessages" | "-messagesAsErrors" | "-teSpecOutDir" => i += 1,
            // TLC options without an effect on the result here, and Java's own options from the stand-in
            "-cleanup" | "-nowarning" | "-terse" | "-gzip" | "-debug" | "-noGenerateSpecTE" | "-noGenerateSpecTEBin" => {}
            _ if a.eq_ignore_ascii_case("-noTE") || a.eq_ignore_ascii_case("-noTEBin") => {}
            "-debugger" => {
                if argv.get(i + 1).is_some_and(|x| x.starts_with("nosuspend") || x.starts_with("port")) {
                    i += 1;
                }
            }
            _ if a.starts_with("-Xmx") => {
                let Some(l) = Limit::parse(a) else { return invalid_heap_size(a) };
                limit = Some(l);
            }
            _ if a.starts_with("-D") || a.starts_with("-X") => {}
            _ if a.starts_with('-') => {
                host.print(&format!("Error: Error: unrecognized option: {}\n", a));
                host.print(USAGE);
                return 1;
            }
            _ => {
                if let Some(s) = &spec {
                    host.print(&format!("Error: more than one input files: {} and {}\n", s, a));
                    return 1;
                }
                spec = Some(a.to_string());
            }
        }
        i += 1;
    }
    let spec = match spec {
        Some(s) => s,
        None => {
            host.print(&format!("Error: Missing input TLA+ module.\n{}", USAGE));
            return 1;
        }
    };
    // (the JVM's own minimum, which catches a forgotten unit: -Xmx4096)
    if limit.as_ref().is_some_and(|l| l.bytes < 2 << 20) {
        host.print("Error occurred during initialization of VM\nToo small maximum heap\n");
        return 1;
    }
    if limit.take_if(|_| memlimit::used().is_none()).is_some() {
        ignored.push("-Xmx");
    }
    let mut warnings: Vec<String> = vec![];
    for o in &ignored {
        let what = match *o {
            "-difftrace" => "traces print every variable in every state",
            "-dumpTrace" | "-loadTrace" => "no trace file is written or read",
            "-recover" => "the check starts from the initial states",
            "-dfid" => "the search is breadth-first",
            "-maxSetSize" => "the largest set that is built is not changed",
            "-Xmx" => "this system does not say how much memory a process holds, so there is no limit",
            _ => "it has no effect",
        };
        warnings.push(format!("the option {} is not supported by everystate: {}.", o, what));
        if !json {
            host.print(&format!("Warning: {}\n", warnings[warnings.len() - 1]));
        }
    }
    let spec_path = if spec.ends_with(".tla") { spec.clone() } else { format!("{}.tla", spec) };
    let cwd = host.cwd();
    let dir = dirname(&path_resolve(&cwd, &spec_path));
    let root_name = basename(&spec_path, ".tla").to_string();
    let mut cfg_path = config.clone().unwrap_or_else(|| format!("{}.cfg", root_name));
    if !cfg_path.ends_with(".cfg") && !host.exists(&cfg_path) && !host.exists(&path_join(&dir, &cfg_path)) {
        cfg_path.push_str(".cfg");
    }
    if !host.exists(&cfg_path) || config.is_none() {
        let in_dir = path_join(&dir, &cfg_path);
        if host.exists(&in_dir) {
            cfg_path = in_dir;
        }
    }
    let rep = Reporter::new(tool, host.clone(), warnings);
    let t0 = host.now_ms();
    let parsed: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(vec![]));
    let mut libs = vec![dir.clone()];
    libs.extend(library_paths.iter().cloned());
    let resolve = file_resolver(host.clone(), libs, parsed.clone());
    // -workers N: the worker threads build their own copy of the model from what is read here
    // (simulation runs on one thread, whatever the number of workers asked for)
    let sim = sim.options(json, continuation, host.now_ms());
    // -store: a store is read and written by one thread, in state order; simulation keeps no states
    let mut notes: Vec<&str> = vec![];
    if store_file.is_some() && sim.is_some() {
        store_file = None;
        notes.push("Note: -simulate keeps no states, so the state store (-store) is not used.");
    } else if store_file.is_some() && workers > 1 {
        notes.push("Note: with a state store (-store) the search runs on one worker; -workers is not used.");
    }
    let workers = if cfg!(target_arch = "wasm32") || sim.is_some() || store_file.is_some() { 1 } else { workers };
    crate::intern::set_workers(workers);
    let sources: Rc<RefCell<Vec<(String, String)>>> = Rc::new(RefCell::new(vec![]));
    let cfg_text: RefCell<String> = RefCell::new(String::new());
    let resolve: SourceResolver = if workers > 1 {
        let sources = sources.clone();
        Box::new(move |name: &str| {
            let text = resolve(name);
            if let Some(t) = &text {
                sources.borrow_mut().push((name.to_string(), t.clone()));
            }
            text
        })
    } else {
        resolve
    };
    let finish = |code: i32| -> i32 {
        if !json {
            rep.finished(t0);
        }
        code
    };
    if !json {
        rep.msg(2262, 0, &format!("TLC2 Version 2.19 of 08 August 2024 (everystate {})", VERSION));
        match &sim {
            Some(o) => rep.msg(2188, 0, &format!("Running Random Simulation with seed {} with 1 worker on 1 cores with 0MB heap and 0MB offheap memory (everystate {}, Rust).", o.seed, VERSION)),
            None => rep.msg(
                2187,
                0,
                &format!(
                    "Running breadth-first search Model-Checking with fp {} and seed 0 with {} with 0MB heap and 0MB offheap memory (everystate {}, Rust, HashFPSet, MemStateQueue).",
                    crate::community::FP_INDEX.load(std::sync::atomic::Ordering::Relaxed),
                    if workers > 1 { format!("{} workers on {} cores", workers, cores()) } else { "1 worker on 1 cores".to_string() },
                    VERSION
                ),
            ),
        }
    }
    if !json {
        for n in &notes {
            rep.plain(n);
        }
    }
    let counts = Arc::new(Mutex::new(Counts::default()));
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(l) = limit {
        limit_memory(l, &rep, json, t0, sim.clone(), counts.clone());
    }
    let setup: R<Model> = (|| {
        // (a file that is there and cannot be read, a directory for one, is "not found" to TLC as well)
        let bytes = match host.read_file(&cfg_path) {
            Ok(b) if host.exists(&cfg_path) => b,
            _ => return err("config", format!("TLC encountered the following error when trying to read the configuration file {}:\nFile not found.", cfg_path)),
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let cfg = parse_config(&text)?;
        *cfg_text.borrow_mut() = text;
        if !json && tool {
            rep.msg(2220, 0, "Starting SANY...");
        }
        let m = build_model_unchecked(&root_name, resolve, &cfg, host.clone());
        if !json {
            // like SANY, say so when a PlusCal algorithm or its translation changed since it was translated
            let pcal = crate::pcal::trans::check_translations(&host, &parsed.borrow(), &root_name);
            for (i, p) in parsed.borrow().iter().enumerate() {
                rep.plain(&format!("Parsing file {}", p));
                host.print(&pcal.after_file[i]);
            }
            // (SANY gets as far as the warnings only if every module could be read and parsed)
            if !matches!(&m, Err(e) if matches!(&**e, Fail::Tla(t) if t.kind == "parse" || t.msg.starts_with("Cannot find source file"))) {
                host.print(&pcal.warnings);
            }
        }
        let m = m?;
        if !json {
            for name in &m.loader.load_order {
                rep.plain(&format!("Semantic processing of module {}", name));
            }
            if tool {
                rep.msg(2219, 0, "SANY finished.");
            }
        }
        Ok(m)
    })();
    let model = match setup {
        Ok(m) => m,
        Err(e) => {
            memlimit::lift();
            if json {
                let (o, code) = setup_error_json(&e);
                rep.json(&o);
                return code;
            }
            return match &*e {
                Fail::Tla(t) if t.kind == "config" || t.kind == "number" => {
                    rep.msg(1000, 1, &t.msg);
                    finish(if t.kind == "config" { 151 } else { 255 })
                }
                Fail::Tla(t) if t.kind == "tautology" => {
                    rep.msg(2253, 1, &t.msg);
                    finish(77)
                }
                Fail::Tla(t) => {
                    // a semantic error as SANY prints it: under its heading, after where it is
                    match (&t.loc, &t.module) {
                        _ if t.kind != "semantic" || t.msg.starts_with("Semantic errors:") => rep.plain(&t.msg),
                        _ if t.msg.starts_with("line ") => rep.plain(&format!("Semantic errors:\n\n*** Errors: 1\n\n{}\n\n", t.msg)),
                        (Some(l), Some(m)) => rep.plain(&format!("Semantic errors:\n\n*** Errors: 1\n\n{}\n\n{}\n\n", loc_str(l, m), t.msg)),
                        _ => rep.plain(&t.msg),
                    }
                    rep.msg(3002, 1, "Parsing or semantic analysis failed.");
                    finish(150)
                }
                _ => {
                    rep.msg(1000, 1, "internal error during setup");
                    finish(255)
                }
            };
        }
    };
    // -dump projected:VAR names a variable of the model: a bad command-line argument otherwise
    if let Some(d) = dump.as_mut().filter(|d| d.var.is_some()) {
        match projected_var(&model, d.var.as_deref().unwrap_or_default()) {
            Ok(v) => d.project = Some(v),
            Err(e) => {
                memlimit::lift();
                let e = format!("-dump projected: {}.", e);
                if json {
                    let mut o = String::from("{\"status\":\"setup-error\",\"kind\":\"config\",\"message\":");
                    json_str(&e, &mut o);
                    rep.json(&(o + "}"));
                    return 1;
                }
                rep.msg(1000, 1, &e);
                return finish(1);
            }
        }
    }
    if !json {
        rep.msg(2185, 0, &format!("Starting... ({})", rep.now()));
    }
    if let Some(t) = &model.refused {
        memlimit::lift();
        let (code, exit) = if t.kind == "real" { (2244, 151) } else { (2265, 255) };
        if json {
            rep.json(&setup_error_json(&Fail::Tla(t.clone())).0);
            return exit;
        }
        rep.msg(code, 1, &t.msg);
        return finish(exit);
    }
    if let Some(o) = &sim {
        let code = crate::simulate::run_cli(&rep, &model, o, deadlock, json, t0);
        return if json { code } else { finish(code) };
    }
    let mut events = CliEvents { rep: &rep, json, first: true, t0, violation: None, last_progress: t0, counts };
    let par = par_config(workers, &root_name, cfg_text.take(), sources.take());
    let store = match store_file.as_deref().map(open_store) {
        None => None,
        Some(Ok(s)) => Some(s),
        Some(Err(e)) => {
            memlimit::lift();
            let e = Fail::Tla(TlaError { msg: format!("The state store cannot be opened: {}", e), loc: None, module: None, kind: "config", in_fcn: false });
            if json {
                rep.json(&setup_error_json(&e).0);
                return 151;
            }
            if let Fail::Tla(t) = &e {
                rep.msg(1000, 1, &t.msg);
            }
            return finish(151);
        }
    };
    let (res, checker) = model_check(&model, CheckOptions { check_deadlock: deadlock && model.check_deadlock, record_graph: dump.is_some(), lncheck, par, store, coverage, continuation, watch }, &mut events);
    if let Some(d) = &dump {
        if let Err(e) = write_dump(&model, &checker, d, &host) {
            rep.msg(1000, 1, &format!("Failed to write the state dump: {}", e));
        }
    }
    memlimit::lift();
    if json {
        // (a postcondition after a violation is evaluated for what it does; the result is the violation)
        crate::liveness::postconditions_after(&model, &res);
        let res = or_violation(res, events.violation);
        let mut o = result_json(&model, &res, false);
        if let Some(lines) = checker.coverage().filter(|_| res.print_summary) {
            o.insert_str(o.len() - 1, &coverage_json(&lines));
        }
        rep.json(&o);
        return exit_of(&res);
    }
    *rep.coverage.borrow_mut() = checker.coverage();
    events.computing_init();
    report(&rep, &model, &res, t0);
    if res.exit == Some(1) {
        return 1; // liveness.rs, `not_recovered`: TLC ends with the exception, without its last line
    }
    finish(exit_of(&res))
}

/// ALIAS: the text TLC prints for a trace state when the configuration names an alias
/// (Tool.evalAlias and RecordValue.PrintTLCState).  `Ok(None)`: print the plain state.
/// `Err`: formatting threw, with the Java exception class and message. `value`: what the alias
/// evaluated to in the state `cur` (`liveness::eval_alias`).
fn alias_text(model: &Model, cur: &StateRef, value: Option<R<crate::value::Value>>) -> Result<Option<String>, (String, String)> {
    let (p, value) = match (&model.alias, value) {
        (Some(p), Some(v)) => (p, v),
        _ => return Ok(None),
    };
    let mut fields: Vec<(String, crate::value::Value)> = vec![];
    match value {
        Ok(crate::value::Value::Record(r)) => {
            // TLC prints the fields in the order of the record constructor, not sorted
            let mut order: Vec<StrId> = vec![];
            if let Some(Sym::Def(d)) = model.root.syms.get(name(&p.name)) {
                if let Some(b) = d.body.get() {
                    if let crate::ast::E::Rec(fs, _) = &b.e {
                        order = fs.iter().map(|f| f.0).collect();
                    }
                }
            }
            for id in order.iter().chain(r.names.iter()) {
                let k = str_of(*id).to_string();
                if fields.iter().any(|f| f.0 == k) {
                    continue;
                }
                if let Some(v) = r.get(*id) {
                    fields.push((k, v.clone()));
                }
            }
        }
        Ok(_) => return Ok(None),
        Err(e) => match *e {
            crate::intern::Fail::Tla(t) => {
                for (i, v) in model.vars.iter().enumerate() {
                    fields.push((v.name.to_string(), cur.get(i)));
                }
                fields.push(("_ALIASEvalError".into(), crate::value::Value::Str(str_id(&t.msg))));
            }
            _ => return Ok(None),
        },
    }
    let fi = fields.iter().position(|f| f.0 == "_format");
    let format = match fi {
        Some(i) => match &fields[i].1 {
            crate::value::Value::Str(s) => str_of(*s).to_string(),
            _ => return Err(("java.lang.ClassCastException".into(), "the _format field of an ALIAS must be a string".into())),
        },
        None => (if fields.len() == 1 { "%s = %s\n" } else { "/\\ %s = %s\n" }).to_string(),
    };
    if let Some((class, msg)) = crate::community::java_format_refused(&format) {
        return Err((class.into(), msg));
    }
    let mut out = String::new();
    for (i, (k, v)) in fields.iter().enumerate() {
        if Some(i) == fi {
            continue;
        }
        match crate::community::java_format(&format, &[k.clone(), ppr(&fmt(v))]) {
            Ok(t) => out += &t,
            Err(_) => {
                // a conversion other than %s applied to a string argument
                let c: Vec<char> = format.chars().collect();
                let mut j = 0;
                while j < c.len() {
                    if c[j] == '%' {
                        j += 1;
                        while j < c.len() && !c[j].is_ascii_alphabetic() && c[j] != '%' {
                            j += 1;
                        }
                        if j < c.len() && !"sSn%".contains(c[j]) {
                            return Err(("java.util.IllegalFormatConversionException".into(), format!("{} != java.lang.String", c[j])));
                        }
                    }
                    j += 1;
                }
                return Err(("java.util.MissingFormatArgumentException".into(), format!("Format specifier in '{}'", format)));
            }
        }
    }
    Ok(Some(out))
}

fn print_trace(rep: &Reporter, model: &Model, res: &CheckResult) {
    if let Some(tr) = &res.trace {
        let init_label = rep.init_label.borrow();
        // (what `Trace` is made of in an ALIAS)
        let recs = if model.alias.is_some() { crate::liveness::trace_records(model, res) } else { Default::default() };
        for (i, t) in tr.iter().enumerate() {
            let label = match (&*init_label, i) {
                (Some(l), 0) => l.clone(),
                _ => action_label(if i == 0 { None } else { t.action.map(|a| &model.actions[a]) }),
            };
            let alias = alias_text(model, &t.state, crate::liveness::eval_alias(model, res, &recs, i));
            let text = match alias {
                Ok(Some(x)) => x,
                Ok(None) => state_text(model, &t.state),
                Err((class, m)) => {
                    rep.msg(
                        1000,
                        1,
                        &format!("TLC threw an unexpected exception.\nThis was probably caused by an error in the spec or model.\nSee the User Output or TLC Console for clues to what happened.\nThe exception was a {}\n: {}", class, m),
                    );
                    return;
                }
            };
            rep.msg(2217, 4, &format!("{}: {}\n{}", i + 1, label, text));
        }
    }
}

/// The POSTCONDITIONs after the violation `res`, which has been reported: TLC evaluates them then, with
/// the behaviour as `CounterExample`, and reports the first that does not hold. The exit status stays
/// that of the violation.
pub(crate) fn post_violation(rep: &Reporter, model: &Model, res: &CheckResult) {
    if let Some((code, m)) = crate::liveness::postconditions_after(model, res) {
        rep.msg(code, 1, &m);
    }
}

fn exp1(p: f64) -> String {
    // Number.prototype.toExponential(1), with Java's exponent format
    if p == 0.0 {
        return "0.0".into();
    }
    let s = format!("{:.1e}", p);
    s.replace('e', "E")
}

pub(crate) fn report(rep: &Reporter, model: &Model, res: &CheckResult, t0: f64) {
    let _whole = memlimit::hold();
    let progress_line = || {
        let mins = ((rep.host.now_ms() - t0) / 60000.0).max(1e-6);
        rep.msg(
            2200,
            0,
            &format!(
                "Progress({}) at {}: {} states generated ({} s/min), {} distinct states found ({} ds/min), {} states left on queue.",
                res.depth,
                rep.now(),
                commas(res.generated as f64),
                commas(res.generated as f64 / mins),
                commas(res.distinct as f64),
                commas(res.distinct as f64 / mins),
                commas(res.queue as f64)
            ),
        );
    };
    let summary = || {
        rep.coverage(t0);
        if rep.tool {
            progress_line();
        }
        rep.msg(2199, 0, &format!("{} states generated, {} distinct states found, {} states left on queue.", res.generated, res.distinct, res.queue));
        rep.msg(2194, 0, &format!("The depth of the complete state graph search is {}.", res.depth));
        if let Some(o) = &res.outdegree {
            if res.status == "ok" || (rep.tool && !res.finite) {
                rep.msg(
                    2268,
                    0,
                    &format!("The average outdegree of the complete state graph is {} (minimum is {}, the maximum {} and the 95th percentile is {}).", o.avg, o.min, o.max, o.p95),
                );
            }
        }
    };
    let first_state = || {
        let Some(t) = &res.trace else { return String::new() };
        // (TLC applies the ALIAS also when the run ends with the state: CONFORMANCE.md)
        let alias = res.continued.then(|| crate::liveness::eval_alias(model, res, &crate::liveness::trace_records(model, res), 0)).flatten();
        alias_text(model, &t[0].state, alias).ok().flatten().unwrap_or_else(|| state_text(model, &t[0].state))
    };
    let name = res.name.as_deref().unwrap_or("undefined");
    // (simulation evaluates the postconditions after its statistics: simulate.rs)
    let post = |r: &CheckResult| {
        if rep.init_label.borrow().is_none() && !r.continued {
            post_violation(rep, model, r);
        }
    };
    match res.status {
        "ok" => {
            let p = res.distinct as f64 * ((res.generated as f64 - res.distinct as f64) / 18446744073709551616.0);
            rep.msg(
                2193,
                0,
                &format!(
                    "Model checking completed. No error has been found.\n  Estimates of the probability that TLC did not check all reachable states\n  because two distinct states had the same fingerprint:\n  calculated (optimistic):  val = {}",
                    exp1(p)
                ),
            );
            summary();
            return;
        }
        "assumption" => {
            rep.msg(2104, 1, res.message.as_deref().unwrap_or(""));
            return;
        }
        "invariant-init" => {
            rep.msg(2107, 1, &format!("Invariant {} is violated by the initial state:\n{}", name, first_state()));
            post(res);
            return;
        }
        "implied-init" => {
            rep.msg(2108, 1, &format!("Property {} is violated by the initial state:\n{}", name, first_state()));
            post(res);
            return;
        }
        "invariant" => rep.msg(2110, 1, &format!("Invariant {} is violated.", name)),
        "action-property" => rep.msg(2112, 1, &format!("Action property {} is violated.", name)),
        "deadlock" => rep.msg(2114, 1, "Deadlock reached."),
        "liveness" => {
            rep.msg(2116, 1, &temporal_violated(&res.violated));
            rep.msg(2264, 1, "The following behavior constitutes a counter-example:\n");
            print_trace(rep, model, res);
            if let (Some(m), Some(code)) = (&res.message, res.code) {
                // under a VIEW: TLC did not find the step back to the cycle (liveness.rs, `not_recovered`)
                rep.msg(code, 1, &rep.inner_message(m));
                return;
            }
            if res.finite {
                // found during the search: the behaviour ends in its last state (TLC prints no stuttering line)
                post(res);
                summary();
                return;
            }
            let n = res.trace.as_ref().map_or(0, |t| t.len());
            let la = action_label(res.loop_action.map(|a| &model.actions[a]));
            match res.loop_to {
                Some(l) if l >= 0 => {
                    if rep.tool {
                        rep.msg(2122, 4, &format!("{}: Back to state: {}\n", l + 1, la));
                    } else {
                        rep.host.print(&format!("Back to state {}: {}\n\n", l + 1, la));
                    }
                }
                _ => rep.msg(2218, 4, &format!("{}: Stuttering", n + 1)),
            }
            if rep.init_label.borrow().is_some() {
                return; // simulation prints its own statistics
            }
            post(res);
            rep.msg(2267, 0, &format!("Finished checking temporal properties in 00s at {}", rep.now()));
            rep.coverage(t0);
            if rep.tool {
                progress_line();
            }
            rep.msg(2199, 0, &format!("{} states generated, {} distinct states found, {} states left on queue.", res.generated, res.distinct, res.queue));
            return;
        }
        "incomplete" => rep.msg(2109, 1, &format!("{}\n", res.message.as_deref().unwrap_or(""))),
        _ => {
            let m = res.message.as_deref().unwrap_or("unknown error");
            if let (Some(cs), true) = (&res.call_stack, res.stack_first) {
                // (CallStackTool.toString ends with an empty line of its own here)
                rep.msg(2103, 1, &format!("The error occurred when TLC was evaluating the nested\nexpressions at the following positions:\n{}\n", cs));
            }
            if let Some(code) = res.code {
                rep.msg(code, 1, &rep.inner_message(m));
            } else {
                if let Some(tr) = &res.trace {
                    if tr.len() == 1 && tr[0].id == -1 && tr[0].action.is_none() {
                        rep.msg(2102, 1, &format!("{}\nWhile working on the initial state:\n{}", m, state_text(model, &tr[0].state)));
                        unfingerprinted(rep, res);
                        if res.print_summary {
                            summary();
                        }
                        return;
                    }
                }
                rep.msg(
                    1000,
                    1,
                    &format!(
                        "TLC threw an unexpected exception.\nThis was probably caused by an error in the spec or model.\nSee the User Output or TLC Console for clues to what happened.\nThe exception was a {}\n: {}",
                        res.exception.unwrap_or("java.lang.RuntimeException"),
                        m
                    ),
                );
            }
        }
    }
    if res.trace.as_ref().map_or(false, |t| !t.is_empty()) {
        rep.msg(2121, 1, "The behavior up to this point is:");
        print_trace(rep, model, res);
        post(res);
    }
    if let Some(a) = &res.also {
        rep.msg(2116, 1, &temporal_violated(&a.violated));
        rep.msg(2264, 1, "The following behavior constitutes a counter-example:\n");
        print_trace(rep, model, a);
        post(a);
    }
    if let (Some(cs), false) = (&res.call_stack, res.stack_first) {
        rep.msg(2103, 1, &format!("The error occurred when TLC was evaluating the nested\nexpressions at the following positions:\n{}", cs));
    }
    unfingerprinted(rep, res);
    if res.print_summary {
        summary();
    }
}

/// TLC's report of an error in a function value from its second pass (TLC_FINGERPRINT_EXCEPTION).
/// Its call stack is not followed here, so the stack trace is empty.
fn unfingerprinted(rep: &Reporter, res: &CheckResult) {
    if let Some(reason) = &res.unfingerprinted {
        rep.msg(2147, 1, &format!("TLC was unable to fingerprint.\n\nFingerprint Stack Trace:\n\nReason:\n{}", reason));
    }
}

fn write_dump(model: &Model, checker: &Checker, dump: &Dump, host: &HostRef) -> Result<(), String> {
    let write = |ext: &str, content: crate::host::Content| {
        let file = if dump.file.ends_with(ext) { dump.file.clone() } else { format!("{}{}", dump.file, ext) };
        host.make_parent(&file);
        host.stream_file(&file, content)
    };
    // (one state at a time: with a state store they are not in memory)
    let n = checker.states.len();
    if let Some(v) = dump.project {
        let graph = projected_graph(model, checker, v);
        return write(".json", &|out| out.write_all(graph.as_bytes()));
    }
    if !dump.dot {
        return write(".dump", &|out| (0..n).try_for_each(|i| writeln!(out, "State {}:\n{}", i + 1, state_text(model, &checker.state_at(i)))));
    }
    let mut ids = Vec::with_capacity(n);
    for i in 0..n {
        ids.push(crate::tshash::fingerprint(checker, &checker.state_at(i)).map_err(|_| "cannot fingerprint a state".to_string())?);
    }
    write(".dot", &|out| write_dot(model, checker, &ids, dump.opts.contains("actionlabels"), out))
}

/// `-dump dot`. `ids`: the node of each state; `labels`: an edge is labelled with its action.
fn write_dot(model: &Model, checker: &Checker, ids: &[i64], labels: bool, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    let esc = |s: &str| -> String { s.replace('\\', "\\\\").replace('"', "\\\"").trim().replace('\n', "\\n") };
    let state = |i: usize| esc(&state_text(model, &checker.state_at(i)));
    writeln!(out, "strict digraph DiskGraph {{\nnodesep=0.35;\nsubgraph cluster_graph {{\ncolor=\"white\";")?;
    let mut written = vec![false; ids.len()];
    for &i in &checker.inits {
        let i = i as usize;
        writeln!(out, "{} [label=\"{}\",style = filled]", ids[i], state(i))?;
        written[i] = true;
    }
    for s in 0..ids.len() {
        let (su, sa) = (checker.steps.to(s), checker.steps.act(s));
        for j in 0..su.len() {
            let t = su[j] as usize;
            let a = &model.actions[sa[j] as usize];
            writeln!(out, "{} -> {} [label=\"{}\",color=\"black\",fontcolor=\"black\"];", ids[s], ids[t], if labels { esc(&format!("{}{}", a.name, edge_args(a))) } else { String::new() })?;
            if !written[t] {
                written[t] = true;
                writeln!(out, "{} [label=\"{}\"];", ids[t], state(t))?;
            }
        }
    }
    // a rank per level, of the initial states and the states with a step (states are numbered level by level)
    let mut ranked = (0..ids.len()).map(|i| (checker.level_of(i), i)).filter(|&(level, i)| level == 1 || !checker.steps.to(i).is_empty()).peekable();
    while let Some(&(level, _)) = ranked.peek() {
        write!(out, "{{rank = same; ")?;
        while let Some((_, i)) = ranked.next_if(|r| r.0 == level) {
            write!(out, "{};", ids[i])?;
        }
        writeln!(out, "}}")?;
    }
    writeln!(out, "}}\n}}")
}

/// The variable `name` of `-dump projected:VAR` (and of the `graph` option of the JavaScript API), or why
/// there is none.
pub fn projected_var(model: &Model, name: &str) -> Result<usize, String> {
    match model.vars.iter().position(|v| v.name.to_string() == name) {
        Some(i) => Ok(i),
        None if model.vars.is_empty() => Err(format!("the specification has no variable {} (it has no variables)", name)),
        None => Err(format!("the specification has no variable {} (its variables are {})", name, model.vars.iter().map(|v| v.name.to_string()).collect::<Vec<_>>().join(", "))),
    }
}

/// The distinct values of a projection, each once: by word, then by equality.
#[derive(Default)]
struct Distinct {
    by_word: HashMap<u64, Vec<u32>>,
    vals: Vec<crate::value::Value>,
}
impl Distinct {
    fn id(&mut self, v: &crate::value::Value) -> u32 {
        let w = crate::value::value_word(v).unwrap_or(0);
        let ids = self.by_word.entry(w).or_default();
        for &i in ids.iter() {
            if crate::value::val_eq(&self.vals[i as usize], v).unwrap_or(false) {
                return i;
            }
        }
        let i = self.vals.len() as u32;
        self.vals.push(v.clone());
        ids.push(i);
        i
    }
}

/// The recorded state graph merged on the values of variable `var`, as the JSON object
/// `{"variable", "initial", "edges": [{"from", "to", "actions"}]}`: a step that changes the variable is
/// an edge from its value before to its value after, named by the actions (without arguments) that take
/// it. When every state holds a tuple of one length, each slot is merged on its own, into one graph.
/// Nodes are the states the search kept, as in `-dump dot` (under VIEW or SYMMETRY a step leads to the
/// kept state of its class). Everything is sorted by the printed text, so the number of workers does not
/// show. Each distinct value is printed once; the states are visited once each.
pub fn projected_graph(model: &Model, checker: &Checker, var: usize) -> String {
    use crate::value::Value;
    let n = checker.states.len();
    let mut whole = Distinct::default();
    let mut node: Vec<u32> = Vec::with_capacity(n);
    // Some(len) while every state holds a tuple of that length
    let mut slots: Option<usize> = None;
    for i in 0..n {
        let v = checker.state_at(i).get(var);
        let len = match &v {
            Value::Tuple(t) if !t.e.is_empty() => Some(t.e.len()),
            _ => None,
        };
        slots = if i == 0 { len } else if slots == len { slots } else { None };
        node.push(whole.id(&v));
    }
    // per distinct value: the ids of its slots, or itself
    let (texts, parts): (Vec<String>, Vec<u32>) = match slots {
        Some(len) => {
            let mut d = Distinct::default();
            let mut parts = Vec::with_capacity(whole.vals.len() * len);
            for v in &whole.vals {
                if let Value::Tuple(t) = v {
                    parts.extend(t.e.iter().map(|e| d.id(e)));
                }
            }
            (d.vals.iter().map(|v| ppr(&fmt(v))).collect(), parts)
        }
        None => (whole.vals.iter().map(|v| ppr(&fmt(v))).collect(), (0..whole.vals.len() as u32).collect()),
    };
    let width = slots.unwrap_or(1);
    let of = |w: u32| &parts[w as usize * width..(w as usize + 1) * width];
    let mut names: Vec<&str> = vec![];
    let act: Vec<u32> = model
        .actions
        .iter()
        .map(|a| match names.iter().position(|x| *x == &*a.name) {
            Some(k) => k as u32,
            None => {
                names.push(&a.name);
                names.len() as u32 - 1
            }
        })
        .collect();
    let mut steps: std::collections::HashSet<(u32, u32, u32)> = Default::default();
    for (s, &w) in node.iter().enumerate() {
        let (to, by) = (checker.steps.to(s), checker.steps.act(s));
        for j in 0..to.len() {
            let u = node[to[j] as usize];
            if u != w {
                for (a, b) in of(w).iter().zip(of(u)) {
                    if a != b {
                        steps.insert((*a, *b, act[by[j] as usize]));
                    }
                }
            }
        }
    }
    let initial: std::collections::BTreeSet<&str> = checker.inits.iter().flat_map(|&i| of(node[i as usize])).map(|&k| texts[k as usize].as_str()).collect();
    let mut edges: std::collections::BTreeMap<(&str, &str), std::collections::BTreeSet<&str>> = Default::default();
    for (a, b, k) in steps {
        edges.entry((&texts[a as usize], &texts[b as usize])).or_default().insert(names[k as usize]);
    }
    let mut o = String::from("{\n  \"variable\": ");
    json_str(&model.vars[var].name.to_string(), &mut o);
    o.push_str(",\n  \"initial\": [");
    for (k, t) in initial.iter().enumerate() {
        if k > 0 {
            o.push_str(", ");
        }
        json_str(t, &mut o);
    }
    o.push_str("],\n  \"edges\": [");
    for (k, ((a, b), acts)) in edges.iter().enumerate() {
        o.push_str(if k > 0 { ",\n    " } else { "\n    " });
        o.push_str("{\"from\": ");
        json_str(a, &mut o);
        o.push_str(", \"to\": ");
        json_str(b, &mut o);
        o.push_str(", \"actions\": [");
        for (m, x) in acts.iter().enumerate() {
            if m > 0 {
                o.push_str(", ");
            }
            json_str(x, &mut o);
        }
        o.push_str("]}");
    }
    o.push_str(if edges.is_empty() { "]\n}\n" } else { "\n  ]\n}\n" });
    o
}

/// Emulates `java ... tla2sany.xml.XMLExporter [-o] [-I dir] SPEC`: a minimal XML description of the
/// root module (variables, definitions and their levels), enough for tools that only need the symbol table.
pub fn run_xml_exporter(argv: &[String], host: HostRef, library_paths: &[String], quiet: bool) -> i32 {
    let mut specs: Vec<String> = vec![];
    let mut libs: Vec<String> = vec![];
    let mut i = 0;
    while i < argv.len() {
        if argv[i] == "-I" {
            i += 1;
            if let Some(d) = argv.get(i) {
                libs.push(d.clone());
            }
        } else if quiet && matches!(argv[i].as_str(), "-suppressMessages" | "-messagesAsErrors") {
            i += 1;
        } else if !argv[i].starts_with('-') {
            specs.push(argv[i].clone());
        }
        i += 1;
    }
    if specs.is_empty() {
        host.print(if quiet { "At least 1 filename is required.\nTry 'SANY -help' for more information.\n" } else { "Usage: XMLExporter [-o] [-I dir] SPEC\n" });
        return 1;
    }
    // SANY (`quiet`: no XML) checks every file it is given, in order, and stops at the first with an error
    let first = if quiet { 0 } else { specs.len() - 1 };
    for spec in &specs[first..] {
        let code = xml_export(spec, &host, &libs, library_paths, quiet);
        if code != 0 {
            return code;
        }
    }
    0
}

/// Which parameters of a definition are Leibniz, as SANY tells: all but those that occur in an argument
/// of prime, ENABLED, UNCHANGED, \cdot, `[A]_v`, `<<A>>_v` or a temporal operator, or in an argument of
/// another operator that is not Leibniz in it. `seen`: the definitions worked out, None while one is.
fn leibniz_params(d: &'static Def, seen: &mut HashMap<usize, Option<Vec<bool>>>) -> Vec<bool> {
    fn walk(n: N, under: bool, d: &'static Def, out: &mut Vec<bool>, seen: &mut HashMap<usize, Option<Vec<bool>>>) {
        match &n.e {
            E::Op(K::Prime | K::Enabled | K::Unchanged | K::Cdot | K::BoxAct | K::AngleAct | K::Always | K::Eventually | K::LeadsTo | K::Guarantee | K::Wf | K::Sf, a) => {
                for x in a {
                    walk(x, true, d, out, seen);
                }
            }
            E::TQuant { body, .. } => walk(body, true, d, out, seen),
            E::App { name, args, r, .. } => {
                let of = match r.get() {
                    Res::Local => {
                        if let (true, Some(i)) = (under, d.params.iter().position(|p| p.name == *name)) {
                            out[i] = false;
                        }
                        None
                    }
                    Res::Def(c) if c.builtin.get().is_none() && c.inst.is_none() && c.params.len() == args.len() => Some(leibniz_params(c, seen)),
                    _ => None,
                };
                for (i, a) in args.iter().enumerate() {
                    walk(a, under || of.as_ref().is_some_and(|l| !l[i]), d, out, seen);
                }
            }
            _ => for_children(n, &mut |c| walk(c, under, d, out, seen)),
        }
    }
    let me = d as *const Def as usize;
    match seen.get(&me) {
        Some(Some(l)) => return l.clone(),
        // (a recursive operator, met inside itself)
        Some(None) => return vec![true; d.params.len()],
        None => {}
    }
    seen.insert(me, None);
    let mut out = vec![true; d.params.len()];
    if let Some(b) = d.body.get() {
        walk(b, false, d, &mut out, seen);
    }
    seen.insert(me, Some(out.clone()));
    out
}

fn xml_export(spec: &str, host: &HostRef, libs: &[String], library_paths: &[String], quiet: bool) -> i32 {
    let spec_path = if spec.ends_with(".tla") { spec.to_string() } else { format!("{}.tla", spec) };
    let dir = dirname(&path_resolve(&host.cwd(), &spec_path));
    let root_name = basename(&spec_path, ".tla").to_string();
    let mut dirs = vec![dir];
    dirs.extend(libs.iter().cloned());
    dirs.extend(library_paths.iter().cloned());
    let resolve = file_resolver(host.clone(), dirs, Rc::new(RefCell::new(vec![])));
    let mut loader = Loader::new(resolve, build_stdlib());
    loader.globals = global_defs();
    match loader.load(name(&root_name), None) {
        Ok(root) => {
            let esc = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
            let mut uid = 1;
            let mut entries = String::new();
            let mut refs = String::new();
            for v in &root.vars {
                uid += 1;
                refs += &format!("<OpDeclNodeRef><UID>{}</UID></OpDeclNodeRef>", uid);
                entries += &format!("<entry><UID>{}</UID><OpDeclNode><level>1</level><uniquename>{}</uniquename><arity>0</arity><kind>3</kind></OpDeclNode></entry>", uid, esc(&v.name.to_string()));
            }
            for c in &root.consts {
                uid += 1;
                refs += &format!("<OpDeclNodeRef><UID>{}</UID></OpDeclNodeRef>", uid);
                entries += &format!("<entry><UID>{}</UID><OpDeclNode><level>0</level><uniquename>{}</uniquename><arity>{}</arity><kind>2</kind></OpDeclNode></entry>", uid, esc(&c.name.to_string()), c.arity);
            }
            for (nm, sym) in &root.syms.items {
                if let Sym::Def(d) = sym {
                    if d.builtin.get().is_some() {
                        continue;
                    }
                    // the parameters: an entry each, and the list of them in the operator's own entry
                    let leibniz = leibniz_params(d, &mut HashMap::new());
                    let mut params = String::new();
                    for (p, l) in d.params.iter().zip(&leibniz) {
                        uid += 1;
                        entries += &format!("<entry><UID>{}</UID><FormalParamNode><level>0</level><uniquename>{}</uniquename><arity>{}</arity></FormalParamNode></entry>", uid, esc(&p.name.to_string()), p.arity);
                        params += &format!("<leibnizparam><FormalParamNodeRef><UID>{}</UID></FormalParamNodeRef>{}</leibnizparam>", uid, if *l { "<leibniz/>" } else { "" });
                    }
                    let params = if params.is_empty() { "<params/>".to_string() } else { format!("<params>{}</params>", params) };
                    uid += 1;
                    refs += &format!("<UserDefinedOpKindRef><UID>{}</UID></UserDefinedOpKindRef>", uid);
                    entries += &format!(
                        "<entry><UID>{}</UID><UserDefinedOpKind><level>{}</level><uniquename>{}</uniquename><arity>{}</arity>{}</UserDefinedOpKind></entry>",
                        uid,
                        def_level(d),
                        esc(&nm.to_string()),
                        d.params.len(),
                        params
                    );
                }
            }
            if quiet {
                return 0;
            }
            host.print(&format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<modules><RootModule>{}</RootModule><context><entry><UID>1</UID><ModuleNode><uniquename>{}</uniquename>{}</ModuleNode></entry>{}</context></modules>\n",
                esc(&root_name),
                esc(&root_name),
                refs,
                entries
            ));
            0
        }
        Err(e) => {
            let msg = match &*e {
                Fail::Tla(t) => t.msg.clone(),
                _ => "error".to_string(),
            };
            host.print(&format!("{}\n*** Errors: 1\n", msg));
            1
        }
    }
}

/// Emulates the `java` command line of the TLA+ tools, so that scripts which shell out to
/// `java -cp tla2tools.jar tlc2.TLC ...` or `java -jar tla2tools.jar ...` can run on everystate unchanged.
pub fn run_java_shim(argv: &[String], host: HostRef) -> i32 {
    TLC_2_19_NAMES.store(true, std::sync::atomic::Ordering::Relaxed);
    let mut libs: Vec<String> = vec![];
    let mut limit = None;
    let mut i = 0;
    while i < argv.len() {
        let a = &argv[i];
        if let Some(l) = a.strip_prefix("-DTLA-Library=") {
            libs.extend(l.split([':', ';']).filter(|x| !x.is_empty()).map(|x| x.to_string()));
        } else if a == "-Dtlc2.tool.impl.Tool.cdot=true" {
            crate::eval::CDOT.store(true, std::sync::atomic::Ordering::Relaxed);
        } else if a.starts_with("-Xmx") {
            let Some(l) = Limit::parse(a) else { return invalid_heap_size(a) };
            limit = Some(l);
        } else if a == "-jar" {
            // (the jar is tla2tools.jar, whose main class is TLC: what follows it are TLC's arguments)
            return run_tlc(argv.get(i + 2..).unwrap_or(&[]), host, &libs, limit, None);
        } else if a == "-cp" || a == "-classpath" {
            i += 1;
        } else if a == "-version" || a == "--version" {
            // what a tool asks before it runs a jar: Java answers -version on stderr, --version on stdout
            let line = format!("openjdk version \"21\" (everystate {} standing in for java)\n", env!("CARGO_PKG_VERSION"));
            if a == "-version" {
                eprint!("{}", line);
            } else {
                host.print(&line);
            }
            return 0;
        } else if !a.starts_with('-') {
            break;
        }
        i += 1;
    }
    let main = argv.get(i).map(|s| s.as_str());
    let rest: &[String] = if i + 1 <= argv.len() { &argv[(i + 1).min(argv.len())..] } else { &[] };
    match main {
        Some("tlc2.TLC") => run_tlc(rest, host, &libs, limit, None),
        Some("tla2sany.xml.XMLExporter") => run_xml_exporter(rest, host, &libs, false),
        Some("tla2sany.SANY") => run_xml_exporter(rest, host, &libs, true),
        Some("pcal.trans") => crate::pcal::trans::run(rest, host),
        _ => {
            host.print(&format!("everystate java shim: unsupported main class {}\n", main.unwrap_or("(none)")));
            1
        }
    }
}
