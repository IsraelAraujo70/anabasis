//! The model of one entity as a TLA+ module and its `.cfg`.
//!
//! Every action is one database statement of one process instance, with the
//! local steps that follow it folded in. Inside an action, each step of the
//! path rebinds the values it changes (`LET l2 == [l1 EXCEPT ...]`), so the
//! action reads top to bottom like the code it came from.
//!
//! The promises are not TLA+ properties. A step records what it does (a
//! transition that breaks a promise, a status reached, a way out of a status)
//! in `event`, and the action constraint `Report` prints each event the first
//! time a step does it, with the states before it (`trail`). One run of the
//! checker explores everything and prints every event. See `docs/model.md`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use super::model::{
    ABSENT, Action, DELIVERED, FOUND, FieldKind, HAVOC_AT, Heard, KNOWN, Micro, Model, NExpr,
    NO_ROW, NO_SLOT, NOT_YET, NOTHING, NUpdate, OTHER_OUTCOME, Outcome, PCond, PRESENT, Proc,
    Stamp, StmtKind, TOOK, UNKNOWN, Vals, delta_field,
};
use crate::ir::{AFTER, BEFORE, CmpOp, Expr, LeaseKind, PromiseKind, Term};

/// The invariant of [`Pass::Probe`]: no step does an event.
pub const NO_EVENT: &str = "NoEvent";
/// The action constraint that prints what a step is the first to do.
pub const REPORT: &str = "Report";
/// The first value of every tuple [`REPORT`] prints.
pub const FOUND_MARK: &str = "anabasis-found";
const FOUND_REGISTER: u32 = 1;
/// The invariant that fails at the first state past the run's budget of
/// distinct states (`run::Budget`): the run stops there.
pub const BUDGET: &str = "UnderBudget";
/// The `from` of a `promise` event that only an uncommitted value outside the
/// range raised: the model stopped there and assumed the run commits it.
pub const UNCOMMITTED: &str = "uncommitted";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventKind {
    Terminal,
    Stale,
    Table,
    Reach,
    Exit,
    /// A step left the row breaking a user promise.
    Promise,
    /// A step computed a value outside the range.
    Bound,
}

impl EventKind {
    pub fn tag(self) -> &'static str {
        match self {
            EventKind::Terminal => "terminal",
            EventKind::Stale => "stale",
            EventKind::Table => "table",
            EventKind::Reach => "reach",
            EventKind::Exit => "exit",
            EventKind::Promise => "promise",
            EventKind::Bound => "bound",
        }
    }

    pub fn from_tag(tag: &str) -> Option<EventKind> {
        Some(match tag {
            "terminal" => EventKind::Terminal,
            "stale" => EventKind::Stale,
            "table" => EventKind::Table,
            "reach" => EventKind::Reach,
            "exit" => EventKind::Exit,
            "promise" => EventKind::Promise,
            "bound" => EventKind::Bound,
            _ => return None,
        })
    }
}

/// Something a step did for the first time: `at` is the write's location
/// (`-` for `reach` and `exit`), `from` and `to` the statuses (`-` when they
/// do not apply).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Event {
    pub kind: EventKind,
    pub at: String,
    pub from: String,
    pub to: String,
}

pub fn module_name(model: &Model) -> String {
    if model.refine {
        let name = model
            .promise
            .as_ref()
            .map_or(model.entity.as_str(), |p| p.name.as_str());
        return format!("Anabasis_Refine_{}_Concrete", ident(name));
    }
    module_name_of(
        &model.entity,
        model.promise.as_ref().map(|p| p.name.as_str()),
    )
}

/// Sanitizes `s` into a TLA+ identifier suffix.
pub(crate) fn ident_of(s: &str) -> String {
    ident(s)
}

pub(crate) fn refine_model_values(model: &Model) -> Vec<String> {
    model_values(model, false)
}

pub(crate) fn refine_has_symmetry(model: &Model) -> bool {
    has_symmetry(model, false)
}

pub(crate) fn refine_has_vals(model: &Model) -> bool {
    has_vals(model)
}

/// The module of the model of `entity`'s built-in promises, or of `promise`.
pub fn module_name_of(entity: &str, promise: Option<&str>) -> String {
    match promise {
        None => format!("Anabasis_{}", ident(entity)),
        Some(p) => format!("Anabasis_{}_P_{}", ident(entity), ident(p)),
    }
}

fn ident(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn set<S: AsRef<str>>(items: &[S]) -> String {
    let items: Vec<String> = items.iter().map(|s| string(s.as_ref())).collect();
    format!("{{{}}}", items.join(", "))
}

fn proc_stateless(model: &Model, proc: &Proc, observe: bool) -> bool {
    !observe && proc.is_stateless(model.lease.is_some())
}

fn single_active(model: &Model, observe: bool) -> bool {
    !observe && model.single_active()
}

fn has_symmetry(model: &Model, observe: bool) -> bool {
    model.symmetry
        && !observe
        && (model.multi()
            || (!single_active(model, observe)
                && model
                    .procs
                    .iter()
                    .any(|p| !proc_stateless(model, p, observe))))
}

pub fn cfg(model: &Model, pass: Pass) -> String {
    let mut out = String::new();
    let values = model_values(model, false);
    if !values.is_empty() {
        let assigns: Vec<String> = values.iter().map(|v| format!("{v} = {v}")).collect();
        let _ = writeln!(out, "CONSTANTS {}", assigns.join(" "));
    }
    let _ = writeln!(
        out,
        "SPECIFICATION Spec\n{}\nVIEW Fingerprint\nCHECK_DEADLOCK FALSE",
        match pass {
            Pass::Probe => format!("INVARIANT {NO_EVENT}\nINVARIANT {BUDGET}"),
            Pass::Events | Pass::Report => {
                format!("ACTION_CONSTRAINT {REPORT}\nINVARIANT {BUDGET}")
            }
        }
    );
    // With no stateful process and one row there is nothing to permute: `Sym`
    // is empty, which TLC rejects.
    if has_symmetry(model, false) {
        let _ = writeln!(out, "SYMMETRY Sym");
    }
    out
}

/// The model values a module declares: the rows of a model of several rows
/// (`s1`, `s2`, ...) and, with symmetry, each stateful process's runs (`k1_1`, ...).
fn model_values(model: &Model, observe: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if model.multi() {
        out.extend((1..=model.rows).map(|i| format!("row{i}")));
        out.extend((1..=model.rows).map(|i| format!("id{i}")));
    }
    if model.parent.is_some() {
        out.push(PAR.into());
    }
    if model.symmetry && !observe && !single_active(model, observe) {
        for proc in &model.procs {
            if !proc_stateless(model, proc, observe) {
                out.extend((1..=model.instances).map(|i| run_value(proc.pid, i)));
            }
        }
    }
    out
}

/// The model value of run `i` of process `pid`, with symmetry.
pub fn run_value(pid: usize, i: u32) -> String {
    format!("k{pid}_{i}")
}

/// The run number a model value of [`run_value`] (or a plain number) stands for.
pub fn run_number(text: &str) -> Option<usize> {
    text.rsplit_once('_').and_then(|(_, n)| n.parse().ok())
}

fn runs_name(model: &Model, proc: &Proc) -> String {
    if model.symmetry {
        format!("Runs{}", proc.pid)
    } else {
        "Runs".into()
    }
}

fn spec_vars(model: &Model, observe: bool) -> Vec<String> {
    let mut vars: Vec<String> = shared_vars(model, observe)
        .iter()
        .map(|s| s.to_string())
        .collect();
    vars.push("step".into());
    vars.extend(
        model
            .procs
            .iter()
            .filter(|p| !proc_stateless(model, p, observe))
            .map(proc_var),
    );
    vars
}

/// The variables of a state of a trace, in the order `Snap` lists them:
/// every variable but `trail`.
pub fn trace_vars(model: &Model) -> Vec<String> {
    spec_vars(model, false)
}

/// The module that holds [`BUDGET`], which `check`'s modules extend: fewer
/// distinct states than `states` so far.
pub fn budget_module_name(model: &Model) -> String {
    format!("{}_Budget", module_name(model))
}

pub fn budget_module(model: &Model, states: u64) -> String {
    format!(
        "---- MODULE {} ----\nEXTENDS Naturals, TLC\n{BUDGET} == TLCGet(\"distinct\") < {states}\n====\n",
        budget_module_name(model)
    )
}

/// The model value of the related row a promise reads (`Model::parent`).
const PAR: &str = "par";

fn has_vals(model: &Model) -> bool {
    !model.nums.is_empty() || !model.refs.is_empty()
}

/// The `ever`s of the model's promise; empty when it has none, and then the
/// model has no `hist`.
fn evers(model: &Model) -> &[Expr] {
    model.promise.as_ref().map_or(&[], |p| p.evers.as_slice())
}

fn has_hist(model: &Model) -> bool {
    !evers(model).is_empty()
}

fn is_step(model: &Model) -> bool {
    model
        .promise
        .as_ref()
        .is_some_and(|p| p.kind == PromiseKind::Step)
}

fn ever_field(i: usize) -> String {
    format!("e{i}")
}

/// The record type of `hist`: one boolean per `ever`.
fn hist_type(model: &Model) -> String {
    let f: Vec<String> = (0..evers(model).len())
        .map(|i| format!("{} : BOOLEAN", ever_field(i)))
        .collect();
    format!("[{}]", f.join(", "))
}

/// The set a number of the model ranges over.
fn nums_set(model: &Model) -> &'static str {
    if model.decimal { "Nums" } else { "Values" }
}

/// The model holds what some provider did with the row (`did`).
fn has_did(model: &Model) -> bool {
    !model.providers.is_empty()
}

/// The field of `did` that holds what `provider` did.
pub fn did_field(model: &Model, provider: &str) -> String {
    let i = model
        .providers
        .iter()
        .position(|p| p.name == provider)
        .expect("a provider of the model");
    format!("d{}", i + 1)
}

/// What `provider` did, in the record `d`.
fn did_of(model: &Model, d: &str, provider: &str) -> String {
    format!("{d}.{}", did_field(model, provider))
}

fn shared_vars(model: &Model, observe: bool) -> Vec<&'static str> {
    let mut vars = vec!["status"];
    if has_vals(model) {
        vars.push("vals");
    }
    if model.has_tx {
        vars.extend(["committed", "rowLock"]);
        if has_vals(model) {
            vars.push("cvals");
        }
        if !model.keys.is_empty() {
            vars.push("adv");
        }
    }
    if model.has_atomic {
        vars.push("atomic");
    }
    if model.has_born {
        vars.push("born");
    }
    if !model.vlocks.is_empty() && model.has_tx {
        vars.push("vlk");
    }
    if !model.ref_fns.is_empty() {
        vars.push("rf");
    }
    if !model.set_later.is_empty() {
        vars.push("given");
    }
    if model.lease.is_some() {
        vars.push("holder");
        if model.has_tx {
            vars.push("cholder");
        }
    }
    if has_did(model) {
        vars.push("did");
    }
    if has_cnt(model) {
        vars.push("cnt");
    }
    if model.msgs > 0 {
        vars.extend(["msg", "msgBy"]);
    }
    if model.marks {
        vars.extend(["mark", "markBy"]);
    }
    if has_hist(model) {
        vars.push("hist");
    }
    if single_active(model, observe) {
        vars.push("active");
    }
    vars.push("event");
    vars
}

/// The model holds counts a promise reads (`cnt`).
fn has_cnt(model: &Model) -> bool {
    !model.counters.is_empty()
}

/// The field of `cnt` that holds counter `i`.
fn cnt_field(i: usize) -> String {
    format!("c{}", i + 1)
}

/// What `cnt` holds when every count is zero, or any count.
fn cnt_init(model: &Model, any: bool) -> String {
    let fields: Vec<String> = model
        .counters
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let f = cnt_field(i);
            match (c.keyed, any) {
                (false, false) => format!("{f} |-> 0"),
                (true, false) => format!("{f} |-> [v \\in Followed |-> 0]"),
                (false, true) => format!("{f} : Counts"),
                (true, true) => format!("{f} : [Followed -> Counts]"),
            }
        })
        .collect();
    if any {
        format!("cnt \\in [{}]", fields.join(", "))
    } else {
        format!("cnt = [{}]", fields.join(", "))
    }
}

/// The numeric record `vals` as `conform` observes it: without the lease's
/// time field, whose level no trace shows. `None` when nothing is left.
fn observed(model: &Model, vals: &str) -> Option<String> {
    match &model.lease {
        None if has_vals(model) => Some(vals.to_owned()),
        None => None,
        Some(l) => {
            let fields: Vec<String> = model
                .nums
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != l.field)
                .map(|(_, f)| format!("{f} |-> {vals}.{f}"))
                .collect();
            (!fields.is_empty()).then(|| format!("[{}]", fields.join(", ")))
        }
    }
}

fn proc_var(proc: &Proc) -> String {
    format!("p{}", proc.pid)
}

fn key_field(key: usize) -> String {
    format!("k{key}")
}

fn idle_name(proc: &Proc) -> String {
    format!("Idle{}", proc.pid)
}

fn default_of(kind: FieldKind) -> String {
    match kind {
        FieldKind::Bind => string(UNKNOWN),
        FieldKind::Listed => string(NO_ROW),
        FieldKind::Known => "States".into(),
        FieldKind::Num | FieldKind::Input => "0".into(),
        FieldKind::Id => string(NO_SLOT),
        FieldKind::Slot => string(NO_SLOT),
        FieldKind::Took => "FALSE".into(),
        FieldKind::Outcome => string(NOTHING),
        FieldKind::Delta | FieldKind::Msg | FieldKind::Pend => "0".into(),
    }
}

/// The values a field of the local record is chosen from.
fn domain_of(kind: FieldKind) -> &'static str {
    match kind {
        FieldKind::Id => "Ids",
        FieldKind::Slot => "Slots",
        _ => "Values",
    }
}

/// The arguments that say what a promise reads of the row: its status, its
/// numbers, what the providers did with it, and its history.
fn row_args(model: &Model, st: &str, vals: &str, did: &str, hist: &str, cnt: &str) -> String {
    let mut args = vec![st.to_owned()];
    if has_vals(model) {
        args.push(vals.to_owned());
    }
    if has_did(model) {
        args.push(did.to_owned());
    }
    if has_hist(model) {
        args.push(hist.to_owned());
    }
    if has_cnt(model) {
        args.push(cnt.to_owned());
    }
    args.join(", ")
}

/// `Holds(...)` applied to a row (see [`row_args`]).
fn holds(model: &Model, st: &str, vals: &str, did: &str, hist: &str, cnt: &str) -> String {
    format!("Holds({})", row_args(model, st, vals, did, hist, cnt))
}

/// `Hist(...)`: the history once the committed row is `st`, `vals`.
fn hist_after(model: &Model, hist: &str, st: &str, vals: &str, cnt: &str) -> String {
    let mut args = vec![hist, st];
    if has_vals(model) {
        args.push(vals);
    }
    if has_cnt(model) {
        args.push(cnt);
    }
    format!("Hist({})", args.join(", "))
}

/// The rows a promise's expression speaks of: per row name (`None` for the
/// row of a promise over one row, or of an `ever`'s function; `before` and
/// `after` in a step), its status and record.
type Env<'e> = [(Option<&'e str>, &'e str, &'e str)];

/// How the names of a promise's expression read in TLA+: its rows, what the
/// providers did (only a `promise` over one row, outside `ever`, reads it),
/// and what each `ever` is.
struct Ctx<'c> {
    env: &'c Env<'c>,
    d: &'c str,
    /// `ever` number `i` as a TLA+ expression.
    ever: &'c dyn Fn(usize) -> String,
    /// The record of the counts the promise reads.
    cnt: &'c str,
}

