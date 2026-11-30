//! The model of one entity as a TLA+ module and its `.cfg`.
//!
//! Every action is one database statement of one process instance, with the
//! local steps that follow it folded in. Inside an action, each step of the
//! path rebinds the values it changes (`LET l2 == [l1 EXCEPT ...]`), so the
//! action reads top to bottom like the code it came from.
//!
//! The promises are not TLA+ properties. A step that does something new (a
//! transition that breaks a promise, a status reached for the first time, a
//! first way out of a status) records it in `event`, and the only invariant is
//! `event = {}`. Each run of the checker stops at the first new event; the
//! driver adds it to `Seen` (a module of its own) and runs again until a run
//! finds nothing new. See `docs/model.md`.

use std::fmt::Write as _;

use super::model::{
    ABSENT, Action, FieldKind, KNOWN, Micro, Model, NO_ROW, Outcome, PCond, Proc, StmtKind,
    UNKNOWN, Vals,
};

pub const INVARIANT: &str = "NoEvent";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EventKind {
    Terminal,
    Stale,
    Table,
    Reach,
    Exit,
}

impl EventKind {
    pub fn tag(self) -> &'static str {
        match self {
            EventKind::Terminal => "terminal",
            EventKind::Stale => "stale",
            EventKind::Table => "table",
            EventKind::Reach => "reach",
            EventKind::Exit => "exit",
        }
    }

    pub fn from_tag(tag: &str) -> Option<EventKind> {
        Some(match tag {
            "terminal" => EventKind::Terminal,
            "stale" => EventKind::Stale,
            "table" => EventKind::Table,
            "reach" => EventKind::Reach,
            "exit" => EventKind::Exit,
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
    format!("Anabasis_{}", ident(&model.entity))
}

pub fn seen_module_name(model: &Model) -> String {
    format!("{}_Seen", module_name(model))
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

pub fn cfg() -> String {
    format!("SPECIFICATION Spec\nINVARIANT {INVARIANT}\nVIEW Fingerprint\nCHECK_DEADLOCK FALSE\n")
}

pub fn seen_module(model: &Model, events: &[Event]) -> String {
    let items: Vec<String> = events
        .iter()
        .map(|e| {
            format!(
                "[k |-> {}, at |-> {}, from |-> {}, to |-> {}]",
                string(e.kind.tag()),
                string(&e.at),
                string(&e.from),
                string(&e.to)
            )
        })
        .collect();
    let body = if items.is_empty() {
        "{}".to_owned()
    } else {
        format!("{{\n    {}\n  }}", items.join(",\n    "))
    };
    format!(
        "---- MODULE {} ----\n\\* What earlier runs of the checker found. Rewritten before every run.\nSeen == {body}\n====\n",
        seen_module_name(model)
    )
}

fn shared_vars(model: &Model) -> Vec<&'static str> {
    let mut vars = vec!["status"];
    if model.has_tx {
        vars.extend(["committed", "rowLock"]);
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
    vars.push("event");
    vars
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

pub fn spec(model: &Model) -> String {
    let mut out = String::new();
    let name = module_name(model);
    let _ = writeln!(out, "---- MODULE {name} ----");
    let _ = writeln!(out, "EXTENDS {}", seen_module_name(model));
    let _ = writeln!(
        out,
        "\\* Generated by anabasis from the IR: one {} row, {} concurrent run(s) of each process.",
        model.entity, model.instances
    );
    for proc in &model.procs {
        let _ = writeln!(out, "\\* {}: {}", proc_var(proc), proc.id);
    }
    out.push('\n');
    let _ = writeln!(out, "States == {}", set(&model.states));
    let terminal: Vec<&String> = model.terminal.iter().collect();
    let _ = writeln!(out, "Terminal == {}", set(&terminal));
    let _ = writeln!(out, "NONE == <<0, 0>>");
    let runs: Vec<String> = (1..=model.instances).map(|i| i.to_string()).collect();
    let _ = writeln!(out, "Runs == {{{}}}", runs.join(", "));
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
    let mut vars: Vec<String> = shared_vars(model).iter().map(|s| s.to_string()).collect();
    vars.push("step".into());
    vars.extend(model.procs.iter().map(proc_var));
    let _ = writeln!(out, "VARIABLES {}", vars.join(", "));
    let _ = writeln!(out, "vars == <<{}>>", vars.join(", "));
    let fingerprint: Vec<&String> = vars.iter().filter(|v| *v != "step").collect();
    let fingerprint: Vec<&str> = fingerprint.iter().map(|s| s.as_str()).collect();
    let _ = writeln!(
        out,
        "\\* Every variable but `step`, which only says which action ran.\nFingerprint == <<{}>>",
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
                    format!("{f} |-> IF held.{f} = me THEN NONE ELSE held.{f}")
                })
                .collect();
            let _ = writeln!(out, "Release(held, me) == [{}]", fields.join(", "));
        }
    }
    let _ = writeln!(
        out,
        "Ev(k, at, from, to) == [k |-> k, at |-> at, from |-> from, to |-> to]\nNew(e) == IF e \\in Seen THEN {{}} ELSE {{e}}"
    );
    let mut trans = vec![
        "(IF from \\in Terminal THEN New(Ev(\"terminal\", at, from, to)) ELSE {})".to_owned(),
        "(IF stale THEN New(Ev(\"stale\", at, from, to)) ELSE {})".to_owned(),
    ];
    for i in 0..model.tables.len() {
        trans.push(format!(
            "(IF from \\notin Pred{i}[to] THEN New(Ev(\"table\", at, from, to)) ELSE {{}})"
        ));
    }
    trans.push("New(Ev(\"exit\", \"-\", from, \"-\"))".to_owned());
    let _ = writeln!(
        out,
        "\\* A write from `from` to `to` at `at`: the promises it breaks, and the first way out of `from`.\nTransEv(from, to, at, stale) ==\n    IF from \\in States /\\ to \\in States /\\ from # to\n    THEN {}\n    ELSE {{}}",
        trans.join("\n         \\cup ")
    );
    let _ = writeln!(
        out,
        "ReachEv(to) == IF to \\in States THEN New(Ev(\"reach\", \"-\", \"-\", to)) ELSE {{}}"
    );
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
    let mut init = Vec::new();
    if model.starts_absent {
        init.push(format!("status = {}", string(ABSENT)));
    } else {
        init.push("status \\in States".to_owned());
    }
    if model.has_tx {
        init.push("committed = status".into());
        init.push("rowLock = NONE".into());
        if !model.keys.is_empty() {
            let f: Vec<String> = (0..model.keys.len())
                .map(|k| format!("{} |-> NONE", key_field(k)))
                .collect();
            init.push(format!("adv = [{}]", f.join(", ")));
        }
    }
    if model.has_atomic {
        init.push("atomic = NONE".into());
    }
    if model.has_born {
        // Whether a create of the row has run: only then can anyone know an
        // id made at creation.
        init.push(format!(
            "born = {}",
            if model.starts_absent { "FALSE" } else { "TRUE" }
        ));
    }
    init.push("event = {}".into());
    init.push("step = [p |-> 0, k |-> 0, a |-> 0]".into());
    for proc in &model.procs {
        init.push(format!(
            "{} = [i \\in Runs |-> {}]",
            proc_var(proc),
            idle_name(proc)
        ));
    }
    let _ = writeln!(out, "Init ==\n{}", bullets(&init, 4, "/\\"));
    out.push('\n');
    let mut names = Vec::new();
    for proc in &model.procs {
        for action in &proc.actions {
            out.push_str(&action_text(model, proc, action));
            out.push('\n');
            names.push(format!("{}(k)", action_name(proc, action)));
        }
    }
    if names.is_empty() {
        let _ = writeln!(out, "Next == FALSE");
    } else {
        let _ = writeln!(
            out,
            "Next ==\n    \\E k \\in Runs :\n{}",
            bullets(&names, 8, "\\/")
        );
    }
    let _ = writeln!(out, "\nSpec == Init /\\ [][Next]_vars");
    let _ = writeln!(out, "{INVARIANT} == event = {{}}");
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

/// The values an action rebinds as it goes.
struct Ssa {
    born: String,
    st: String,
    cm: String,
    rl: String,
    adv: String,
    atomic: String,
    l: String,
    ev: String,
    lets: Vec<(String, String)>,
    guards: Vec<String>,
    exists: Vec<String>,
    n: usize,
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

    fn view(&self, model: &Model) -> String {
        if model.has_tx {
            format!("ViewOf({}, {}, {}, me)", self.st, self.cm, self.rl)
        } else {
            self.st.clone()
        }
    }
}

fn can_be(cond: &PCond, value: bool, l: &str) -> String {
    match cond {
        PCond::Opaque => "TRUE".into(),
        PCond::Status {
            field,
            negated,
            states,
        } => {
            let f = format!("{l}.{field}");
            let s = set(states);
            // `in` holds on a status in the set, fails on none, is unknown on other.
            if value != *negated {
                format!("({f} \\in {s} \\/ {f} = {})", string(UNKNOWN))
            } else {
                format!("{f} \\notin {s}")
            }
        }
        PCond::Matched(field) => {
            let f = format!("{l}.{field}");
            if value {
                format!("{f} # {}", string(NO_ROW))
            } else {
                format!("{f} \\in {}", set(&[NO_ROW, UNKNOWN]))
            }
        }
        PCond::Not(c) => can_be(c, !value, l),
        PCond::And(cs) | PCond::Or(cs) => {
            let all = matches!(cond, PCond::And(_)) == value;
            let parts: Vec<String> = cs.iter().map(|c| can_be(c, value, l)).collect();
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

fn action_text(model: &Model, proc: &Proc, action: &Action) -> String {
    let stmt = &proc.stmts[action.stmt];
    let mut s = Ssa {
        born: "born".into(),
        st: "status".into(),
        cm: "committed".into(),
        rl: "rowLock".into(),
        adv: "adv".into(),
        atomic: "atomic".into(),
        l: "l0".into(),
        ev: "ev0".into(),
        lets: vec![("ev0".into(), "{}".into())],
        guards: Vec::new(),
        exists: Vec::new(),
        n: 0,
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
                s.guard(can_be(cond, *value, &s.l));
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
            // A serializable transaction becomes atomic at its first
            // statement (in `run`), not before.
            Micro::TxBegin { .. } => {}
            Micro::TxEnd { atomic, commit } => {
                let (st, cm, rl) = (s.st.clone(), s.cm.clone(), s.rl.clone());
                if *commit {
                    s.cm = s.bind("cm", format!("IF {rl} = me THEN {st} ELSE {cm}"));
                } else {
                    s.st = s.bind("st", format!("IF {rl} = me THEN {cm} ELSE {st}"));
                }
                s.rl = s.bind("rl", format!("IF {rl} = me THEN NONE ELSE {rl}"));
                if !model.keys.is_empty() {
                    let adv = s.adv.clone();
                    s.adv = s.bind("adv", format!("Release({adv}, me)"));
                }
                if *atomic {
                    s.atomic = "NONE".into();
                }
            }
            Micro::IterStart { resets, element } => {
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
            Micro::Run { outcome, .. } => run(model, proc, stmt, *outcome, &mut s),
            Micro::Throw => {}
        }
    }
    // The end of the step: where the instance stops, and what it forgets.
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
    let var = proc_var(proc);
    let mut finals = vec![format!("{var}' = [{var} EXCEPT ![k] = {local}]")];
    finals.push(format!("status' = {}", s.st));
    if model.has_tx {
        finals.push(format!("committed' = {}", s.cm));
        finals.push(format!("rowLock' = {}", s.rl));
        if !model.keys.is_empty() {
            finals.push(format!("adv' = {}", s.adv));
        }
    }
    if model.has_atomic {
        finals.push(format!("atomic' = {}", s.atomic));
    }
    if model.has_born {
        finals.push(format!("born' = {}", s.born));
    }
    finals.push(format!("event' = {}", s.ev));
    finals.push(format!(
        "step' = [p |-> {}, k |-> k, a |-> {}]",
        proc.pid, action.id
    ));
    let others: Vec<String> = model
        .procs
        .iter()
        .filter(|p| p.pid != proc.pid)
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
    let _ = writeln!(out, "{}(k) ==", action_name(proc, action));
    let _ = writeln!(out, "    LET me == <<{}, k>>", proc.pid);
    let _ = writeln!(out, "        l0 == {var}[k]");
    let mut outer = vec![format!("l0.pc = {}", string(&pc_name(action.from)))];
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

fn describe_kind(kind: &StmtKind) -> &'static str {
    match kind {
        StmtKind::Create { .. } => "create",
        StmtKind::Read { .. } => "read",
        StmtKind::ReadMany { .. } => "read_many",
        StmtKind::Write { .. } => "write",
        StmtKind::LockRow => "row lock",
        StmtKind::LockKey { .. } => "advisory lock",
        StmtKind::Havoc => "havoc",
        StmtKind::Commit => "commit",
    }
}

fn target(s: &mut Ssa, vals: &Vals) -> String {
    match vals {
        Vals::One(v) => string(v),
        Vals::Any => s.choose("t", "States"),
    }
}

fn run(model: &Model, proc: &Proc, stmt: &super::model::Stmt, outcome: Outcome, s: &mut Ssa) {
    let at = string(&stmt.at.to_string());
    let all = |list: &[String]| list.len() == model.states.len();
    if stmt.needs_born {
        s.guard(s.born.clone());
    }
    if stmt.atomic {
        s.atomic = "me".into();
    }
    match (&stmt.kind, outcome) {
        (StmtKind::Create { status }, Outcome::Hit) => {
            let v = s.view(model);
            s.guard(format!("{v} = {}", string(ABSENT)));
            if model.has_tx {
                s.guard(format!("{} = NONE", s.rl));
            }
            let t = target(s, status);
            s.st = t.clone();
            if stmt.in_tx {
                s.rl = "me".into();
            } else if model.has_tx {
                s.cm = t.clone();
            }
            s.born = "TRUE".into();
            s.ev = s.bind("ev", format!("{} \\cup ReachEv({t})", s.ev));
        }
        (
            StmtKind::Read {
                field,
                filter,
                throws,
            },
            Outcome::Hit,
        ) => {
            let v = s.bind("v", s.view(model));
            s.guard(format!("{v} \\in {}", set(filter)));
            let mut updates = Vec::new();
            if let Some(f) = field {
                updates.push((f.clone(), v.clone()));
            }
            if *throws && !all(filter) && has_field(proc, KNOWN) {
                updates.push((
                    KNOWN.into(),
                    format!("{}.{KNOWN} \\cap {}", s.l, set(filter)),
                ));
            }
            s.set_local(&updates);
        }
        (StmtKind::ReadMany { field, filter }, Outcome::Hit) => {
            let v = s.bind("v", s.view(model));
            s.guard(format!("{v} \\in {}", set(filter)));
            if let Some(f) = field {
                s.set_local(&[(f.clone(), v)]);
            }
        }
        (StmtKind::Read { field, .. } | StmtKind::ReadMany { field, .. }, Outcome::Miss) => {
            if let Some(f) = field {
                s.set_local(&[(f.clone(), string(NO_ROW))]);
            }
        }
        (
            StmtKind::Write {
                field, filter, to, ..
            },
            Outcome::Hit,
        ) => {
            let from = s.bind("v", s.view(model));
            if model.has_tx {
                s.guard(format!("Free({}, me)", s.rl));
            }
            s.guard(format!("{from} \\in {}", set(filter)));
            let t = target(s, to);
            s.st = t.clone();
            if stmt.in_tx {
                s.rl = "me".into();
            } else if model.has_tx {
                s.cm = t.clone();
            }
            let stale = format!("{from} \\notin {}.{KNOWN}", s.l);
            s.ev = s.bind(
                "ev",
                format!(
                    "{} \\cup TransEv({from}, {t}, {at}, {stale}) \\cup ReachEv({t})",
                    s.ev
                ),
            );
            let known = match to {
                Vals::One(_) => format!("{{{t}}}"),
                Vals::Any => "States".into(),
            };
            let mut updates = vec![(KNOWN.to_owned(), known)];
            if let Some(f) = field {
                updates.push((f.clone(), t));
            }
            s.set_local(&updates);
        }
        (StmtKind::Write { field, bulk, .. }, Outcome::Miss) => {
            if let Some(f) = field {
                let v = if *bulk { UNKNOWN } else { NO_ROW };
                s.set_local(&[(f.clone(), string(v))]);
            }
        }
        (StmtKind::LockRow, Outcome::Locked) => {
            let v = s.view(model);
            s.guard(format!("{v} # {}", string(ABSENT)));
            s.guard(format!("Free({}, me)", s.rl));
            s.rl = "me".into();
        }
        (StmtKind::LockRow, Outcome::Miss) => {
            let v = s.view(model);
            s.guard(format!("{v} = {}", string(ABSENT)));
        }
        (StmtKind::LockKey { key }, Outcome::Locked) => {
            let f = key_field(*key);
            s.guard(format!("{}.{f} \\in {{NONE, me}}", s.adv));
            s.adv = s.bind("adv", format!("[{} EXCEPT !.{f} = me]", s.adv));
        }
        (StmtKind::Havoc, Outcome::Changed) => {
            let v = s.choose("t", &format!("States \\cup {{{}}}", string(ABSENT)));
            let from;
            if stmt.in_tx {
                // Inside a transaction, unknown code may write through it or
                // through another connection that commits at once.
                let inner = s.choose("inner", "BOOLEAN");
                let (cm, rl) = (s.cm.clone(), s.rl.clone());
                from = s.bind("v", format!("IF {inner} THEN {} ELSE {cm}", s.view(model)));
                s.guard(format!("IF {inner} THEN Free({rl}, me) ELSE {rl} = NONE"));
                s.st = v.clone();
                s.cm = s.bind("cm", format!("IF {inner} THEN {cm} ELSE {v}"));
                s.rl = s.bind("rl", format!("IF {inner} THEN me ELSE {rl}"));
            } else {
                if model.has_tx {
                    s.guard(format!("{} = NONE", s.rl));
                    s.cm = v.clone();
                }
                from = s.bind("v", s.st.clone());
                s.st = v.clone();
            }
            if model.has_born {
                s.born = s.bind("born", format!("{} \\/ {v} # {}", s.born, string(ABSENT)));
            }
            s.ev = s.bind(
                "ev",
                format!(
                    "{} \\cup TransEv({from}, {v}, {at}, TRUE) \\cup ReachEv({v})",
                    s.ev
                ),
            );
            if has_field(proc, KNOWN) {
                s.set_local(&[(KNOWN.into(), "States".into())]);
            }
        }
        (StmtKind::Create { .. }, Outcome::Miss) | (StmtKind::Commit, Outcome::Hit) => {}
        (kind, outcome) => unreachable!("{kind:?} has no outcome {outcome:?}"),
    }
}