/// A term, with the term on the other side of its comparison (an enum
/// value reads as its index when the other side is an enum field).
fn term(model: &Model, t: &Term, other: &Term, c: &Ctx<'_>) -> String {
    match t {
        // The related row's status, in a promise that reads it.
        Term::Field { via: Some(_), .. } => "hp".to_owned(),
        Term::Count { .. } | Term::Calls { .. } => {
            let i = model
                .counters
                .iter()
                .position(|k| k.term == *t)
                .expect("a count of the model");
            let f = format!("{}.{}", c.cnt, cnt_field(i));
            match t {
                Term::Calls { calls } if !calls.matches.is_empty() => {
                    let (_, _, v) = c.env[0];
                    let key = format!("{v}.{}", calls.matches[0].field);
                    format!("(IF {key} \\in DOMAIN {f} THEN {f}[{key}] ELSE 0)")
                }
                _ => f,
            }
        }
        Term::Field { field, row, .. } => {
            let (_, st, v) = c
                .env
                .iter()
                .find(|(name, ..)| *name == row.as_deref())
                .unwrap_or(&c.env[0]);
            if model.nums.contains(field) || model.refs.contains(field) {
                format!("{v}.{field}")
            } else {
                (*st).to_owned()
            }
        }
        Term::Int(n) => int(*n),
        Term::Sum { .. } => {
            unreachable!("related rows are tracked fields of the lowered model")
        }
        Term::Dec { .. } => unreachable!("a model's promise counts in units (model::in_units)"),
        // A value of the enum field on the other side is its index.
        Term::State(s) => match other {
            Term::Field { field, .. } if model.enums.contains_key(field) => model.enums[field]
                .iter()
                .position(|x| x == s)
                .map_or_else(|| string(s), |i| i.to_string()),
            _ => string(s),
        },
    }
}

fn int(n: i64) -> String {
    if n < 0 {
        format!("(0 - {})", n.unsigned_abs())
    } else {
        n.to_string()
    }
}

fn op_text(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "=",
        CmpOp::Ne => "#",
        CmpOp::Lt => "<",
        CmpOp::Le => "<=",
        CmpOp::Gt => ">",
        CmpOp::Ge => ">=",
    }
}

fn expr(model: &Model, e: &Expr, c: &Ctx<'_>) -> String {
    match e {
        Expr::Cmp { left, op, right } => {
            let (a, b) = (term(model, left, right, c), term(model, right, left, c));
            let numeric = |t: &Term| match t {
                Term::Field { field, .. } => {
                    model.nums.contains(field) && !model.enums.contains_key(field)
                }
                Term::Int(_)
                | Term::Dec { .. }
                | Term::Count { .. }
                | Term::Sum { .. }
                | Term::Calls { .. } => true,
                Term::State(_) => false,
            };
            if numeric(left) || numeric(right) {
                format!("({})", js_cmp(nums_set(model), &a, *op, &b))
            } else {
                format!("({a} {} {b})", op_text(*op))
            }
        }
        Expr::Not(e) => format!("~{}", expr(model, e, c)),
        Expr::Ever(e) => {
            let i = evers(model)
                .iter()
                .position(|x| x == &**e)
                .expect("every ever of the promise is listed");
            (c.ever)(i)
        }
        Expr::Outcome {
            provider,
            negated,
            outcomes,
        } => {
            let values: Vec<String> = outcomes
                .iter()
                .map(|o| o.clone().unwrap_or_else(|| NOT_YET.into()))
                .collect();
            let op = if *negated { "\\notin" } else { "\\in" };
            format!("({} {op} {})", did_of(model, c.d, provider), set(&values))
        }
        Expr::And(es) | Expr::Or(es) => {
            let sep = if matches!(e, Expr::And(_)) {
                " /\\ "
            } else {
                " \\/ "
            };
            let parts: Vec<String> = es.iter().map(|e| expr(model, e, c)).collect();
            format!("({})", parts.join(sep))
        }
    }
}

pub fn action_name(proc: &Proc, action: &Action) -> String {
    format!("P{}_A{}", proc.pid, action.id)
}

pub fn pc_name(node: Option<usize>) -> String {
    match node {
        None => "idle".into(),
        Some(n) => format!("n{n}"),
    }
}

/// The two runs of `check` on a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pass {
    /// Stops at the first event (`NoEvent`, with `event` in the
    /// fingerprint): a model with none is done after it.
    Probe,
    /// Explores everything and prints every event, without its trace: what a
    /// decision that reads only the events needs (`Report`, no `trail`).
    Events,
    /// Explores everything and prints every event with its trace (`Report`).
    Report,
}

/// The module `check` runs.
pub fn spec(model: &Model, pass: Pass) -> String {
    spec_with(model, false, pass)
}

/// The configuration `conform` runs the observing module with: no action
/// constraint (the events `check` prints mean nothing here).
pub fn conform_cfg() -> String {
    "SPECIFICATION Spec\nCHECK_DEADLOCK FALSE\n".to_owned()
}

/// The module `conform` runs: the same steps as [`spec`], with two changes
/// that add no step and remove none. `step` also records what the step
/// observed, which no step reads: the statement's kind (`t`), its
/// call path and location ([`super::model::Stmt::key`], `s`), its outcome
/// (`o`), the status it saw or left (`v`: `none` for a row it did not find,
/// `-` when it says nothing) and the tracked values it saw or left (`n`); and the tracked row may
/// start in any state, absent included, because a trace may start from a
/// row the test made outside the code.
pub fn conform_spec(model: &Model) -> String {
    spec_with(model, true, Pass::Probe)
}

pub fn outcome_tag(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Hit => "hit",
        Outcome::Miss => "miss",
        Outcome::Locked => "locked",
        Outcome::Changed => "changed",
        Outcome::Other => "other",
    }
}

fn spec_with(model: &Model, observe: bool, pass: Pass) -> String {
    let report = !observe && pass != Pass::Probe;
    let trail = !observe && pass == Pass::Report;
    let mut out = String::new();
    let name = module_name(model);
    let multi = model.multi();
    let symmetry = model.symmetry && !observe;
    let _ = writeln!(out, "---- MODULE {name} ----");
    let mut extends: Vec<&str> = Vec::new();
    if model.has_inputs
        || has_vals(model)
        || model.decimal
        || multi
        || has_cnt(model)
        || model.msgs > 0
    {
        extends.push("Integers");
    }
    let budget = budget_module_name(model);
    if !observe {
        extends.extend([budget.as_str(), "Sequences", "TLC"]);
    }
    if !extends.is_empty() {
        let _ = writeln!(out, "EXTENDS {}", extends.join(", "));
    }
    if multi {
        let _ = writeln!(
            out,
            "\\* Generated by anabasis from the IR: {} {} rows, {} concurrent run(s) of each process.",
            model.rows, model.entity, model.instances
        );
    } else {
        let _ = writeln!(
            out,
            "\\* Generated by anabasis from the IR: one {} row, {} concurrent run(s) of each process.",
            model.entity, model.instances
        );
    }
    for proc in &model.procs {
        let _ = writeln!(out, "\\* {}: {}", proc_var(proc), proc.id);
    }
    let values = model_values(model, observe);
    if !values.is_empty() {
        let _ = writeln!(out, "CONSTANTS {}", values.join(", "));
    }
    out.push('\n');
    let _ = writeln!(out, "States == {}", set(&model.states));
    let terminal: Vec<&String> = model.terminal.iter().collect();
    let _ = writeln!(out, "Terminal == {}", set(&terminal));
    let _ = writeln!(out, "NONE == <<0, 0>>");
    if model.lease.is_some() {
        let _ = writeln!(
            out,
            "\\* The lease's holder when it is no run alive: a run that ended, or code the extractor cannot follow.\nGONE == <<0, 1>>"
        );
    }
    if symmetry && !single_active(model, observe) {
        for proc in &model.procs {
            if proc_stateless(model, proc, observe) {
                continue;
            }
            let runs: Vec<String> = (1..=model.instances)
                .map(|i| run_value(proc.pid, i))
                .collect();
            let _ = writeln!(out, "{} == {{{}}}", runs_name(model, proc), runs.join(", "));
        }
        // `step` is outside the fingerprint, and a variable outside it that
        // a permutation changes can decide which permutation of a state
        // stands for it, and so count one state twice: `step` holds the
        // run's number, which no permutation changes.
        let arms: Vec<String> = model
            .procs
            .iter()
            .filter(|proc| !proc_stateless(model, proc, observe))
            .flat_map(|proc| {
                (1..=model.instances).map(move |i| format!("x = {} -> {i}", run_value(proc.pid, i)))
            })
            .collect();
        if !arms.is_empty() {
            let _ = writeln!(out, "RunNo(x) == CASE {}", arms.join(" [] "));
        }
    } else if !single_active(model, observe)
        && model
            .procs
            .iter()
            .any(|p| !proc_stateless(model, p, observe))
    {
        let runs: Vec<String> = (1..=model.instances).map(|i| i.to_string()).collect();
        let _ = writeln!(out, "Runs == {{{}}}", runs.join(", "));
    }
    if multi {
        let slots: Vec<String> = (1..=model.rows).map(|i| format!("row{i}")).collect();
        let _ = writeln!(out, "Slots == {{{}}}", slots.join(", "));
        let ids: Vec<String> = (1..=model.rows).map(|i| format!("id{i}")).collect();
        let _ = writeln!(out, "Ids == {{{}}}", ids.join(", "));
        // The rows the row variables hold: the slots, and the related row.
        match &model.parent {
            Some(p) => {
                let _ = writeln!(out, "Rows == Slots \\cup {{{PAR}}}");
                let _ = writeln!(out, "PStates == {}", set(&p.states));
            }
            None => {
                let _ = writeln!(out, "Rows == Slots");
            }
        }
    }
    if has_symmetry(model, observe) {
        // Every permutation of the runs of each stateful process and of the
        // rows at once: none of them is named anywhere else in the module.
        let mut sets: Vec<String> = if single_active(model, observe) {
            Vec::new()
        } else {
            model
                .procs
                .iter()
                .filter(|p| !proc_stateless(model, p, observe))
                .map(|p| runs_name(model, p))
                .collect()
        };
        if multi {
            sets.push("Slots".into());
            sets.push("Ids".into());
        }
        if sets.is_empty() {
            let _ = writeln!(out, "Sym == {{}}");
        } else {
            let mut arms = String::from("x");
            for (i, set) in sets.iter().enumerate().rev() {
                arms = format!("IF x \\in {set} THEN q{i}[x] ELSE {arms}");
            }
            let gens: Vec<String> = sets
                .iter()
                .enumerate()
                .map(|(i, set)| format!("q{i} \\in Permutations({set})"))
                .collect();
            let _ = writeln!(
                out,
                "Sym == {{[x \\in {} |-> {arms}] : {}}}",
                sets.join(" \\cup "),
                gens.join(", ")
            );
        }
    }
    if has_cnt(model) {
        let _ = writeln!(
            out,
            "\\* A count saturates at its last value, past every bound a promise compares it with.\nCounts == 0..{}\nCMin(a, b) == IF a < b THEN a ELSE b",
            model.cap
        );
    }
    if model.msgs > 0 {
        let _ = writeln!(out, "MsgSlots == 1..{}", model.msgs);
    }
    if model.has_inputs || has_vals(model) || model.decimal {
        let _ = writeln!(
            out,
            "Values == {}..{}",
            int(model.values.0),
            int(model.values.1)
        );
    }
    if model.decimal {
        let _ = writeln!(
            out,
            "\\* A Decimal may be NaN: Decimal.js comparisons with it are false, sums give it.\nNaN == {}\nNums == Values \\cup {{NaN}}\nDAdd(dx, dy) == IF dx = NaN \\/ dy = NaN THEN NaN ELSE dx + dy\nDSub(dx, dy) == IF dx = NaN \\/ dy = NaN THEN NaN ELSE dx - dy",
            int(super::model::NAN)
        );
    }
    if has_vals(model) {
        // Inputs and unknown values are chosen in `Values`; a computed value
        // is followed as long as it stays in `Followed`.
        let _ = writeln!(
            out,
            "Followed == {}..{}",
            int(model.follow.0),
            int(model.follow.1)
        );
    }
    for (i, table) in model.tables.iter().enumerate() {
        let arms: Vec<String> = model
            .states
            .iter()
            .map(|s| {
                let from: Vec<&String> =
                    table.get(s).map(|f| f.iter().collect()).unwrap_or_default();
                format!("s = {} -> {}", string(s), set(&from))
            })
            .collect();
        let _ = writeln!(
            out,
            "Pred{i} == [s \\in States |-> CASE {} [] OTHER -> {{}}]",
            arms.join(" [] ")
        );
    }
    out.push('\n');
    let vars = spec_vars(model, observe);
    if !trail {
        let _ = writeln!(out, "VARIABLES {}", vars.join(", "));
        let _ = writeln!(out, "vars == <<{}>>", vars.join(", "));
    } else {
        let _ = writeln!(out, "VARIABLES {}, trail", vars.join(", "));
        let _ = writeln!(out, "vars == <<{}, trail>>", vars.join(", "));
        let _ = writeln!(
            out,
            "\\* A state as a trace shows it: every variable but `trail`, the states before it, kept as text so that no permutation changes them.\nSnap == <<{}>>",
            vars.join(", ")
        );
    }
    let fingerprint: Vec<&str> = vars
        .iter()
        .map(String::as_str)
        .filter(|v| *v != "step" && (*v != "event" || (!report && !model.refine)))
        .collect();
    let _ = writeln!(
        out,
        "\\* Every variable but `step`, which only says which action ran{}.\nFingerprint == <<{}>>",
        if report {
            ", and `event`, which only says what the step did"
        } else {
            ""
        },
        fingerprint.join(", ")
    );
    out.push('\n');
    // Helpers.
    if model.has_tx {
        let _ = writeln!(
            out,
            "\\* What an instance sees: its own uncommitted write, or the last committed status.\nViewOf(st, cm, rl, me) == IF rl = me THEN st ELSE cm"
        );
        let _ = writeln!(out, "Free(rl, me) == rl \\in {{NONE, me}}");
        if !model.keys.is_empty() {
            let fields: Vec<String> = (0..model.keys.len())
                .map(|k| {
                    let f = key_field(k);
                    if model.slot_keys.contains(&k) {
                        format!(
                            "{f} |-> [x \\in Slots |-> IF held.{f}[x] = me THEN NONE ELSE held.{f}[x]]"
                        )
                    } else {
                        format!("{f} |-> IF held.{f} = me THEN NONE ELSE held.{f}")
                    }
                })
                .collect();
            let _ = writeln!(out, "Release(held, me) == [{}]", fields.join(", "));
        }
        if !model.vlocks.is_empty() {
            let fields: Vec<String> = (0..model.vlocks.len())
                .map(|f| {
                    format!(
                        "v{f} |-> [x \\in Ids |-> IF held.v{f}[x] = me THEN NONE ELSE held.v{f}[x]]"
                    )
                })
                .collect();
            let _ = writeln!(out, "ReleaseRows(held, me) == [{}]", fields.join(", "));
        }
    }
    let _ = writeln!(
        out,
        "Ev(k, at, from, to) == [k |-> k, at |-> at, from |-> from, to |-> to]"
    );
    if !observe {
        let _ = writeln!(
            out,
            "\\* Marks a step taken only to report what it does: the model is not followed further.\nHalt == Ev(\"halt\", \"-\", \"-\", \"-\")"
        );
    }
    let mut trans = vec![
        "(IF from \\in Terminal THEN {Ev(\"terminal\", at, from, to)} ELSE {})".to_owned(),
        "(IF stale THEN {Ev(\"stale\", at, from, to)} ELSE {})".to_owned(),
    ];
    for i in 0..model.tables.len() {
        trans.push(format!(
            "(IF from \\notin Pred{i}[to] THEN {{Ev(\"table\", at, from, to)}} ELSE {{}})"
        ));
    }
    trans.push("{Ev(\"exit\", \"-\", from, \"-\")}".to_owned());
    let _ = writeln!(
        out,
        "\\* A write from `from` to `to` at `at`: the promises it breaks, and the first way out of `from`.\nTransEv(from, to, at, stale) ==\n    IF from \\in States /\\ to \\in States /\\ from # to\n    THEN {}\n    ELSE {{}}",
        trans.join("\n         \\cup ")
    );
    let _ = writeln!(
        out,
        "ReachEv(to) == IF to \\in States THEN {{Ev(\"reach\", \"-\", \"-\", to)}} ELSE {{}}"
    );
    if let Some(promise) = &model.promise
        && let Some(holds) = &promise.holds
    {
        if has_hist(model) {
            // One boolean per `ever`: it held on some committed row since the
            // create, up to this one. An inner `ever` is updated first, so
            // the outer one reads it at the same moment.
            let lets: Vec<String> = evers(model)
                .iter()
                .enumerate()
                .map(|(i, e)| {
                    let ever = |j: usize| format!("n{j}");
                    let c = Ctx {
                        env: &[(None, "hst", "hv")],
                        d: "did",
                        ever: &ever,
                        cnt: "hc",
                    };
                    format!(
                        "n{i} == hh.{f} \\/ (hst # {} /\\ {})",
                        string(ABSENT),
                        expr(model, e, &c),
                        f = ever_field(i)
                    )
                })
                .collect();
            let fields: Vec<String> = (0..evers(model).len())
                .map(|i| format!("{} |-> n{i}", ever_field(i)))
                .collect();
            let mut params = vec!["hh", "hst"];
            if has_vals(model) {
                params.push("hv");
            }
            // The counts of the same moment as the row.
            if has_cnt(model) {
                params.push("hc");
            }
            let params = params.join(", ");
            let _ = writeln!(
                out,
                "\\* The history once the committed row is `hst`: what each `ever` of the promise asks held on it, or before.\nHist({params}) ==\n    LET {}\n    IN  [{}]",
                lets.join("\n        "),
                fields.join(", ")
            );
        }
        let row0 = row_args(model, "ps0", "pv0", "pd0", "ph0", "pc0");
        let row1 = row_args(model, "ps1", "pv1", "pd1", "ph1", "pc1");
        let ever = |i: usize| format!("hh.{}", ever_field(i));
        match promise.kind {
            // One row of the entity, and the related row it names.
            PromiseKind::Always if model.parent.is_some() => {
                let c = Ctx {
                    env: &[(None, "ha", "hva")],
                    d: "hd",
                    ever: &ever,
                    cnt: "hc",
                };
                let _ = writeln!(
                    out,
                    "\\* The promise `{}`, on a row that exists and its related row.\nHolds1(ha, hva, hp) == ha = {} \\/ {}",
                    promise.name,
                    string(ABSENT),
                    expr(model, holds, &c)
                );
                let (params, va) = if has_vals(model) {
                    ("hst, hv", "hv[x]")
                } else {
                    ("hst", "<<>>")
                };
                let _ = writeln!(
                    out,
                    "Holds({params}) == \\A x \\in Slots : Holds1(hst[x], {va}, hst[{PAR}])"
                );
                let _ = writeln!(
                    out,
                    "\\* A step that leaves the committed rows breaking the promise.\nBreaks({row0}, {row1}) == Holds({row0}) /\\ ~Holds({row1})"
                );
            }
            PromiseKind::Always if multi => {
                let names: Vec<&str> = promise.rows.iter().map(String::as_str).collect();
                let (a, b) = (names.first().copied(), names.get(1).copied());
                let c = Ctx {
                    env: &[(a, "ha", "hva"), (b, "hb", "hvb")],
                    d: "hd",
                    ever: &ever,
                    cnt: "hc",
                };
                let _ = writeln!(
                    out,
                    "\\* The promise `{}`, on two different rows that exist.\nHolds2(ha, hva, hb, hvb) == ha = {abs} \\/ hb = {abs} \\/ {}",
                    promise.name,
                    expr(model, holds, &c),
                    abs = string(ABSENT),
                );
                // With no tracked field there is no record: its place is empty.
                let (params, va, vb) = if has_vals(model) {
                    ("hst, hv", "hv[x]", "hv[y]")
                } else {
                    ("hst", "<<>>", "<<>>")
                };
                let _ = writeln!(
                    out,
                    "Holds({params}) == \\A x, y \\in Slots : x # y => Holds2(hst[x], {va}, hst[y], {vb})"
                );
                let _ = writeln!(
                    out,
                    "\\* A step that leaves the committed rows breaking the promise.\nBreaks({row0}, {row1}) == Holds({row0}) /\\ ~Holds({row1})"
                );
            }
            PromiseKind::Always => {
                let c = Ctx {
                    env: &[(None, "hst", "hv")],
                    d: "hd",
                    ever: &ever,
                    cnt: "hc",
                };
                let _ = writeln!(
                    out,
                    "\\* The promise `{}`, on a row that exists.\nHolds({}) == hst = {} \\/ {}",
                    promise.name,
                    row_args(model, "hst", "hv", "hd", "hh", "hc"),
                    string(ABSENT),
                    expr(model, holds, &c)
                );
                let _ = writeln!(
                    out,
                    "\\* A step that leaves the committed row breaking the promise.\nBreaks({row0}, {row1}) == Holds({row0}) /\\ ~Holds({row1})"
                );
            }
            PromiseKind::Step => {
                // `ever` in a step is about the moments up to `before`: the
                // history before the step.
                let c = Ctx {
                    env: &[(Some(BEFORE), "ps0", "pv0"), (Some(AFTER), "ps1", "pv1")],
                    d: "pd0",
                    ever: &|i| format!("ph0.{}", ever_field(i)),
                    cnt: "pc1",
                };
                let changed = if has_vals(model) {
                    "<<ps0, pv0>> # <<ps1, pv1>>"
                } else {
                    "ps0 # ps1"
                };
                let _ = writeln!(
                    out,
                    "\\* The step promise `{}`: a step that changes a row that exists into a row that exists (a create is not a step).\nBreaks({row0}, {row1}) ==\n    ps0 # {absent} /\\ ps1 # {absent} /\\ {changed} /\\ ~{}",
                    promise.name,
                    expr(model, holds, &c),
                    absent = string(ABSENT),
                );
            }
        }
        let _ = writeln!(
            out,
            "PromEv({row0}, {row1}, at) == IF Breaks({row0}, {row1}) THEN {{Ev(\"promise\", at, \"-\", \"-\")}} ELSE {{}}"
        );
        if has_vals(model) && model.has_tx {
            // Kept apart from `promise` events with `from` = `uncommitted`:
            // a refinement may follow the run to what it does next.
            let _ = writeln!(
                out,
                "\\* An uncommitted value outside the range that breaks the promise: the run may commit it as it is.\nUncommittedEv({row0}, {row1}, at) == IF Breaks({row0}, {row1}) THEN {{Ev(\"promise\", at, \"{UNCOMMITTED}\", \"-\")}} ELSE {{}}"
            );
        }
    }
    if model.promise.is_some() && has_vals(model) {
        let in_range = if multi {
            let nums: Vec<&String> = model.nums.iter().collect();
            format!(
                "InRange(v) == \\A x \\in Slots : \\A f \\in {} : v[x][f] \\in Followed",
                set(&nums)
            )
        } else {
            "InRange(v) == \\A f \\in DOMAIN v : v[f] \\in Followed".to_owned()
        };
        let fol = if model.decimal {
            "(Followed \\cup {NaN})"
        } else {
            "Followed"
        };
        let in_range = in_range.replace("\\in Followed", &format!("\\in {fol}"));
        let _ = writeln!(
            out,
            "\\* A value computed outside the range: reported, and not followed further.\nBoundEv(n, at) == IF n \\in {fol} THEN {{}} ELSE {{Ev(\"bound\", at, \"-\", \"-\")}}\n{in_range}",
            fol = fol
        );
    }
    out.push('\n');
    for proc in &model.procs {
        let mut fields = vec![format!("pc |-> {}", string("idle"))];
        for f in &proc.fields {
            fields.push(format!("{} |-> {}", f.name, default_of(f.kind)));
        }
        let _ = writeln!(out, "{} == [{}]", idle_name(proc), fields.join(", "));
    }
    out.push('\n');
    // Init.
    let per_row = |v: &str| {
        if multi {
            format!("[x \\in Rows |-> {v}]")
        } else {
            v.to_owned()
        }
    };
    // The related row's value, when the model holds it: `par` takes `p`.
    let with_par = |rows: String, p: &str| match &model.parent {
        Some(_) => format!(
            "{{[x \\in Rows |-> IF x = {PAR} THEN q ELSE j[x]] : j \\in {rows}, q \\in {p}}}"
        ),
        None => rows,
    };
    let row_set = |v: &str| {
        if multi {
            format!("[Slots -> {v}]")
        } else {
            v.to_owned()
        }
    };
    let mut init = Vec::new();
    // What the related row starts as: absent when the code creates such
    // rows, else any status.
    let par_start = match &model.parent {
        Some(p) if p.starts_absent && !observe => format!("{{{}}}", string(ABSENT)),
        _ => format!("PStates \\cup {{{}}}", string(ABSENT)),
    };
    if observe {
        init.push(format!("status \\in States \\cup {{{}}}", string(ABSENT)));
    } else if model.starts_absent {
        match &model.parent {
            Some(_) => init.push(format!(
                "status \\in {}",
                with_par(
                    format!("{{[x \\in Slots |-> {}]}}", string(ABSENT)),
                    &par_start
                )
            )),
            None => init.push(format!("status = {}", per_row(&string(ABSENT)))),
        }
    } else {
        init.push(format!(
            "status \\in {}",
            with_par(row_set("States"), &par_start)
        ));
    }
    if has_vals(model) {
        if model.starts_absent && !observe {
            let init_val = if model.refine {
                0_i64.clamp(model.values.0, model.values.1)
            } else {
                0
            };
            let zero: Vec<String> = model
                .nums
                .iter()
                .map(|f| format!("{f} |-> {init_val}"))
                .chain(
                    model
                        .refs
                        .iter()
                        .map(|f| format!("{f} |-> {}", string(NO_SLOT))),
                )
                .collect();
            init.push(format!(
                "vals = {}",
                per_row(&format!("[{}]", zero.join(", ")))
            ));
        } else {
            let any: Vec<String> = model
                .nums
                .iter()
                .map(|f| format!("{f} : {}", nums_set(model)))
                .chain(model.refs.iter().map(|f| format!("{f} : Ids")))
                .collect();
            init.push(format!(
                "vals \\in {}",
                with_par(row_set(&format!("[{}]", any.join(", "))), "{<<>>}")
            ));
        }
    }
    if has_did(model) {
        let fields: Vec<String> = model
            .providers
            .iter()
            .map(|p| {
                let f = did_field(model, &p.name);
                if observe {
                    // A trace does not see the provider act: what it did is
                    // chosen at the start, and stays (it acts once, and an
                    // answer of nothing is always allowed).
                    let mut values = vec![NOT_YET.to_owned()];
                    values.extend(p.outcomes.iter().cloned());
                    format!("{f} : {}", set(&values))
                } else {
                    format!("{f} |-> {}", string(NOT_YET))
                }
            })
            .collect();
        if observe {
            init.push(format!("did \\in [{}]", fields.join(", ")));
        } else {
            init.push(format!("did = [{}]", fields.join(", ")));
        }
    }
    if has_hist(model) {
        if model.starts_absent && !observe {
            let f: Vec<String> = (0..evers(model).len())
                .map(|i| format!("{} |-> FALSE", ever_field(i)))
                .collect();
            init.push(format!("hist = [{}]", f.join(", ")));
        } else {
            // A row nothing creates (or one a test made) may have any past
            // that agrees with it: whatever holds on it now, `ever` says.
            init.push(format!("hist \\in {}", hist_type(model)));
            init.push(format!(
                "hist = {}",
                hist_after(model, "hist", "status", "vals", "cnt")
            ));
        }
    }
    if has_cnt(model) {
        init.push(cnt_init(model, !model.starts_absent || observe));
    }
    if model.msgs > 0 {
        if model.starts_absent && !observe {
            init.push("msg = [mi \\in MsgSlots |-> \"absent\"]".into());
        } else {
            init.push("msg \\in [MsgSlots -> {\"absent\", \"sent\"}]".into());
        }
        init.push("msgBy = [mi \\in MsgSlots |-> NONE]".into());
    }
    if model.marks {
        if model.starts_absent && !observe {
            init.push("mark = [mi \\in MsgSlots |-> \"none\"]".into());
        } else {
            init.push("mark \\in [MsgSlots -> {\"none\", \"done\"}]".into());
            // Only a message that was sent can have been handled.
            if model.msgs > 0 {
                init.push(
                    "\\A mi \\in MsgSlots : msg[mi] = \"absent\" => mark[mi] = \"none\"".into(),
                );
            }
        }
        init.push("markBy = [mi \\in MsgSlots |-> NONE]".into());
    }
    // A row nothing creates starts as anything that keeps the promise.
    if model.promise.as_ref().is_some_and(|p| p.holds.is_some())
        && !is_step(model)
        && !model.starts_absent
        && !observe
    {
        init.push(holds(model, "status", "vals", "did", "hist", "cnt"));
    }
    // A row made outside the code may be held by anyone.
    if model.lease.is_some() {
        if model.starts_absent && !observe {
            init.push("holder = NONE".into());
        } else {
            init.push("holder \\in {NONE, GONE}".into());
        }
        if model.has_tx {
            init.push("cholder = holder".into());
        }
    }
    if model.has_tx {
        init.push("committed = status".into());
        init.push(format!("rowLock = {}", per_row("NONE")));
        if has_vals(model) {
            init.push("cvals = vals".into());
        }
        if !model.keys.is_empty() {
            let f: Vec<String> = (0..model.keys.len())
                .map(|k| {
                    let none = if model.slot_keys.contains(&k) {
                        "[x \\in Slots |-> NONE]"
                    } else {
                        "NONE"
                    };
                    format!("{} |-> {none}", key_field(k))
                })
                .collect();
            init.push(format!("adv = [{}]", f.join(", ")));
        }
        if !model.vlocks.is_empty() {
            let f: Vec<String> = (0..model.vlocks.len())
                .map(|k| format!("v{k} |-> [x \\in Ids |-> NONE]"))
                .collect();
            init.push(format!("vlk = [{}]", f.join(", ")));
        }
    }
    if !model.ref_fns.is_empty() {
        let f: Vec<String> = (0..model.ref_fns.len())
            .map(|i| format!("f{i} : [Ids -> Ids]"))
            .collect();
        init.push(format!("rf \\in [{}]", f.join(", ")));
    }
    if model.has_atomic {
        init.push("atomic = NONE".into());
    }
    if model.has_born {
        // Whether a create of the row has run: only then can anyone know an
        // id made at creation.
        if observe {
            init.push(format!("born = (status # {})", string(ABSENT)));
        } else if multi {
            init.push(format!(
                "born = [x \\in Rows |-> {}]",
                if model.starts_absent { "FALSE" } else { "TRUE" }
            ));
        } else {
            init.push(format!(
                "born = {}",
                if model.starts_absent { "FALSE" } else { "TRUE" }
            ));
        }
    }
    if !model.set_later.is_empty() {
        // The set-later fields the row has a value in: none at its create;
        // any, for a row that may have been made outside the code.
        let fields = set(&model.set_later);
        if model.starts_absent && !observe {
            init.push("given = {}".into());
        } else {
            init.push(format!("given \\in SUBSET {fields}"));
        }
    }
    if single_active(model, observe) {
        init.push("active = 0".into());
    }
    init.push("event = {}".into());
    if observe {
        let n = observed(model, "vals").map_or(String::new(), |v| format!(", n |-> {v}"));
        init.push(format!(
            "step = [p |-> 0, k |-> 0, a |-> 0, t |-> \"\", s |-> \"\", o |-> \"\", v |-> \"-\"{n}]"
        ));
    } else {
        init.push("step = [p |-> 0, k |-> 0, a |-> 0]".into());
    }
    for proc in &model.procs {
        if proc_stateless(model, proc, observe) {
            continue;
        }
        if single_active(model, observe) {
            init.push(format!("{} = {}", proc_var(proc), idle_name(proc)));
            continue;
        }
        let runs = if symmetry {
            runs_name(model, proc)
        } else {
            "Runs".into()
        };
        init.push(format!(
            "{} = [i \\in {runs} |-> {}]",
            proc_var(proc),
            idle_name(proc)
        ));
    }
    let _ = writeln!(out, "Init ==\n{}", bullets(&init, 4, "/\\"));
    out.push('\n');
    let mut next = Vec::new();
    for proc in &model.procs {
        let no_k = proc_stateless(model, proc, observe) || single_active(model, observe);
        let mut mine = Vec::new();
        for action in &proc.actions {
            out.push_str(&action_text(model, proc, action, observe));
            out.push('\n');
            if no_k {
                mine.push(action_name(proc, action));
            } else {
                mine.push(format!("{}(k)", action_name(proc, action)));
            }
        }
        if mine.is_empty() {
            continue;
        }
        if no_k {
            next.extend(mine);
        } else {
            let runs = if symmetry {
                runs_name(model, proc)
            } else {
                "Runs".into()
            };
            next.push(format!(
                "\\E k \\in {runs} :\n{}",
                bullets(&mine, 12, "\\/")
            ));
        }
    }
    if !observe {
        for (i, provider) in model.providers.iter().enumerate() {
            out.push_str(&provider_text(model, i, provider));
            out.push('\n');
            next.push(provider_name(i));
        }
        if model.havoc.is_some() {
            out.push_str(&havoc_text(model));
            out.push('\n');
            next.push(HAVOC_ACTION.into());
        }
    }
    if next.is_empty() {
        let _ = writeln!(out, "Next == FALSE");
    } else if next.len() == 1 {
        let _ = writeln!(out, "Next ==\n    {}", next[0]);
    } else {
        let _ = writeln!(out, "Next ==\n{}", bullets(&next, 4, "\\/"));
    }
    if observe {
        let _ = writeln!(out, "\nSpec == Init /\\ [][Next]_vars");
    } else if !report {
        let _ = writeln!(
            out,
            "\nSpec == Init /\\ [][Next]_vars\n{NO_EVENT} == event = {{}}"
        );
    } else {
        let (spec, states) = if trail {
            (
                "Init /\\ trail = <<>> /\\ [][Next /\\ trail' = Append(trail, ToString(Snap))]_vars",
                "Append(trail', ToString(Snap'))",
            )
        } else {
            ("Init /\\ [][Next]_vars", "<<>>")
        };
        let _ = writeln!(out, "\nSpec == {spec}");
        let _ = writeln!(
            out,
            "\\* A step prints the events it is the first to do, with its trace, and adds them to register {FOUND_REGISTER}; a step marked `Halt` is not followed further.\nASSUME TLCSet({FOUND_REGISTER}, {{}})\n{REPORT} ==\n    \\/ event' = {{}}\n    \\/ LET new == event' \\ ({{Halt}} \\cup TLCGet({FOUND_REGISTER}))\n       IN  /\\ \\/ new = {{}}\n              \\/ /\\ PrintT(<<{}, new, {states}>>)\n                 /\\ TLCSet({FOUND_REGISTER}, TLCGet({FOUND_REGISTER}) \\cup new)\n           /\\ Halt \\notin event'",
            string(FOUND_MARK)
        );
    }
    let _ = writeln!(out, "====");
    out
}

fn bullets(items: &[String], indent: usize, op: &str) -> String {
    let pad = " ".repeat(indent);
    items
        .iter()
        .map(|i| format!("{pad}{op} {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The name of the action in which provider `i` acts.
pub fn provider_name(i: usize) -> String {
    format!("Provider{}", i + 1)
}

/// The provider acts once on the row, at any moment, with one of its
/// outcomes: only what it did changes, and the promise is checked after.
fn provider_text(model: &Model, i: usize, provider: &super::model::ModelProvider) -> String {
    let did = did_of(model, "did", &provider.name);
    let mut conj = vec![
        format!("{did} = {}", string(NOT_YET)),
        format!(
            "did' = [did EXCEPT !.{} = o]",
            did_field(model, &provider.name)
        ),
    ];
    let event = match &model.promise {
        Some(p) if p.holds.is_some() => {
            let (st, vs) = if model.has_tx {
                ("committed", "cvals")
            } else {
                ("status", "vals")
            };
            format!(
                "PromEv({}, {}, {})",
                row_args(model, st, vs, "did", "hist", "cnt"),
                row_args(model, st, vs, "did'", "hist", "cnt"),
                string(&provider.at.to_string())
            )
        }
        _ => "{}".into(),
    };
    conj.push(format!("event' = {event}"));
    conj.push(format!("step' = [p |-> 0, k |-> 0, a |-> {}]", i + 1));
    let mut unchanged: Vec<String> = shared_vars(model, false)
        .into_iter()
        .filter(|v| *v != "did" && *v != "event")
        .map(str::to_owned)
        .collect();
    unchanged.extend(
        model
            .procs
            .iter()
            .filter(|p| !proc_stateless(model, p, false))
            .map(proc_var),
    );
    conj.push(format!("UNCHANGED <<{}>>", unchanged.join(", ")));
    let mut out = format!(
        "\\* The provider `{}` acts on the row.\n{} ==\n",
        provider.name,
        provider_name(i)
    );
    let _ = writeln!(out, "    \\E o \\in {} :", set(&provider.outcomes));
    out.push_str(&bullets(&conj, 8, "/\\"));
    out.push('\n');
    out
}

/// The action of the havoc step ([`super::model::HavocStep`]); its `step`
/// is `[p |-> 0, k |-> 0, a |-> 0]`, which no other step has.
const HAVOC_ACTION: &str = "Havoc";

/// Every havoc of the row at once ([`super::model::HavocStep`]): at any
/// moment, the row takes any status, or none, and any tracked values, as a
/// havoc step of a run did (`run`, `StmtKind::Havoc` outside a transaction,
/// one row, no lease, no count), with the events of such a step at
/// [`HAVOC_AT`]: it waits for the row lock and for any atomic step, and
/// commits at once.
fn havoc_text(model: &Model) -> String {
    let mut exists = vec![format!("t \\in States \\cup {{{}}}", string(ABSENT))];
    let mut lets = Vec::new();
    let mut conj = vec![];
    if model.has_tx {
        conj.push("rowLock = NONE".to_owned());
    }
    if model.has_atomic {
        conj.push("atomic = NONE".to_owned());
    }
    conj.push("status' = t".to_owned());
    let mut set = vec!["status", "event"];
    if model.has_tx {
        conj.push("committed' = t".to_owned());
        set.push("committed");
    }
    let nv = if has_vals(model) {
        let fs: Vec<String> = model
            .nums
            .iter()
            .map(|f| format!("{f} : {}", nums_set(model)))
            .chain(model.refs.iter().map(|f| format!("{f} : Ids")))
            .collect();
        exists.push(format!("nv \\in [{}]", fs.join(", ")));
        conj.push("vals' = nv".into());
        set.push("vals");
        if model.has_tx {
            conj.push("cvals' = nv".into());
            set.push("cvals");
        }
        "nv"
    } else {
        "vals"
    };
    if model.has_born {
        conj.push(format!("born' = (born \\/ t # {})", string(ABSENT)));
        set.push("born");
    }
    let at = string(HAVOC_AT);
    let event = match &model.promise {
        None => format!("TransEv(status, t, {at}, TRUE) \\cup ReachEv(t)"),
        Some(p) if p.holds.is_some() => {
            let h = if has_hist(model) {
                lets.push(format!(
                    "h == {}",
                    hist_after(model, "hist", "t", nv, "cnt")
                ));
                conj.push("hist' = h".into());
                set.push("hist");
                "h"
            } else {
                ""
            };
            // On the committed row. Values chosen in `Values` are in
            // `Followed`: never a halt, never an uncommitted value outside.
            let (cs, cv) = if model.has_tx {
                ("committed", "cvals")
            } else {
                ("status", "vals")
            };
            format!(
                "PromEv({}, {}, {at})",
                row_args(model, cs, cv, "did", "hist", "cnt"),
                row_args(model, "t", nv, "did", h, "cnt")
            )
        }
        Some(_) if model.refine => "{}".into(),
        Some(_) => unreachable!("a lease's model keeps a step per havoc"),
    };
    conj.push(format!("event' = {event}"));
    conj.push("step' = [p |-> 0, k |-> 0, a |-> 0]".into());
    let mut unchanged: Vec<String> = shared_vars(model, false)
        .into_iter()
        .filter(|v| !set.contains(v))
        .map(str::to_owned)
        .collect();
    unchanged.extend(
        model
            .procs
            .iter()
            .filter(|p| !proc_stateless(model, p, false))
            .map(proc_var),
    );
    if !unchanged.is_empty() {
        conj.push(format!("UNCHANGED <<{}>>", unchanged.join(", ")));
    }
    let body = if lets.is_empty() {
        bullets(&conj, 8, "/\\")
    } else {
        format!(
            "        LET {}\n        IN  {}",
            lets.join("\n            "),
            bullets(&conj, 12, "/\\").trim_start()
        )
    };
    format!(
        "\\* Code anabasis cannot follow, at every havoc of the row (docs/model.md, \"Havoc subsumption\").\n{HAVOC_ACTION} ==\n    \\E {} :\n{body}\n",
        exists.join(", ")
    )
}

/// The values an action rebinds as it goes.
struct Ssa {
    born: String,
    given: String,
    st: String,
    vals: String,
    cvals: String,
    cm: String,
    rl: String,
    adv: String,
    vlk: String,
    atomic: String,
    l: String,
    /// The set numbers range over: `Nums` (with NaN) in a decimal model.
    nums: &'static str,
    ev: String,
    lets: Vec<(String, String)>,
    guards: Vec<String>,
    exists: Vec<String>,
    n: usize,
    /// The model holds several rows: the row variables are functions.
    multi: bool,
    /// Building the module `conform` runs.
    observe: bool,
    /// What the statement saw or left: the status and the numeric record.
    seen: Option<(String, String)>,
    outcome: Option<Outcome>,
    /// The lease's holder, as the row-lock holder sees it and committed.
    hd: String,
    chd: String,
    /// Local fields a read of this step set: a wait tested on them is tested
    /// on the clock of the read.
    fresh: BTreeSet<String>,
    /// The committed counts, the outbox's messages and their markers.
    cnt: String,
    msg: String,
    msg_by: String,
    mark: String,
    mark_by: String,
}

impl Ssa {
    fn bind(&mut self, prefix: &str, expr: String) -> String {
        self.n += 1;
        let name = format!("{prefix}{}", self.n);
        self.lets.push((name.clone(), expr));
        name
    }

    fn choose(&mut self, prefix: &str, set: &str) -> String {
        self.n += 1;
        let name = format!("{prefix}{}", self.n);
        self.exists.push(format!("{name} \\in {set}"));
        name
    }

    fn guard(&mut self, g: String) {
        if g != "TRUE" {
            self.guards.push(g);
        }
    }

    /// Where `go_on` is false (always, with `None`), the step is taken only
    /// when it does an event no earlier step did (`New`), and the model is
    /// not followed further: `Halt` in `event` tells `Report` to drop the
    /// state once it printed it.
    fn halt_unless(&mut self, go_on: Option<String>) {
        let ev = self.ev.clone();
        if self.observe {
            match &go_on {
                Some(c) => self.guard(format!("({c} \\/ {ev} # {{}})")),
                None => self.guard(format!("{ev} # {{}}")),
            }
            return;
        }
        // `ev` never holds `Halt`, so `go_on \/ ev # {}` is this, with
        // `go_on` evaluated once (a checker does not keep a `LET`'s value).
        let marked = match go_on {
            Some(c) => format!("IF {c} THEN {ev} ELSE {ev} \\cup {{Halt}}"),
            None => format!("{ev} \\cup {{Halt}}"),
        };
        self.ev = self.bind("ev", marked);
        self.guard(format!("{} # {{Halt}}", self.ev));
    }

    fn set_local(&mut self, updates: &[(String, String)]) {
        if updates.is_empty() {
            return;
        }
        let ex: Vec<String> = updates
            .iter()
            .map(|(f, v)| format!("!.{f} = {v}"))
            .collect();
        let l = self.bind("l", format!("[{} EXCEPT {}]", self.l, ex.join(", ")));
        self.l = l;
    }

    /// Row `r` of a row variable (the variable itself with one row).
    fn at(&self, var: &str, r: Option<&str>) -> String {
        match r {
            Some(r) if self.multi => format!("{var}[{r}]"),
            _ => var.to_owned(),
        }
    }

    /// A row variable with row `r` set to `value` (the value, with one row).
    fn put(&mut self, prefix: &str, var: &str, r: Option<&str>, value: &str) -> String {
        match r {
            Some(r) if self.multi => self.bind(prefix, format!("[{var} EXCEPT ![{r}] = {value}]")),
            _ => value.to_owned(),
        }
    }

    fn view_at(&self, model: &Model, r: Option<&str>) -> String {
        let st = self.at(&self.st, r);
        if model.has_tx {
            format!(
                "ViewOf({st}, {}, {}, me)",
                self.at(&self.cm, r),
                self.at(&self.rl, r)
            )
        } else {
            st
        }
    }

    /// The tracked fields of row `r` as this instance sees them.
    fn view_vals_at(&self, model: &Model, r: Option<&str>) -> String {
        let vs = self.at(&self.vals, r);
        if model.has_tx {
            format!(
                "ViewOf({vs}, {}, {}, me)",
                self.at(&self.cvals, r),
                self.at(&self.rl, r)
            )
        } else {
            vs
        }
    }

    /// The set a value nobody knows is in: numbers (`Values`) are `Nums`,
    /// with NaN, in a decimal model.
    fn dom<'d>(&self, dom: &'d str) -> &'d str {
        if dom == "Values" { self.nums } else { dom }
    }

    /// A value of the model, `dom` the set a value nobody knows is in.
    fn num_in(&mut self, e: &NExpr, dom: &str) -> String {
        match e {
            NExpr::Lit(n) => int(*n),
            NExpr::Input(f) => format!("{}.{f}", self.l),
            NExpr::BindNum { hit, value } => {
                // A read that did not find a row of the model says nothing.
                let any = self.choose("x", self.dom(dom));
                format!(
                    "(IF {l}.{hit} \\in {} THEN {any} ELSE {l}.{value})",
                    set(&[NO_ROW, UNKNOWN, FOUND]),
                    l = self.l
                )
            }
            NExpr::Any => self.choose("x", self.nums),
            NExpr::AnyId => self.choose("x", "Ids"),
            NExpr::Ref { func, of } => {
                let of = self.num_in(of, "Ids");
                format!("rf.f{func}[{of}]")
            }
            NExpr::Plus(ab) => {
                let (a, b) = (self.num_in(&ab[0], dom), self.num_in(&ab[1], dom));
                arith(self.nums, "+", &a, &b)
            }
            NExpr::Minus(ab) => {
                let (a, b) = (self.num_in(&ab[0], dom), self.num_in(&ab[1], dom));
                arith(self.nums, "-", &a, &b)
            }
        }
    }

    /// Picks any value of its domain for each of `fields` of the local record.
    fn choose_inputs(&mut self, proc: &Proc, fields: &[String]) {
        let updates: Vec<(String, String)> = fields
            .iter()
            .map(|f| {
                let kind = proc
                    .fields
                    .iter()
                    .find(|x| x.name == *f)
                    .map_or(FieldKind::Input, |x| x.kind);
                (f.clone(), self.choose("x", self.dom(domain_of(kind))))
            })
            .collect();
        self.set_local(&updates);
    }
}

/// `a + b` or `a - b`; in a decimal model, NaN when either is.
fn arith(nums: &str, op: &str, a: &str, b: &str) -> String {
    match (nums, op) {
        ("Nums", "+") => format!("DAdd({a}, {b})"),
        ("Nums", _) => format!("DSub({a}, {b})"),
        _ => format!("({a} {op} {b})"),
    }
}

/// A comparison in the code or the promise, as Decimal.js makes it: in a
/// decimal model, false when either side is NaN (`.eq` included).
fn js_cmp(nums: &str, a: &str, op: CmpOp, b: &str) -> String {
    if nums == "Nums" {
        format!("({a} # NaN /\\ {b} # NaN /\\ {a} {} {b})", op_text(op))
    } else {
        format!("{a} {} {b}", op_text(op))
    }
}

/// A comparison of a filter, as Postgres makes it on `numeric`: NaN equals
/// NaN and is greater than every other value.
fn sql_cmp(nums: &str, a: &str, op: CmpOp, b: &str) -> String {
    let plain = format!("{a} {} {b}", op_text(op));
    if nums != "Nums" {
        return plain;
    }
    match op {
        CmpOp::Eq | CmpOp::Ne => plain,
        CmpOp::Lt => format!("(IF {a} = NaN THEN FALSE ELSE IF {b} = NaN THEN TRUE ELSE {plain})"),
        CmpOp::Le => format!("(IF {b} = NaN THEN TRUE ELSE IF {a} = NaN THEN FALSE ELSE {plain})"),
        CmpOp::Gt => {
            format!("(IF {a} = NaN THEN {b} # NaN ELSE IF {b} = NaN THEN FALSE ELSE {plain})")
        }
        CmpOp::Ge => format!("(IF {a} = NaN THEN TRUE ELSE IF {b} = NaN THEN FALSE ELSE {plain})"),
    }
}

/// The domain a tracked field (index into `Model::tracked`) takes values in.
fn field_dom(model: &Model, i: usize) -> &'static str {
    if i >= model.nums.len() {
        "Ids"
    } else {
        "Values"
    }
}

/// A comparison of the model as a TLA+ expression, on the local record `l`.
fn cmp_text(left: &NExpr, op: CmpOp, right: &NExpr, l: &str, nums: &str) -> String {
    fn side(e: &NExpr, l: &str, nums: &str) -> String {
        match e {
            NExpr::Lit(n) => int(*n),
            NExpr::Input(f) | NExpr::BindNum { value: f, .. } => format!("{l}.{f}"),
            NExpr::Plus(ab) => arith(nums, "+", &side(&ab[0], l, nums), &side(&ab[1], l, nums)),
            NExpr::Minus(ab) => arith(nums, "-", &side(&ab[0], l, nums), &side(&ab[1], l, nums)),
            NExpr::Any | NExpr::AnyId | NExpr::Ref { .. } => {
                unreachable!("an unknown operand makes the test opaque")
            }
        }
    }
    js_cmp(nums, &side(left, l, nums), op, &side(right, l, nums))
}

/// The status fields of the reads a comparison uses.
fn hits<'e>(left: &'e NExpr, right: &'e NExpr) -> Vec<&'e str> {
    [left, right]
        .into_iter()
        .flat_map(NExpr::atoms)
        .filter_map(|e| match e {
            NExpr::BindNum { hit, .. } => Some(hit.as_str()),
            _ => None,
        })
        .collect()
}

fn can_be(cond: &PCond, value: bool, l: &str, nums: &str) -> String {
    match cond {
        PCond::Opaque => "TRUE".into(),
        // The level was brought to the clock of the test (see `Micro::Branch`).
        PCond::Elapsed { hit, level, need } => {
            let h = format!("{l}.{hit}");
            let passed = format!("{l}.{level} >= {need}");
            if value {
                // A read that found no row holds no stamp: long ago.
                format!("({h} \\in {} \\/ {passed})", set(&[UNKNOWN, NO_ROW]))
            } else {
                format!(
                    "({h} = {} \\/ ({h} # {} /\\ ~({passed})))",
                    string(UNKNOWN),
                    string(NO_ROW)
                )
            }
        }
        PCond::Status {
            field,
            negated,
            states,
        } => {
            let f = format!("{l}.{field}");
            let s = set(states);
            // `in` holds on a status in the set, fails on none, is unknown on other.
            if value != *negated {
                format!("({f} \\in {s} \\/ {f} \\in {})", set(&[UNKNOWN, FOUND]))
            } else {
                format!("{f} \\notin {s}")
            }
        }
        PCond::Outcome {
            field,
            negated,
            values,
        } => {
            let op = if value != *negated { "\\in" } else { "\\notin" };
            format!("{l}.{field} {op} {}", set(values))
        }
        PCond::Matched(field) => {
            let f = format!("{l}.{field}");
            if value {
                format!("{f} # {}", string(NO_ROW))
            } else {
                format!("{f} \\in {}", set(&[NO_ROW, UNKNOWN]))
            }
        }
        PCond::Cmp { left, op, right } => {
            // A field of a read that found no row makes the test false; one
            // of a row that may not be the tracked one says nothing.
            let c = cmp_text(left, *op, right, l, nums);
            let hits = hits(left, right);
            let other: Vec<String> = hits
                .iter()
                .map(|h| format!("{l}.{h} \\in {}", set(&[UNKNOWN, FOUND])))
                .collect();
            let none: Vec<String> = hits
                .iter()
                .map(|h| format!("{l}.{h} = {}", string(NO_ROW)))
                .collect();
            let mut parts = other;
            if value {
                let present: Vec<String> = none.iter().map(|n| format!("~({n})")).collect();
                let mut all = present;
                all.push(c);
                parts.push(format!("({})", all.join(" /\\ ")));
            } else {
                parts.extend(none);
                parts.push(format!("~({c})"));
            }
            format!("({})", parts.join(" \\/ "))
        }
        PCond::Not(c) => can_be(c, !value, l, nums),
        PCond::And(cs) | PCond::Or(cs) => {
            let all = matches!(cond, PCond::And(_)) == value;
            let parts: Vec<String> = cs.iter().map(|c| can_be(c, value, l, nums)).collect();
            if all {
                let parts: Vec<String> = parts.into_iter().filter(|p| p != "TRUE").collect();
                match parts.len() {
                    0 => "TRUE".into(),
                    1 => parts[0].clone(),
                    _ => format!("({})", parts.join(" /\\ ")),
                }
            } else if parts.iter().any(|p| p == "TRUE") {
                "TRUE".into()
            } else {
                format!("({})", parts.join(" \\/ "))
            }
        }
    }
}

fn has_field(proc: &Proc, name: &str) -> bool {
    proc.fields.iter().any(|f| f.name == name)
}

fn action_text(model: &Model, proc: &Proc, action: &Action, observe: bool) -> String {
    let stmt = &proc.stmts[action.stmt];
    let mut s = Ssa {
        born: "born".into(),
        given: "given".into(),
        st: "status".into(),
        vals: "vals".into(),
        cvals: "cvals".into(),
        cm: "committed".into(),
        rl: "rowLock".into(),
        adv: "adv".into(),
        vlk: "vlk".into(),
        atomic: "atomic".into(),
        l: "l0".into(),
        ev: "ev0".into(),
        lets: vec![("ev0".into(), "{}".into())],
        guards: Vec::new(),
        exists: Vec::new(),
        n: 0,
        multi: model.multi(),
        observe,
        nums: nums_set(model),
        seen: None,
        outcome: None,
        hd: "holder".into(),
        chd: "cholder".into(),
        fresh: BTreeSet::new(),
        cnt: "cnt".into(),
        msg: "msg".into(),
        msg_by: "msgBy".into(),
        mark: "mark".into(),
        mark_by: "markBy".into(),
    };
    let all_states = |list: &[String]| list.len() == model.states.len();
    for m in &action.micro {
        match m {
            Micro::Branch {
                cond,
                value,
                narrows,
                ..
            } => {
                waits(model, cond, &mut s);
                s.guard(can_be(cond, *value, &s.l, s.nums));
                if has_field(proc, KNOWN) {
                    for (field, states) in narrows {
                        let l = s.l.clone();
                        s.set_local(&[(
                            KNOWN.into(),
                            format!(
                                "IF {l}.{field} \\in {} THEN {l}.{KNOWN} ELSE {l}.{KNOWN} \\cap {}",
                                set(&[UNKNOWN, NO_ROW]),
                                set(states)
                            ),
                        )]);
                    }
                }
            }
            Micro::Pause => s.atomic = "NONE".into(),
            Micro::Choose { fields } => s.choose_inputs(proc, fields),
            Micro::Hear { field, from } => {
                let word = match from {
                    Heard::Callback { provider } => {
                        // An honest callback comes only after the provider
                        // acted, and says what it did.
                        let did = did_of(model, "did", provider);
                        s.guard(format!("{did} # {}", string(NOT_YET)));
                        did
                    }
                    Heard::Answer { provider } => {
                        let did = did_of(model, "did", provider);
                        s.choose(
                            "w",
                            &format!(
                                "(IF {did} = {} THEN {{{n}, {o}}} ELSE {{{did}, {n}, {o}}})",
                                string(NOT_YET),
                                n = string(NOTHING),
                                o = string(OTHER_OUTCOME)
                            ),
                        )
                    }
                    Heard::Any { values } => s.choose("w", &set(values)),
                    // A message about the tracked row a committed
                    // transaction wrote.
                    Heard::Delivered => {
                        let m = s.choose("m", "MsgSlots");
                        s.guard(format!("{}[{m}] = \"sent\"", s.msg));
                        m
                    }
                };
                s.set_local(&[(field.clone(), word)]);
            }
            Micro::TxEnd { atomic, commit } => {
                if !model.has_tx {
                    continue;
                }
                let (st, cm, rl) = (s.st.clone(), s.cm.clone(), s.rl.clone());
                let (vs, cvs) = (s.vals.clone(), s.cvals.clone());
                // Per row, with several rows.
                let each = |e: String| {
                    if model.multi() {
                        format!("[x \\in Rows |-> {e}]")
                    } else {
                        e
                    }
                };
                let x = |v: &str| {
                    if model.multi() {
                        format!("{v}[x]")
                    } else {
                        v.to_owned()
                    }
                };
                if *commit {
                    s.cm = s.bind(
                        "cm",
                        each(format!(
                            "IF {} = me THEN {} ELSE {}",
                            x(&rl),
                            x(&st),
                            x(&cm)
                        )),
                    );
                    if has_vals(model) {
                        s.cvals = s.bind(
                            "cv",
                            each(format!(
                                "IF {} = me THEN {} ELSE {}",
                                x(&rl),
                                x(&vs),
                                x(&cvs)
                            )),
                        );
                    }
                } else {
                    s.st = s.bind(
                        "st",
                        each(format!(
                            "IF {} = me THEN {} ELSE {}",
                            x(&rl),
                            x(&cm),
                            x(&st)
                        )),
                    );
                    if has_vals(model) {
                        s.vals = s.bind(
                            "vs",
                            each(format!(
                                "IF {} = me THEN {} ELSE {}",
                                x(&rl),
                                x(&cvs),
                                x(&vs)
                            )),
                        );
                    }
                }
                if model.lease.is_some() {
                    let (hd, chd) = (s.hd.clone(), s.chd.clone());
                    if *commit {
                        s.chd = s.bind("ch", format!("IF {rl} = me THEN {hd} ELSE {chd}"));
                    } else {
                        s.hd = s.bind("hd", format!("IF {rl} = me THEN {chd} ELSE {hd}"));
                    }
                }
                s.rl = s.bind(
                    "rl",
                    each(format!("IF {} = me THEN NONE ELSE {}", x(&rl), x(&rl))),
                );
                // The run's pending changes to related rows' numbers: added
                // to the row at a commit, forgotten either way.
                let deltas: Vec<(String, String)> = proc
                    .fields
                    .iter()
                    .filter(|f| f.kind == FieldKind::Delta)
                    .filter_map(|f| {
                        let n = model.nums.iter().find(|n| delta_field(n) == f.name)?;
                        Some((f.name.clone(), n.clone()))
                    })
                    .collect();
                if !deltas.is_empty() {
                    if *commit {
                        let at = string(&stmt.at.to_string());
                        let (vs, cvs) = (s.vals.clone(), s.cvals.clone());
                        let add = |base: &str| -> String {
                            let ex: Vec<String> = deltas
                                .iter()
                                .map(|(d, n)| {
                                    let sum = arith(
                                        s.nums,
                                        "+",
                                        &format!("{base}.{n}"),
                                        &format!("{}.{d}", s.l),
                                    );
                                    format!("!.{n} = {sum}")
                                })
                                .collect();
                            format!("[{base} EXCEPT {}]", ex.join(", "))
                        };
                        let (new_vs, new_cvs) = (add(&vs), add(&cvs));
                        s.vals = s.bind("vs", new_vs);
                        s.cvals = s.bind("cv", new_cvs);
                        for (_, n) in &deltas {
                            s.ev = s.bind(
                                "ev",
                                format!("{} \\cup BoundEv({}.{n}, {at})", s.ev, s.cvals),
                            );
                        }
                    }
                    let reset: Vec<(String, String)> = deltas
                        .iter()
                        .map(|(d, _)| (d.clone(), "0".into()))
                        .collect();
                    s.set_local(&reset);
                }
                if !model.keys.is_empty() {
                    let adv = s.adv.clone();
                    s.adv = s.bind("adv", format!("Release({adv}, me)"));
                }
                if !model.vlocks.is_empty() {
                    let vlk = s.vlk.clone();
                    s.vlk = s.bind("vlk", format!("ReleaseRows({vlk}, me)"));
                }
                tx_end_counts(model, proc, *commit, &mut s);
                if *atomic {
                    s.atomic = "NONE".into();
                }
            }
            Micro::IterStart {
                resets,
                choose,
                element,
            } => {
                let updates: Vec<(String, String)> = resets
                    .iter()
                    .filter_map(|r| {
                        proc.fields
                            .iter()
                            .find(|f| f.name == *r)
                            .map(|f| (r.clone(), default_of(f.kind)))
                    })
                    .collect();
                s.set_local(&updates);
                s.choose_inputs(proc, choose);
                if let Some((field, filter)) = element {
                    s.guard(format!("{}.{field} # {}", s.l, string(NO_ROW)));
                    if !all_states(filter) && has_field(proc, KNOWN) {
                        let l = s.l.clone();
                        s.set_local(&[(
                            KNOWN.into(),
                            format!("{l}.{KNOWN} \\cap {}", set(filter)),
                        )]);
                    }
                }
            }
            Micro::Run {
                stmt: run_stmt,
                outcome,
            } => run(model, proc, &proc.stmts[*run_stmt], *outcome, &mut s),
            Micro::Throw => {}
        }
    }
    // A run that ends while holding the lease leaves it to nobody alive.
    if model.lease.is_some() && action.to.is_none() {
        let hd = s.hd.clone();
        s.hd = s.bind("hd", format!("IF {hd} = me THEN GONE ELSE {hd}"));
        if model.has_tx {
            let chd = s.chd.clone();
            s.chd = s.bind("ch", format!("IF {chd} = me THEN GONE ELSE {chd}"));
        }
    }
    // A user promise is checked on the committed row, after the step.
    let mut hist_next = None;
    if model.promise.as_ref().is_some_and(|p| p.holds.is_some()) {
        let at = event_at(proc, stmt);
        let (cs0, cv0) = if model.has_tx {
            ("committed", "cvals")
        } else {
            ("status", "vals")
        };
        let (cs1, cv1) = if model.has_tx {
            (s.cm.clone(), s.cvals.clone())
        } else {
            (s.st.clone(), s.vals.clone())
        };
        // The history after the step: the committed row it leaves joins it.
        let h1 = if has_hist(model) {
            let h = s.bind("h", hist_after(model, "hist", &cs1, &cv1, &s.cnt.clone()));
            hist_next = Some(h.clone());
            h
        } else {
            String::new()
        };
        let before = row_args(model, cs0, cv0, "did", "hist", "cnt");
        let after = row_args(model, &cs1, &cv1, "did", &h1, &s.cnt);
        s.ev = s.bind(
            "ev",
            format!("{} \\cup PromEv({before}, {after}, {at})", s.ev),
        );
        if has_vals(model) && model.has_tx {
            // An uncommitted value that leaves the range cannot be followed to
            // its commit: if it breaks the promise, that counts as breaking it
            // here (the run may commit it as it is).
            let hu = if has_hist(model) {
                s.bind(
                    "h",
                    hist_after(
                        model,
                        "hist",
                        &s.st.clone(),
                        &s.vals.clone(),
                        &s.cnt.clone(),
                    ),
                )
            } else {
                String::new()
            };
            let uncommitted = row_args(
                model,
                &s.st.clone(),
                &s.vals.clone(),
                "did",
                &hu,
                &s.cnt.clone(),
            );
            s.ev = s.bind(
                "ev",
                format!(
                    "{ev} \\cup (IF InRange({vs}) THEN {{}} ELSE UncommittedEv({before}, {uncommitted}, {at}))",
                    ev = s.ev,
                    vs = s.vals,
                ),
            );
        }
    }
    if model.promise.is_some()
        && has_vals(model)
        && (model.refine || model.promise.as_ref().is_some_and(|p| p.holds.is_some()))
    {
        // A value outside the range ends the exploration here, once the
        // step has said what it broke.
        let mut ranges = vec![format!("InRange({})", s.vals)];
        if model.has_tx {
            ranges.push(format!("InRange({})", s.cvals));
        }
        let go_on = format!("({})", ranges.join(" /\\ "));
        if model.refine {
            // Refinements check INVARIANT / PROPERTY directly on the transition
            // rather than emitting events into `event'`, so we must NOT emit
            // `ev # {Halt}` as an action guard (that would silently disable
            // out-of-range transitions in `Next`). Instead we only tag `event'`
            // with `Halt` so `ACTION_CONSTRAINT AnabasisNoHalt` stops exploring
            // *after* invariants and `[][Abs!Next]_absVars` check the step.
            let ev = s.ev.clone();
            s.ev = s.bind(
                "ev",
                format!("IF {go_on} THEN {ev} ELSE {ev} \\cup {{Halt}}"),
            );
        } else {
            s.halt_unless(Some(go_on));
        }
    }
    // The end of the step: where the instance stops, and what it forgets.
    let stateless = proc_stateless(model, proc, observe);
    let single = single_active(model, observe);
    let var = proc_var(proc);
    let mut finals = Vec::new();
    if !stateless {
        let local = match action.to {
            None => idle_name(proc),
            Some(_) => {
                let mut ex = vec![format!("!.pc = {}", string(&pc_name(action.to)))];
                for r in &action.resets {
                    if let Some(f) = proc.fields.iter().find(|f| f.name == *r) {
                        ex.push(format!("!.{r} = {}", default_of(f.kind)));
                    }
                }
                format!("[{} EXCEPT {}]", s.l, ex.join(", "))
            }
        };
        if single {
            finals.push(format!("{var}' = {local}"));
        } else {
            finals.push(format!("{var}' = [{var} EXCEPT ![k] = {local}]"));
        }
    }
    finals.push(format!("status' = {}", s.st));
    if has_vals(model) {
        finals.push(format!("vals' = {}", s.vals));
    }
    if model.has_tx {
        finals.push(format!("committed' = {}", s.cm));
        finals.push(format!("rowLock' = {}", s.rl));
        if has_vals(model) {
            finals.push(format!("cvals' = {}", s.cvals));
        }
        if !model.keys.is_empty() {
            finals.push(format!("adv' = {}", s.adv));
        }
        if !model.vlocks.is_empty() {
            finals.push(format!("vlk' = {}", s.vlk));
        }
    }
    if !model.ref_fns.is_empty() {
        finals.push("rf' = rf".into());
    }
    if model.has_atomic {
        finals.push(format!("atomic' = {}", s.atomic));
    }
    if model.has_born {
        finals.push(format!("born' = {}", s.born));
    }
    if !model.set_later.is_empty() {
        finals.push(format!("given' = {}", s.given));
    }
    if model.lease.is_some() {
        finals.push(format!("holder' = {}", s.hd));
        if model.has_tx {
            finals.push(format!("cholder' = {}", s.chd));
        }
    }
    if has_did(model) {
        finals.push("did' = did".into());
    }
    if let Some(h) = hist_next {
        finals.push(format!("hist' = {h}"));
    }
    if has_cnt(model) {
        finals.push(format!("cnt' = {}", s.cnt));
    }
    if model.msgs > 0 {
        finals.push(format!("msg' = {}", s.msg));
        finals.push(format!("msgBy' = {}", s.msg_by));
    }
    if model.marks {
        finals.push(format!("mark' = {}", s.mark));
        finals.push(format!("markBy' = {}", s.mark_by));
    }
    if single {
        let next_active = if !stateless && action.to.is_some() {
            proc.pid
        } else {
            0
        };
        finals.push(format!("active' = {next_active}"));
    }
    // A step that stands for several havoc-only processes emits its compact
    // place token (`*<pid>.<stmt>`) in TLA+; `run::explore` expands it back to
    // every place when reading checker output so checker step cost stays O(1)
    // in the number of collapsed processes (#110).
    finals.push(format!("event' = {}", s.ev));
    if observe {
        let (v, n) = s
            .seen
            .clone()
            .unwrap_or_else(|| (string("-"), s.vals.clone()));
        let n = observed(model, &n).map_or(String::new(), |n| format!(", n |-> {n}"));
        finals.push(format!(
            "step' = [p |-> {}, k |-> k, a |-> {}, t |-> {}, s |-> {}, o |-> {}, v |-> {v}{n}]",
            proc.pid,
            action.id,
            string(describe_kind(&stmt.kind)),
            string(&stmt.key()),
            string(s.outcome.map_or("hit", outcome_tag)),
        ));
    } else {
        let k = if stateless || single {
            "1"
        } else if model.symmetry {
            "RunNo(k)"
        } else {
            "k"
        };
        finals.push(format!(
            "step' = [p |-> {}, k |-> {k}, a |-> {}]",
            proc.pid, action.id
        ));
    }
    let others: Vec<String> = model
        .procs
        .iter()
        .filter(|p| p.pid != proc.pid && !proc_stateless(model, p, observe))
        .map(proc_var)
        .collect();
    if !others.is_empty() {
        finals.push(format!("UNCHANGED <<{}>>", others.join(", ")));
    }

    let mut out = String::new();
    let _ = writeln!(
        out,
        "\\* {}: {} at {}",
        proc.id,
        describe_kind(&stmt.kind),
        stmt.at
    );
    if stateless || single {
        let _ = writeln!(out, "{} ==", action_name(proc, action));
        let _ = writeln!(out, "    LET me == <<{}, 1>>", proc.pid);
        let init_local = if stateless { idle_name(proc) } else { var };
        let _ = writeln!(out, "        l0 == {init_local}");
    } else {
        let _ = writeln!(out, "{}(k) ==", action_name(proc, action));
        let _ = writeln!(out, "    LET me == <<{}, k>>", proc.pid);
        let _ = writeln!(out, "        l0 == {var}[k]");
    }
    let mut outer = Vec::new();
    if single {
        if stateless || action.from.is_none() {
            outer.push("active = 0".into());
        } else {
            outer.push(format!("active = {}", proc.pid));
        }
    }
    if !stateless {
        outer.push(format!("l0.pc = {}", string(&pc_name(action.from))));
    }
    if model.has_atomic {
        outer.push("atomic \\in {NONE, me}".into());
    }
    let mut conj = s.guards.clone();
    conj.extend(finals);
    let inner_ind = if s.exists.is_empty() { 11 } else { 14 };
    let inner = block(&s.lets, &conj, inner_ind);
    let last = if s.exists.is_empty() {
        inner.trim_start().to_owned()
    } else {
        format!("\\E {} :\n{inner}", s.exists.join(", "))
    };
    outer.push(last);
    let _ = write!(out, "    IN  ");
    for (i, c) in outer.iter().enumerate() {
        if i > 0 {
            out.push_str("        ");
        }
        let _ = writeln!(out, "/\\ {c}");
    }
    out
}

/// `LET defs IN /\ conj...` at column `ind`.
fn block(lets: &[(String, String)], conj: &[String], ind: usize) -> String {
    let pad = " ".repeat(ind);
    let mut out = String::new();
    for (i, (name, expr)) in lets.iter().enumerate() {
        let lead = if i == 0 { "LET " } else { "    " };
        let _ = writeln!(out, "{pad}{lead}{name} == {expr}");
    }
    for (i, c) in conj.iter().enumerate() {
        let lead = if lets.is_empty() {
            ""
        } else if i == 0 {
            "IN  "
        } else {
            "    "
        };
        let _ = writeln!(out, "{pad}{lead}/\\ {c}");
    }
    out.trim_end().to_owned()
}

/// Where a step of `stmt` raises its events: its place, or, for a statement
/// that stands for several places ([`Stmt::places`]), a compact token that
/// [`super::run`] expands back to every place when reading checker output.
fn event_at(proc: &Proc, stmt: &super::model::Stmt) -> String {
    if stmt.places.is_empty() {
        return string(&stmt.at.to_string());
    }
    let i = proc
        .stmts
        .iter()
        .position(|s| std::ptr::eq(s, stmt))
        .expect("a statement of its process");
    string(&place_token(proc.pid, i))
}

/// The token of statement `i` of process `pid` that stands for several
/// places; no place is written like it.
pub(crate) fn place_token(pid: usize, i: usize) -> String {
    format!("*{pid}.{i}")
}

pub fn describe_kind(kind: &StmtKind) -> &'static str {
    match kind {
        StmtKind::Create { .. } => "create",
        StmtKind::Read { .. } => "read",
        StmtKind::ReadMany { .. } => "read_many",
        StmtKind::Write { .. } => "write",
        StmtKind::LockRow { .. } | StmtKind::LockVal { .. } => "row lock",
        StmtKind::LockKey { .. } => "advisory lock",
        StmtKind::Havoc | StmtKind::CountHavoc { .. } | StmtKind::MsgHavoc => "havoc",
        StmtKind::Commit { .. } => "commit",
        StmtKind::Child { .. } | StmtKind::Message => "create",
        StmtKind::Event { .. } => "call",
        StmtKind::Claim { .. } => "claim",
    }
}

/// Code the extractor cannot follow may leave a count at any value: the
/// promise may break here. Reported at once, instead of choosing every
/// value (a count per key would multiply the states by every function from
/// keys to counts), and not followed further: what comes after depends on
/// a value the model no longer knows.
fn count_lost(at: &str, s: &mut Ssa) {
    s.ev = s.bind(
        "ev",
        format!("{} \\cup {{Ev(\"promise\", {at}, \"-\", \"-\")}}", s.ev),
    );
    s.halt_unless(None);
}

/// The end of a transaction for the counts and the outbox: a commit counts
/// the rows the run created and sends its messages; a rollback forgets
/// both, and frees its markers.
fn tx_end_counts(model: &Model, proc: &Proc, commit: bool, s: &mut Ssa) {
    let mut zero = Vec::new();
    for (i, c) in model.counters.iter().enumerate() {
        let f = super::model::pend_field(i);
        if c.keyed || !has_field(proc, &f) {
            continue;
        }
        if commit {
            let cnt = s.cnt.clone();
            s.cnt = s.bind(
                "cn",
                format!(
                    "[{cnt} EXCEPT !.{c} = CMin(@ + {l}.{f}, {cap})]",
                    c = cnt_field(i),
                    l = s.l,
                    cap = model.cap
                ),
            );
        }
        zero.push((f, "0".to_owned()));
    }
    s.set_local(&zero);
    if model.msgs > 0 {
        let (msg, by) = (s.msg.clone(), s.msg_by.clone());
        let done = if commit { "\"sent\"" } else { "\"absent\"" };
        s.msg = s.bind(
            "ms",
            format!("[mi \\in MsgSlots |-> IF {by}[mi] = me THEN {done} ELSE {msg}[mi]]"),
        );
        s.msg_by = s.bind(
            "mb",
            format!("[mi \\in MsgSlots |-> IF {by}[mi] = me THEN NONE ELSE {by}[mi]]"),
        );
    }
    if model.marks {
        let (mark, by) = (s.mark.clone(), s.mark_by.clone());
        let done = if commit { "\"done\"" } else { "\"none\"" };
        s.mark = s.bind(
            "mk",
            format!("[mi \\in MsgSlots |-> IF {by}[mi] = me THEN {done} ELSE {mark}[mi]]"),
        );
        s.mark_by = s.bind(
            "kb",
            format!("[mi \\in MsgSlots |-> IF {by}[mi] = me THEN NONE ELSE {by}[mi]]"),
        );
    }
}

fn target(s: &mut Ssa, vals: &Vals, from: &str) -> String {
    match vals {
        Vals::One(v) => string(v),
        Vals::Any => s.choose("t", "States"),
        Vals::Set(v) => s.choose("t", &set(v)),
        Vals::Keep => from.to_owned(),
    }
}

/// Time passes between the statement of a step and a test of a wait: each
/// stamp level the test reads grows to the clock it reads. A stamp the read
/// of this same step took is the one the row it read still holds, which
/// grows with it; one read in an earlier step grows alone (the row may hold
/// another stamp by now).
fn waits(model: &Model, cond: &PCond, s: &mut Ssa) {
    fn levels<'c>(c: &'c PCond, out: &mut Vec<&'c str>) {
        match c {
            PCond::Elapsed { level, .. } => {
                if !out.contains(&level.as_str()) {
                    out.push(level);
                }
            }
            PCond::Not(c) => levels(c, out),
            PCond::And(cs) | PCond::Or(cs) => cs.iter().for_each(|c| levels(c, out)),
            _ => {}
        }
    }
    let Some(lease) = &model.lease else { return };
    let mut found = Vec::new();
    levels(cond, &mut found);
    let f = &model.nums[lease.field];
    for level in found {
        let old = format!("{}.{level}", s.l);
        let x = s.choose("x", "Values");
        s.guard(format!(
            "({x} = {old} \\/ ({old} < {x} /\\ {x} <= {}))",
            lease.max
        ));
        s.set_local(&[(level.to_owned(), x.clone())]);
        if s.fresh.contains(level) {
            let grow = |v: &str| format!("[{v} EXCEPT !.{f} = IF @ >= {x} THEN @ ELSE {x}]");
            if model.has_tx {
                // The read saw the committed row, unless this run holds it.
                let (vs, cvs, rl) = (s.vals.clone(), s.cvals.clone(), s.rl.clone());
                s.vals = s.bind(
                    "vs",
                    format!("IF {rl} \\in {{NONE, me}} THEN {} ELSE {vs}", grow(&vs)),
                );
                s.cvals = s.bind("cv", format!("IF {rl} = me THEN {cvs} ELSE {}", grow(&cvs)));
            } else {
                let vs = s.vals.clone();
                s.vals = s.bind("vs", grow(&vs));
            }
        }
    }
}

/// What a create or write that hit the row does to the lease: writing the
/// clock takes it, `null` frees it, anything else leaves it to some other run.
///
/// `any` is the holder an unreadable value leaves: any run, this one
/// included (an instant the extractor cannot read may be the clock).
fn take(model: &Model, proc: &Proc, stamp: Stamp, any: Option<&str>, in_tx: bool, s: &mut Ssa) {
    if model.lease.is_none() {
        return;
    }
    s.hd = match stamp {
        Stamp::Now => "me",
        Stamp::Null => "NONE",
        Stamp::Any => any.expect("a holder chosen for an unreadable value"),
    }
    .into();
    if !in_tx && model.has_tx {
        s.chd = s.hd.clone();
    }
    if has_field(proc, TOOK) {
        match stamp {
            Stamp::Now => s.set_local(&[(TOOK.into(), "TRUE".into())]),
            Stamp::Any => {
                let took = format!("{}.{TOOK} \\/ {} = me", s.l, s.hd);
                s.set_local(&[(TOOK.into(), took)]);
            }
            Stamp::Null => {}
        }
    }
}

/// Whether a write of `stamp` takes the lease for this run: the clock does,
/// an unreadable value does when the holder chosen for it is this run.
fn takes(model: &Model, stamp: Option<Stamp>, s: &mut Ssa) -> (Option<String>, Option<String>) {
    if model.lease.is_none() {
        return (None, None);
    }
    match stamp {
        Some(Stamp::Now) => (Some("TRUE".into()), None),
        Some(Stamp::Any) => {
            let h = s.choose("h", "{me, NONE, GONE}");
            (Some(format!("{h} = me")), Some(h))
        }
        _ => (None, None),
    }
}

/// The lease's events at a step that changes the row: `takes` says whether
/// it takes the lease, `old` is the level of the stamp it overwrites.
fn lease_events(model: &Model, proc: &Proc, takes: Option<&str>, old: &str, at: &str, s: &mut Ssa) {
    let Some(lease) = &model.lease else { return };
    let hd = s.hd.clone();
    let cond = match lease.kind {
        // Taking a lease another run holds and that has not run out.
        LeaseKind::AfterExpiry => takes.map(|t| {
            format!(
                "{t} /\\ {hd} \\notin {{NONE, me}} /\\ {old} < {}",
                lease.need
            )
        }),
        // Writing the row after another run took the lease.
        LeaseKind::Fenced if has_field(proc, TOOK) => Some(format!("{}.{TOOK} /\\ {hd} # me", s.l)),
        LeaseKind::Fenced => None,
    };
    if let Some(cond) = cond {
        s.ev = s.bind(
            "ev",
            format!(
                "{} \\cup (IF {cond} THEN {{Ev(\"promise\", {at}, \"-\", \"-\")}} ELSE {{}})",
                s.ev
            ),
        );
    }
}

/// The record of tracked fields after `updates` on `base`; each new number
/// outside the range records a `bound` event at `at`.
fn updated(
    model: &Model,
    s: &mut Ssa,
    base: &str,
    updates: &[(usize, String)],
    at: &str,
) -> String {
    if updates.is_empty() {
        return base.to_owned();
    }
    let fields = model.tracked();
    let mut ex = Vec::new();
    for (i, v) in updates {
        let n = s.bind("n", v.clone());
        if *i < model.nums.len() {
            s.ev = s.bind("ev", format!("{} \\cup BoundEv({n}, {at})", s.ev));
        }
        ex.push(format!("!.{} = {n}", fields[*i]));
    }
    s.bind("vs", format!("[{base} EXCEPT {}]", ex.join(", ")))
}

/// `r` and its view satisfy a statement's status filter and comparisons.
fn matches_at(
    model: &Model,
    s: &mut Ssa,
    r: Option<&str>,
    filter: &[String],
    matches: &[(usize, CmpOp, NExpr)],
) -> String {
    let mut parts = vec![format!("{} \\in {}", s.view_at(model, r), set(filter))];
    if !matches.is_empty() {
        let vv = s.view_vals_at(model, r);
        let fields = model.tracked();
        for (i, op, e) in matches {
            let rhs = s.num_in(e, field_dom(model, *i));
            parts.push(format!("{vv}.{} {} {rhs}", fields[*i], op_text(*op)));
        }
    }
    parts.join(" /\\ ")
}

/// The row a statement of a model of several rows acts on: the one its slot
/// field names, else any (`None` with one row).
fn row_of(model: &Model, s: &mut Ssa, slot: &Option<String>) -> Option<String> {
    if !model.multi() {
        return None;
    }
    Some(match slot {
        Some(f) => format!("{}.{f}", s.l),
        None => s.choose("r", "Slots"),
    })
}

fn run(model: &Model, proc: &Proc, stmt: &super::model::Stmt, outcome: Outcome, s: &mut Ssa) {
    let at = event_at(proc, stmt);
    let all = |list: &[String]| list.len() == model.states.len();
    let multi = model.multi();
    let fields = model.tracked();
    // A statement on the related row (`Model::parent`) acts on `par`.
    let par = stmt.parent.then(|| PAR.to_owned());
    // The row, for a statement on a named row that needs it created first.
    let mut named_row: Option<String> = par.clone();
    if stmt.needs_born && !stmt.parent {
        if multi {
            let slot = match &stmt.kind {
                StmtKind::Read { slot, .. }
                | StmtKind::Write { slot, .. }
                | StmtKind::LockRow { slot, .. }
                | StmtKind::LockKey { slot, .. } => slot.clone(),
                _ => None,
            };
            let r = row_of(model, s, &slot);
            if let Some(r) = &r {
                s.guard(s.at(&s.born, Some(r)));
            }
            named_row = r;
        } else {
            s.guard(s.born.clone());
        }
    }
    // A statement finds the row by a set-later field only once a write gave
    // the row a value in it; before that it can only miss.
    if let Some(i) = stmt.needs_set
        && matches!(outcome, Outcome::Hit | Outcome::Locked)
    {
        s.guard(format!("{} \\in {}", string(&model.set_later[i]), s.given));
    }
    if stmt.atomic {
        s.atomic = "me".into();
    }
    s.outcome = Some(outcome);
    match (&stmt.kind, outcome) {
        (
            StmtKind::Create {
                status,
                set,
                stamp,
                slot,
                ..
            },
            Outcome::Hit,
        ) => {
            // Several rows: any of them that is absent.
            let r = if par.is_some() {
                par.clone()
            } else if multi {
                Some(s.choose("r", "Slots"))
            } else {
                None
            };
            let r = r.as_deref();
            let v = s.view_at(model, r);
            s.guard(format!("{v} = {}", string(ABSENT)));
            if model.has_tx {
                s.guard(format!("{} = NONE", s.at(&s.rl, r)));
            }
            // The foreign key: a row of the entity is made only once its
            // related row exists for this transaction (Postgres waits for
            // one another transaction is making).
            if model.parent.is_some() && !stmt.parent {
                let p = s.view_at(model, Some(PAR));
                s.guard(format!("{p} # {}", string(ABSENT)));
            }
            let t = target(s, status, ABSENT);
            let (st, vals, cm, cvals, rl, born) = (
                s.st.clone(),
                s.vals.clone(),
                s.cm.clone(),
                s.cvals.clone(),
                s.rl.clone(),
                s.born.clone(),
            );
            s.st = s.put("st", &st, r, &t);
            let mut row_vals = s.at(&vals, r);
            if has_vals(model) {
                let updates: Vec<(usize, String)> = set
                    .iter()
                    .map(|(i, e)| (*i, s.num_in(e, field_dom(model, *i))))
                    .collect();
                let base = s.at(&vals, r);
                row_vals = updated(model, s, &base, &updates, &at);
                s.vals = s.put("vs", &vals, r, &row_vals);
            }
            if model.has_tx && stmt.in_tx {
                s.rl = s.put("rl", &rl, r, "me");
            } else if model.has_tx {
                s.cm = s.put("cm", &cm, r, &t);
                if has_vals(model) {
                    s.cvals = s.put("cv", &cvals, r, &row_vals);
                }
            }
            if model.has_born {
                s.born = s.put("born", &born, r, "TRUE");
            }
            if !model.set_later.is_empty() {
                // A create gives no set-later field a value.
                s.given = "{}".into();
            }
            if model.promise.is_none() {
                s.ev = s.bind("ev", format!("{} \\cup ReachEv({t})", s.ev));
            }
            if let Some(stamp) = stamp {
                let (_, any) = takes(model, Some(*stamp), s);
                take(
                    model,
                    proc,
                    *stamp,
                    any.as_deref(),
                    model.has_tx && stmt.in_tx,
                    s,
                );
            }
            if let (Some(f), Some(r)) = (slot, r) {
                s.set_local(&[(f.clone(), r.to_owned())]);
            }
            s.seen = Some((t, row_vals));
        }
        (
            StmtKind::Read {
                field,
                nums,
                filter,
                throws,
                slot,
                pick,
                matches,
                ..
            },
            Outcome::Hit,
        ) => {
            let r = match named_row.clone() {
                Some(r) => Some(r),
                None if *pick => Some(s.choose("r", "Slots")),
                None => row_of(model, s, slot),
            };
            let r = r.as_deref();
            let v = s.bind("v", s.view_at(model, r));
            let guard = matches_at(model, s, r, filter, matches);
            s.guard(guard);
            let mut updates = Vec::new();
            if let Some(f) = field {
                updates.push((f.clone(), v.clone()));
            }
            if *pick && let (Some(f), Some(r)) = (slot, r) {
                updates.push((f.clone(), r.to_owned()));
            }
            let seen_vals = if !nums.is_empty() || (s.observe && has_vals(model)) {
                let vv = s.bind("vv", s.view_vals_at(model, r));
                for (i, f) in nums {
                    // Related rows' numbers: with what the run's own
                    // transaction added and has not committed.
                    let d = delta_field(fields[*i]);
                    let val = if stmt.in_tx && has_field(proc, &d) {
                        arith(
                            s.nums,
                            "+",
                            &format!("{vv}.{}", fields[*i]),
                            &format!("{}.{d}", s.l),
                        )
                    } else {
                        format!("{vv}.{}", fields[*i])
                    };
                    updates.push((f.clone(), val));
                    s.fresh.insert(f.clone());
                }
                vv
            } else {
                s.vals.clone()
            };
            s.seen = Some((v.clone(), seen_vals));
            if *throws && !all(filter) && has_field(proc, KNOWN) {
                updates.push((
                    KNOWN.into(),
                    format!("{}.{KNOWN} \\cap {}", s.l, set(filter)),
                ));
            }
            s.set_local(&updates);
        }
        (StmtKind::Read { field, .. }, Outcome::Other) => {
            // A row none of the model's: its fields say nothing.
            s.seen = Some((string(FOUND), s.vals.clone()));
            if let Some(f) = field {
                s.set_local(&[(f.clone(), string(FOUND))]);
            }
        }
        (StmtKind::ReadMany { field, filter, .. }, Outcome::Hit) => {
            let r = if multi {
                Some(s.choose("r", "Slots"))
            } else {
                None
            };
            let v = s.bind("v", s.view_at(model, r.as_deref()));
            s.guard(format!("{v} \\in {}", set(filter)));
            let vv = if s.observe && has_vals(model) {
                s.bind("vv", s.view_vals_at(model, None))
            } else {
                s.vals.clone()
            };
            s.seen = Some((v.clone(), vv));
            if let Some(f) = field {
                s.set_local(&[(f.clone(), v)]);
            }
        }
        (
            StmtKind::Read {
                field,
                rewritten: true,
                ..
            },
            Outcome::Miss,
        ) => {
            // It names the row by id and keeps every filter: it finds
            // nothing only when the row is not there, and then the number
            // says nothing (a run that names a row that is not the tracked
            // one has no such statement).
            let v = s.view_at(model, None);
            s.guard(format!("{v} = {}", string(ABSENT)));
            s.seen = Some((string(NO_ROW), s.vals.clone()));
            if let Some(f) = field {
                s.set_local(&[(f.clone(), string(UNKNOWN))]);
            }
        }
        (
            StmtKind::Read {
                field,
                filter,
                matches,
                exact,
                ..
            },
            Outcome::Miss,
        ) => {
            if *exact && multi {
                // It finds nothing only when no row of the model matches.
                let one = matches_at(model, s, Some("x"), filter, matches);
                s.guard(format!("~(\\E x \\in Slots : {one})"));
            }
            s.seen = Some((string(NO_ROW), s.vals.clone()));
            if let Some(f) = field {
                s.set_local(&[(f.clone(), string(NO_ROW))]);
            }
        }
        (
            StmtKind::ReadMany {
                field,
                filter,
                exact,
            },
            Outcome::Miss,
        ) => {
            if *exact {
                // It leaves the tracked row out only when it does not match.
                let v = s.view_at(model, Some("x"));
                s.guard(format!("~(\\E x \\in Slots : {v} \\in {})", set(filter)));
            }
            s.seen = Some((string(NO_ROW), s.vals.clone()));
            if let Some(f) = field {
                s.set_local(&[(f.clone(), string(NO_ROW))]);
            }
        }
        (
            StmtKind::Write {
                rewritten: true,
                field,
                matches,
                set: changes,
                ..
            },
            Outcome::Hit,
        ) => {
            // A statement on related rows of an existing row: no lock on
            // the row; in a transaction, the run's own until it commits.
            let from = s.bind("v", s.view_at(model, None));
            s.guard(format!("{from} \\in States"));
            let vv = s.bind("vv", s.view_vals_at(model, None));
            for (i, op, e) in matches {
                let rhs = s.num_in(e, field_dom(model, *i));
                s.guard(format!("{vv}.{} {} {rhs}", fields[*i], op_text(*op)));
            }
            let mut local = Vec::new();
            if stmt.in_tx {
                for (i, u) in changes {
                    let e = s.num_in(u.expr(), field_dom(model, *i));
                    let d = delta_field(fields[*i]);
                    let v = match u {
                        NUpdate::Add(_) => arith(s.nums, "+", &format!("{}.{d}", s.l), &e),
                        NUpdate::Sub(_) => arith(s.nums, "-", &format!("{}.{d}", s.l), &e),
                        NUpdate::Set(_) => unreachable!("a pending change is an addition"),
                    };
                    local.push((d, v));
                }
                s.seen = Some((from.clone(), vv));
            } else {
                let mut updates = Vec::new();
                for (i, u) in changes {
                    let e = s.num_in(u.expr(), field_dom(model, *i));
                    let old = format!("{vv}.{}", fields[*i]);
                    let v = match u {
                        NUpdate::Set(_) => e,
                        NUpdate::Add(_) => arith(s.nums, "+", &old, &e),
                        NUpdate::Sub(_) => arith(s.nums, "-", &old, &e),
                    };
                    updates.push((*i, v));
                }
                // The same numbers on the row as every run sees it and as
                // committed: no transaction holds a change of them.
                let vals = s.vals.clone();
                let new = updated(model, s, &vals, &updates, &at);
                s.vals = new.clone();
                if model.has_tx {
                    let ex: Vec<String> = changes
                        .iter()
                        .map(|(i, _)| format!("!.{f} = {new}.{f}", f = fields[*i]))
                        .collect();
                    s.cvals = s.bind("cv", format!("[{} EXCEPT {}]", s.cvals, ex.join(", ")));
                }
                s.seen = Some((from.clone(), new));
            }
            if let Some(f) = field {
                local.push((f.clone(), from));
            }
            s.set_local(&local);
        }
        (
            StmtKind::Write {
                bulk: true,
                filter,
                same_as,
                matches,
                to,
                set: changes,
                sets,
                stamp,
                ..
            },
            Outcome::Hit,
        ) if multi => bulk_write(
            model,
            s,
            filter,
            matches,
            to,
            changes,
            &at,
            model.has_tx && stmt.in_tx,
        ),
        (
            StmtKind::Write {
                field,
                filter,
                matches,
                to,
                set: changes,
                slot,
                stamp,
                same_as,
                sets,
                ..
            },
            Outcome::Hit,
        ) => {
            let r = match named_row.clone() {
                Some(r) => Some(r),
                None => row_of(model, s, slot),
            };
            let r = r.as_deref();
            let from = s.bind("v", s.view_at(model, r));
            if model.has_tx {
                s.guard(format!("Free({}, me)", s.at(&s.rl, r)));
            }
            s.guard(format!("{from} \\in {}", set(filter)));
            if let Some(f) = same_as {
                // A compare-and-set: the status the read saw, when it saw
                // the tracked row.
                s.guard(format!(
                    "({l}.{f} \\notin States \\/ {from} = {l}.{f})",
                    l = s.l
                ));
            }
            if !sets.is_empty() {
                let fields: Vec<&String> = sets.iter().map(|i| &model.set_later[*i]).collect();
                s.given = s.bind("gv", format!("{} \\cup {}", s.given, set(&fields)));
            }
            let vv = if has_vals(model) {
                s.bind("vv", s.view_vals_at(model, r))
            } else {
                String::new()
            };
            for (i, op, e) in matches {
                let dom = field_dom(model, *i);
                let rhs = s.num_in(e, dom);
                let field = format!("{vv}.{}", fields[*i]);
                if dom == "Ids" {
                    s.guard(format!("{field} {} {rhs}", op_text(*op)));
                } else {
                    s.guard(sql_cmp(s.nums, &field, *op, &rhs));
                }
            }
            let t = target(s, to, &from);
            let (st, vals, cm, cvals, rl) = (
                s.st.clone(),
                s.vals.clone(),
                s.cm.clone(),
                s.cvals.clone(),
                s.rl.clone(),
            );
            s.st = s.put("st", &st, r, &t);
            let mut row_vals = s.at(&vals, r);
            let (taking, any) = takes(model, *stamp, s);
            if let Some(lease) = &model.lease {
                let old = format!("{vv}.{}", model.nums[lease.field]);
                lease_events(model, proc, taking.as_deref(), &old, &at, s);
            }
            if has_vals(model) {
                let mut updates = Vec::new();
                for (i, u) in changes {
                    let e = s.num_in(u.expr(), field_dom(model, *i));
                    let old = format!("{vv}.{}", fields[*i]);
                    let v = match u {
                        NUpdate::Set(_) => e,
                        NUpdate::Add(_) => arith(s.nums, "+", &old, &e),
                        NUpdate::Sub(_) => arith(s.nums, "-", &old, &e),
                    };
                    updates.push((*i, v));
                }
                row_vals = updated(model, s, &vv, &updates, &at);
                s.vals = s.put("vs", &vals, r, &row_vals);
            }
            if model.has_tx && stmt.in_tx {
                s.rl = s.put("rl", &rl, r, "me");
            } else if model.has_tx {
                s.cm = s.put("cm", &cm, r, &t);
                if has_vals(model) {
                    s.cvals = s.put("cv", &cvals, r, &row_vals);
                }
            }
            if let Some(stamp) = stamp {
                take(
                    model,
                    proc,
                    *stamp,
                    any.as_deref(),
                    model.has_tx && stmt.in_tx,
                    s,
                );
            }
            if model.promise.is_none() {
                let stale = if has_field(proc, KNOWN) {
                    format!("{from} \\notin {}.{KNOWN}", s.l)
                } else {
                    "FALSE".into()
                };
                s.ev = s.bind(
                    "ev",
                    format!(
                        "{} \\cup TransEv({from}, {t}, {at}, {stale}) \\cup ReachEv({t})",
                        s.ev
                    ),
                );
            }
            let mut updates = Vec::new();
            if has_field(proc, KNOWN) {
                let known = match to {
                    Vals::One(_) => format!("{{{t}}}"),
                    Vals::Set(v) => set(v),
                    Vals::Any | Vals::Keep => "States".into(),
                };
                updates.push((KNOWN.to_owned(), known));
            }
            s.seen = Some((t.clone(), row_vals));
            if let Some(f) = field {
                updates.push((f.clone(), t));
            }
            s.set_local(&updates);
        }
        (
            StmtKind::Write {
                field,
                bulk,
                rewritten,
                ..
            },
            Outcome::Miss,
        ) => {
            s.seen = Some((string(NO_ROW), s.vals.clone()));
            if let Some(f) = field {
                // The related row may be another row's, which the code's
                // statement matched.
                let v = if *bulk || *rewritten { UNKNOWN } else { NO_ROW };
                s.set_local(&[(f.clone(), string(v))]);
            }
        }
        (StmtKind::LockRow { slot, .. }, Outcome::Locked) => {
            let r = match named_row.clone() {
                Some(r) => Some(r),
                None => row_of(model, s, slot),
            };
            let r = r.as_deref();
            let v = s.view_at(model, r);
            s.guard(format!("{v} # {}", string(ABSENT)));
            // Outside a transaction a lock waits and holds nothing after its step.
            if model.has_tx {
                s.guard(format!("Free({}, me)", s.at(&s.rl, r)));
            }
            if model.has_tx && stmt.in_tx {
                let rl = s.rl.clone();
                s.rl = s.put("rl", &rl, r, "me");
            }
        }
        (StmtKind::LockRow { slot, .. }, Outcome::Miss) => {
            let r = match named_row.clone() {
                Some(r) => Some(r),
                None => row_of(model, s, slot),
            };
            let v = s.view_at(model, r.as_deref());
            s.guard(format!("{v} = {}", string(ABSENT)));
        }
        (StmtKind::LockKey { key, slot }, Outcome::Locked) => {
            // Outside a transaction a lock waits and holds nothing after its step.
            if model.has_tx {
                let f = key_field(*key);
                // A key naming a row of a model of several rows is one per row.
                let path = match slot {
                    Some(sf) if multi => {
                        let r = named_row.clone().unwrap_or_else(|| format!("{}.{sf}", s.l));
                        format!("{f}[{r}]")
                    }
                    _ => f,
                };
                s.guard(format!("{}.{path} \\in {{NONE, me}}", s.adv));
                if model.has_tx && stmt.in_tx {
                    s.adv = s.bind("adv", format!("[{} EXCEPT !.{path} = me]", s.adv));
                }
            }
        }
        (StmtKind::LockVal { family, value, .. }, Outcome::Locked) => {
            // Outside a transaction a lock is released at once.
            if stmt.in_tx && model.has_tx {
                let v = s.num_in(value, "Ids");
                let id = s.bind("id", v);
                s.guard(format!("{}.v{family}[{id}] \\in {{NONE, me}}", s.vlk));
                s.vlk = s.bind("vlk", format!("[{} EXCEPT !.v{family}[{id}] = me]", s.vlk));
            }
        }
        (StmtKind::LockVal { .. }, Outcome::Miss) => {}
        (StmtKind::Havoc, Outcome::Changed) => {
            if has_cnt(model) {
                count_lost(&at, s);
            }
            let r = if par.is_some() {
                par.clone()
            } else if multi {
                Some(s.choose("r", "Slots"))
            } else {
                None
            };
            let r = r.as_deref();
            // Code the extractor cannot follow may write any instant, the
            // clock included, and so take the lease for this run.
            let havoc_holder = match &model.lease {
                Some(lease) => {
                    let h = s.choose("h", "{me, NONE, GONE}");
                    let old = format!(
                        "{}.{}",
                        s.view_vals_at(model, None),
                        model.nums[lease.field]
                    );
                    lease_events(model, proc, Some(&format!("{h} = me")), &old, &at, s);
                    if has_field(proc, TOOK) {
                        let took = format!("{}.{TOOK} \\/ {h} = me", s.l);
                        s.set_local(&[(TOOK.into(), took)]);
                    }
                    Some(h)
                }
                None => None,
            };
            let states = if stmt.parent { "PStates" } else { "States" };
            let v = s.choose("t", &format!("{states} \\cup {{{}}}", string(ABSENT)));
            let nv = if has_vals(model) && stmt.parent {
                // The related row holds no numbers.
                s.at(&s.vals, r)
            } else if has_vals(model) {
                let fs: Vec<String> = model
                    .nums
                    .iter()
                    .map(|f| format!("{f} : {}", nums_set(model)))
                    .chain(model.refs.iter().map(|f| format!("{f} : Ids")))
                    .collect();
                s.choose("nv", &format!("[{}]", fs.join(", ")))
            } else {
                String::new()
            };
            let (st, vals, cm, cvals, rl) = (
                s.st.clone(),
                s.vals.clone(),
                s.cm.clone(),
                s.cvals.clone(),
                s.rl.clone(),
            );
            let from;
            if model.has_tx && stmt.in_tx {
                // Inside a transaction, unknown code may write through it or
                // through another connection that commits at once.
                let inner = s.choose("inner", "BOOLEAN");
                let (cmr, rlr) = (s.at(&cm, r), s.at(&rl, r));
                from = s.bind(
                    "v",
                    format!("IF {inner} THEN {} ELSE {cmr}", s.view_at(model, r)),
                );
                s.guard(format!("IF {inner} THEN Free({rlr}, me) ELSE {rlr} = NONE"));
                s.st = s.put("st", &st, r, &v);
                let c = s.bind("c", format!("IF {inner} THEN {cmr} ELSE {v}"));
                s.cm = s.put("cm", &cm, r, &c);
                if has_vals(model) {
                    let cvr = s.at(&cvals, r);
                    s.vals = s.put("vs", &vals, r, &nv);
                    let c = s.bind("c", format!("IF {inner} THEN {cvr} ELSE {nv}"));
                    s.cvals = s.put("cv", &cvals, r, &c);
                }
                let l = s.bind("lk", format!("IF {inner} THEN me ELSE {rlr}"));
                s.rl = s.put("rl", &rl, r, &l);
                if let Some(h) = &havoc_holder {
                    let chd = s.chd.clone();
                    s.hd = h.clone();
                    s.chd = s.bind("ch", format!("IF {inner} THEN {chd} ELSE {h}"));
                }
            } else {
                if let Some(h) = &havoc_holder {
                    s.hd = h.clone();
                    s.chd = h.clone();
                }
                if model.has_tx {
                    s.guard(format!("{} = NONE", s.at(&rl, r)));
                    s.cm = s.put("cm", &cm, r, &v);
                    if has_vals(model) {
                        s.cvals = s.put("cv", &cvals, r, &nv);
                    }
                }
                from = s.bind("v", s.at(&st, r));
                s.st = s.put("st", &st, r, &v);
                if has_vals(model) {
                    s.vals = s.put("vs", &vals, r, &nv);
                }
            }
            if model.has_born {
                let born = s.born.clone();
                let b = s.bind(
                    "b",
                    format!("{} \\/ {v} # {}", s.at(&born, r), string(ABSENT)),
                );
                s.born = s.put("born", &born, r, &b);
            }
            if model.promise.is_none() {
                s.ev = s.bind(
                    "ev",
                    format!(
                        "{} \\cup TransEv({from}, {v}, {at}, TRUE) \\cup ReachEv({v})",
                        s.ev
                    ),
                );
            }
            if has_field(proc, KNOWN) {
                s.set_local(&[(KNOWN.into(), "States".into())]);
            }
            let nv = if has_vals(model) { nv } else { s.vals.clone() };
            s.seen = Some((v, nv));
        }
        (StmtKind::Create { .. }, Outcome::Miss) | (StmtKind::Commit { .. }, Outcome::Hit) => {}
        (StmtKind::Child { counter }, Outcome::Hit) => {
            // The row's foreign key names the tracked row, which must exist.
            s.guard(format!("{} # {}", s.view_at(model, None), string(ABSENT)));
            let f = super::model::pend_field(*counter);
            if stmt.in_tx && has_field(proc, &f) {
                let l = s.l.clone();
                s.set_local(&[(f.clone(), format!("CMin({l}.{f} + 1, {})", model.cap))]);
            } else {
                let cnt = s.cnt.clone();
                s.cnt = s.bind(
                    "cn",
                    format!(
                        "[{cnt} EXCEPT !.{} = CMin(@ + 1, {})]",
                        cnt_field(*counter),
                        model.cap
                    ),
                );
            }
        }
        (StmtKind::Event { counter, key }, Outcome::Hit) => {
            let cnt = s.cnt.clone();
            let c = cnt_field(*counter);
            let next = match key {
                Some(e) => {
                    let k = s.num_in(e, "Values");
                    let k = s.bind("ck", k);
                    format!(
                        "IF {k} \\in DOMAIN {cnt}.{c} THEN [{cnt} EXCEPT !.{c}[{k}] = CMin(@ + 1, {cap})] ELSE {cnt}",
                        cap = model.cap
                    )
                }
                None => format!("[{cnt} EXCEPT !.{c} = CMin(@ + 1, {})]", model.cap),
            };
            s.cnt = s.bind("cn", next);
        }
        (StmtKind::Message, Outcome::Hit) => {
            // A free slot; with none left, the step says so and the model is
            // not followed further (the bound on messages is the instance
            // bound).
            let (msg, by) = (s.msg.clone(), s.msg_by.clone());
            // Chosen before the step's definitions: written on the variable
            // itself, which no earlier statement of the step changed.
            let free = format!("{{mi \\in MsgSlots : {msg}[mi] = \"absent\"}}");
            let k = s.choose("mk", &format!("(IF {free} = {{}} THEN {{0}} ELSE {free})"));
            s.ev = s.bind(
                "ev",
                format!(
                    "{} \\cup (IF {k} = 0 THEN {{Ev(\"bound\", {at}, \"messages\", \"-\")}} ELSE {{}})",
                    s.ev
                ),
            );
            s.halt_unless(Some(format!("{k} # 0")));
            let (state, owner) = if stmt.in_tx {
                ("\"pending\"", "me")
            } else {
                ("\"sent\"", "NONE")
            };
            s.msg = s.bind(
                "ms",
                format!("IF {k} = 0 THEN {msg} ELSE [{msg} EXCEPT ![{k}] = {state}]"),
            );
            s.msg_by = s.bind(
                "mb",
                format!("IF {k} = 0 THEN {by} ELSE [{by} EXCEPT ![{k}] = {owner}]"),
            );
        }
        (StmtKind::Claim { field }, outcome) => {
            let k = format!("{}.{DELIVERED}", s.l);
            let (mark, by) = (s.mark.clone(), s.mark_by.clone());
            if outcome == Outcome::Hit {
                s.guard(format!("{mark}[{k}] = \"none\""));
                let (state, owner) = if stmt.in_tx {
                    ("\"held\"", "me")
                } else {
                    ("\"done\"", "NONE")
                };
                s.mark = s.bind("mk", format!("[{mark} EXCEPT ![{k}] = {state}]"));
                s.mark_by = s.bind("kb", format!("[{by} EXCEPT ![{k}] = {owner}]"));
            } else {
                // Another run's committed insert, or this run's own: nothing
                // inserted. An uncommitted one of another run makes it wait.
                s.guard(format!("({mark}[{k}] = \"done\" \\/ {by}[{k}] = me)"));
            }
            if let Some(f) = field {
                let v = if outcome == Outcome::Hit {
                    PRESENT
                } else {
                    NO_ROW
                };
                s.set_local(&[(f.clone(), string(v))]);
            }
        }
        (StmtKind::CountHavoc { .. }, Outcome::Changed) => count_lost(&at, s),
        (StmtKind::MsgHavoc, Outcome::Changed) => {
            let msg = s.msg.clone();
            let any = s.choose("mh", "[MsgSlots -> {\"absent\", \"sent\"}]");
            // New rows may appear; a message already sent stays deliverable
            // (the broker may hold it), and a pending one is its run's.
            s.msg = s.bind(
                "ms",
                format!(
                    "[mi \\in MsgSlots |-> IF {msg}[mi] = \"absent\" THEN {any}[mi] ELSE {msg}[mi]]"
                ),
            );
        }
        (kind, outcome) => unreachable!("{kind:?} has no outcome {outcome:?}"),
    }
}

/// A write of no one row, with several rows: it changes every row of some
/// set of them, each of which it matches.
#[allow(clippy::too_many_arguments)]
fn bulk_write(
    model: &Model,
    s: &mut Ssa,
    filter: &[String],
    matches: &[(usize, CmpOp, NExpr)],
    to: &Vals,
    changes: &[(usize, NUpdate)],
    at: &str,
    in_tx: bool,
) {
    let hit = s.choose("w", "SUBSET Slots");
    s.guard(format!("{hit} # {{}}"));
    let one = matches_at(model, s, Some("x"), filter, matches);
    s.guard(format!("\\A x \\in {hit} : {one}"));
    if model.has_tx {
        s.guard(format!("\\A x \\in {hit} : Free({}[x], me)", s.rl));
    }
    let fields = model.tracked();
    let t = match to {
        Vals::One(v) => string(v),
        Vals::Any => s.choose("t", "[Slots -> States]") + "[x]",
        Vals::Set(v) => s.choose("t", &format!("[Slots -> {}]", set(v))) + "[x]",
        Vals::Keep => s.view_at(model, Some("x")),
    };
    let new_st = format!(
        "[x \\in Rows |-> IF x \\in {hit} THEN {t} ELSE {}[x]]",
        s.st
    );
    s.st = s.bind("st", new_st);
    if has_vals(model) && !changes.is_empty() {
        let vv = s.view_vals_at(model, Some("x"));
        let mut ex = Vec::new();
        for (i, u) in changes {
            // A value nobody knows may differ from row to row.
            let e = match u.expr() {
                NExpr::Any | NExpr::AnyId => {
                    let f = s.choose("x", &format!("[Slots -> {}]", field_dom(model, *i)));
                    format!("{f}[x]")
                }
                other => s.num_in(other, field_dom(model, *i)),
            };
            let old = format!("{vv}.{}", fields[*i]);
            let v = match u {
                NUpdate::Set(_) => e,
                NUpdate::Add(_) => arith(s.nums, "+", &old, &e),
                NUpdate::Sub(_) => arith(s.nums, "-", &old, &e),
            };
            if *i < model.nums.len() {
                // A number leaving the range is followed no further.
                s.ev = s.bind(
                    "ev",
                    format!("{} \\cup UNION {{BoundEv({v}, {at}) : x \\in {hit}}}", s.ev),
                );
            }
            ex.push(format!("!.{} = {v}", fields[*i]));
        }
        s.vals = s.bind(
            "vs",
            format!(
                "[x \\in Rows |-> IF x \\in {hit} THEN [{vv} EXCEPT {}] ELSE {}[x]]",
                ex.join(", "),
                s.vals
            ),
        );
    }
    if in_tx {
        s.rl = s.bind(
            "rl",
            format!("[x \\in Rows |-> IF x \\in {hit} THEN me ELSE {}[x]]", s.rl),
        );
    } else if model.has_tx {
        // Only the rows it wrote commit: another row may hold another
        // transaction's uncommitted write.
        let (st, cm) = (s.st.clone(), s.cm.clone());
        s.cm = s.bind(
            "cm",
            format!("[x \\in Rows |-> IF x \\in {hit} THEN {st}[x] ELSE {cm}[x]]"),
        );
        if has_vals(model) {
            let (vs, cvs) = (s.vals.clone(), s.cvals.clone());
            s.cvals = s.bind(
                "cv",
                format!("[x \\in Rows |-> IF x \\in {hit} THEN {vs}[x] ELSE {cvs}[x]]"),
            );
        }
    }
    s.seen = Some((string(UNKNOWN), s.vals.clone()));
}
