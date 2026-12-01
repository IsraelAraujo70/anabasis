//! Milestone M5: checks that the runs a test recorded with
//! `anabasis.trace.ts` are behaviours of the models `check` builds, with
//! `everystate conform`. `docs/model.md` ("Trace conformance") gives the
//! rules and why each keeps the contract.

pub mod map;
pub mod observe;
pub mod trace;

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use miette::{Report as Error, miette};
use serde::Serialize;
use serde_json::Value;

use crate::adapter::Database;
use crate::check::model::{self, Model, Target};
use crate::check::{Slice, slices, tla};
use crate::ir::Ir;
use map::{Index, Mapping};
use observe::{Context, Obs};
use std::collections::BTreeSet;
use trace::{Event, EventKind};

#[derive(Debug, Clone)]
pub struct Options {
    /// The everystate binary.
    pub everystate: PathBuf,
    /// The database the trace ran on (from the project's data-access
    /// adapter): what a raw statement and a failed one mean.
    pub database: &'static dyn Database,
    /// The bounds `anabasis.toml` gives `check`.
    pub instances: u32,
    pub values: (i64, i64),
    /// Where to keep the generated modules and observations.
    pub out: Option<PathBuf>,
}

/// The version of the JSON report (`conform --format json`), in its
/// `conform` field. `docs/formats.md` says when it goes up.
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// [`VERSION`].
    pub conform: u32,
    pub queries: usize,
    pub runs: usize,
    /// Queries that match no statement of the IR and cannot change what a
    /// model tracks (reads nothing depends on, writes of untracked fields).
    pub ignored: Vec<String>,
    /// Queries that match no statement of the IR, or no step of a model,
    /// and change what the models track: the trace leaves the IR.
    pub outside: Vec<Outside>,
    /// Statements left out because their failure is one the model does not
    /// show (the run stopped before them).
    pub failed: Vec<String>,
    pub rows: Vec<RowReport>,
    /// Models the trace has steps for but no row to check them on: no
    /// query found or changed a row of the entity by name (only bulk
    /// statements touched it).
    pub unchecked: Vec<String>,
}

impl Report {
    /// Every run conforms, nothing in the trace is outside the IR, and every
    /// statement that names a row could be told to be on it or not.
    pub fn conforms(&self) -> bool {
        self.outside.is_empty()
            && self
                .rows
                .iter()
                .all(|r| r.leaves.is_none() && r.untold.is_empty())
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Outside {
    /// Line of the trace.
    pub line: usize,
    /// Where the code made the query, when the stack says.
    pub at: Option<String>,
    pub why: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RowReport {
    /// The entity, or `Entity: promise`.
    pub model: String,
    pub row: String,
    pub steps: usize,
    pub instances: u32,
    /// The range of values, in a model with numbers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub values: Option<(i64, i64)>,
    /// What the bounds were widened from, to fit the trace.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub widened: Vec<String>,
    /// Statements whose row the trace cannot tell, left out.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub untold: Vec<String>,
    /// The first step the model cannot take; `None` when the trace conforms.
    pub leaves: Option<Leaves>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Leaves {
    /// 1-based, among this row's steps.
    pub step: usize,
    /// Line of the trace.
    pub line: usize,
    /// `Process #instance`.
    pub run: String,
    /// The statement's location, or `commit`.
    pub at: String,
    /// The calls that led to it, outermost first.
    pub via: Vec<String>,
    /// What the code did, in the model's words.
    pub code: String,
    /// What the model allows this run to do there.
    pub allowed: Vec<String>,
}

/// Checks every row the trace touched against the model of every slice.
pub fn conform(ir: &Ir, root: &Path, events: &[Event], opts: &Options) -> Result<Report, Error> {
    let index = Index::new(ir);
    let mapping = map::map(events, ir, root, &index, opts.database).map_err(|e| miette!("{e}"))?;
    let failed = observe::failed(events, opts.database);
    let mut report = Report {
        conform: VERSION,
        queries: events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::Query(_)))
            .count(),
        runs: mapping.runs.len(),
        ignored: Vec::new(),
        outside: Vec::new(),
        failed: failed
            .iter()
            .map(|e| format!("trace line {}", events[*e].line))
            .collect(),
        rows: Vec::new(),
        unchecked: Vec::new(),
    };
    for u in &mapping.unmapped {
        // A query that failed for a reason the model does not show did
        // nothing, matched or not.
        if failed.contains(&u.event) {
            continue;
        }
        let EventKind::Query(q) = &events[u.event].kind else {
            unreachable!("only queries are mapped")
        };
        let what = format!(
            "{}{}",
            q.model
                .as_deref()
                .map(|m| format!("{m}."))
                .unwrap_or_default(),
            q.op
        );
        let line = events[u.event].line;
        let at = u.at.as_ref().map(ToString::to_string);
        if !u.changes {
            report.ignored.push(format!(
                "trace line {line}: {what}{}",
                at.as_ref().map(|a| format!(" at {a}")).unwrap_or_default()
            ));
            continue;
        }
        let why = match (&u.at, u.outside_run) {
            (_, true) => format!("{what} ran outside any traceRun, so no entry point is known"),
            (None, false) => format!(
                "{what} has no call site in the project (a batch transaction, or stacks without source maps)"
            ),
            (Some(_), false) => format!("{what} matches no statement of the IR"),
        };
        report.outside.push(Outside { line, at, why });
    }
    let dir = WorkDir::new(opts.out.as_deref())?;
    for slice in slices(ir, opts.instances, opts.values) {
        let entity = slice.entity().name.clone();
        // conform follows one row at a time; a promise over two rows needs
        // two, which it does not pair up yet.
        if slice.rows() > 1 {
            report.unchecked.push(format!(
                "{}: a promise over two rows is not checked against traces (conform follows one row at a time)",
                slice.key()
            ));
            continue;
        }
        // A trace is finite: it cannot show what happens later, which is
        // what an `eventually` promise is about (its steps are the ones the
        // entity's model and a `promise` on it already check).
        if slice
            .promise()
            .is_some_and(|p| p.kind == crate::ir::PromiseKind::Eventually)
        {
            report.unchecked.push(format!(
                "{}: an `eventually` promise is not checked against traces (a trace is finite, and says nothing of what happens after it)",
                slice.key()
            ));
            continue;
        }
        // A promise that reads the row's related row needs that row too.
        let reads_related = slice.promise().is_some_and(|p| match &p.rule {
            crate::ir::Rule::Holds(e) => !e.vias().is_empty(),
            crate::ir::Rule::Lease(_) => false,
        });
        if reads_related {
            report.unchecked.push(format!(
                "{}: a promise that reads a related row is not checked against traces (conform follows one row at a time)",
                slice.key()
            ));
            continue;
        }
        // A count of related rows or of calls spans other rows and events no
        // trace shows (a call is not a query): not paired up yet either.
        let counts = slice.promise().is_some_and(|p| match &p.rule {
            crate::ir::Rule::Holds(e) => {
                let mut terms = Vec::new();
                e.counts(&mut terms);
                !terms.is_empty() || !p.related().is_empty()
            }
            crate::ir::Rule::Lease(_) => false,
        });
        if counts {
            report.unchecked.push(format!(
                "{}: a promise that counts or sums related rows, or counts calls, is not checked against traces (a trace shows no call, and the count spans other rows)",
                slice.key()
            ));
            continue;
        }
        let rows = observe::rows(events, &entity);
        // Statements on one named row that found or changed a row, and the
        // ones some row's projection placed (as a step, or untold).
        let mut named = BTreeSet::new();
        let mut placed = BTreeSet::new();
        if rows.is_empty() {
            let model = slice_model(
                &slice,
                slice.instances(),
                slice.values().unwrap_or(opts.values),
            );
            let cx = Context {
                events,
                mapping: &mapping,
                index: &index,
                ir,
                database: opts.database,
                model: &model,
                failed: &failed,
                root,
            };
            // No row to check on: the projection on no row still says which
            // statements needed one, and which changed what no step has.
            let none = observe::project(&cx, &entity, "");
            named.extend(none.named);
            report
                .outside
                .extend(missing(&none.missing, events, &index, ir, &slice, ""));
            let lines: Vec<String> = mapping
                .runs
                .iter()
                .flat_map(|r| &r.queries)
                .filter(|m| {
                    m.sites
                        .iter()
                        .any(|s| index.sites[*s].entity.as_deref() == Some(entity.as_str()))
                })
                .map(|m| events[m.event].line.to_string())
                .collect();
            if !lines.is_empty() {
                report.unchecked.push(format!(
                    "{}: no query found, changed or named a {entity} row by id, so the statements at trace lines {} are checked on no row",
                    slice.key(),
                    lines.join(", ")
                ));
            }
        }
        for id in rows {
            let row = check_row(
                &slice, &id, events, &mapping, &index, ir, &failed, opts, &dir.path, root,
            )?;
            report.outside.extend(row.1);
            report.rows.push(row.0);
            named.extend(row.2);
            placed.extend(row.3);
        }
        for e in named.difference(&placed) {
            let at = mapping
                .runs
                .iter()
                .flat_map(|r| &r.queries)
                .find(|m| m.event == *e)
                .map(|m| index.sites[m.sites[0]].at.to_string());
            report.outside.push(Outside {
                line: events[*e].line,
                at,
                why: format!(
                    "a statement found or changed a {entity} row the trace never identified (no id in its result or its where, and no row it showed has the value it names)"
                ),
            });
        }
    }
    // A statement outside is reported once, whatever rows and models saw it.
    let mut seen = BTreeSet::new();
    report
        .outside
        .retain(|o| seen.insert((o.line, o.why.clone())));
    Ok(report)
}

/// What checking one row gives: its report, what is outside, the
/// statements on one named row it saw, and those it placed.
type RowCheck = (RowReport, Vec<Outside>, Vec<usize>, Vec<usize>);

/// The model of `slice`, with the bounds given.
fn slice_model(slice: &Slice, instances: u32, values: (i64, i64)) -> Model {
    let target = match slice.promise() {
        Some(p) => Target::Promise(p),
        None => Target::Status,
    };
    model::compile(slice.ir(), slice.entity(), instances, values, target, 1)
}

/// The statements that changed what the model of `slice` tracks on row
/// `id`, with no step for them.
fn missing(
    list: &[observe::NoStep],
    events: &[Event],
    index: &Index,
    ir: &Ir,
    slice: &Slice,
    id: &str,
) -> Vec<Outside> {
    let entity = &slice.entity().name;
    list.iter()
        .map(|m| {
            let site = &index.sites[m.site];
            let row = if id.is_empty() {
                String::new()
            } else {
                format!(" {id}")
            };
            Outside {
                line: events[m.event].line,
                at: Some(site.at.to_string()),
                why: format!(
                    "{} changed {entity}{row} here, and the model of {} has no step for it",
                    ir.processes[site.proc].id,
                    slice.key()
                ),
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn check_row(
    slice: &Slice,
    id: &str,
    events: &[Event],
    mapping: &Mapping,
    index: &Index,
    ir: &Ir,
    failed: &std::collections::BTreeSet<usize>,
    opts: &Options,
    dir: &Path,
    root: &Path,
) -> Result<RowCheck, Error> {
    let target = match slice.promise() {
        Some(p) => Target::Promise(p),
        None => Target::Status,
    };
    let declared = slice.values().unwrap_or(opts.values);
    let entity = slice.entity();
    let project = |model: &Model| {
        let cx = Context {
            events,
            mapping,
            index,
            ir,
            database: opts.database,
            model,
            failed,
            root,
        };
        observe::project(&cx, &model.entity, id)
    };
    let mut first = model::compile(slice.ir(), entity, slice.instances(), declared, target, 1);
    let mut projection = project(&first);
    let mut widened = Vec::new();
    // A decimal model counts units of its finest column, and a trace of
    // real amounts (10.50 is 105000 units of 0.0001) would need a range
    // too wide to explore. The model is linear (sums, differences and
    // comparisons): when every value the trace shows and every literal of
    // the model is a whole number of a coarser unit, the run in that unit
    // is a run of the model in it, divided. A coarser model has fewer runs,
    // never more, so this can only make a trace fail to conform, never
    // conform falsely.
    let mut step = 1;
    if first.scale > 0 {
        let g = projection
            .obs
            .iter()
            .filter_map(|o| o.n.as_ref())
            .flat_map(|n| n.values().copied())
            .filter(|v| *v != model::NAN)
            .fold(0i64, |g, v| gcd(g, v.unsigned_abs() as i64));
        let unit = model::Unit {
            scale: first.scale,
            step: g,
        };
        let fits = match target {
            Target::Promise(p) => match &p.rule {
                crate::ir::Rule::Holds(holds) => model::promise_fits(holds, unit),
                crate::ir::Rule::Lease(_) => true,
            },
            Target::Status => true,
        };
        if g > 1 && fits {
            let model = model::compile_in(
                slice.ir(),
                entity,
                slice.instances(),
                declared,
                target,
                1,
                g,
            );
            if model.off_grid.len() == first.off_grid.len() {
                widened.push(format!(
                    "values count units of {} (check uses {})",
                    crate::check::report::decimal(g, first.scale),
                    crate::check::report::decimal(1, first.scale)
                ));
                projection = project(&model);
                first = model;
                step = g;
            }
        }
    }
    let compile = |instances, values| {
        model::compile_in(slice.ir(), entity, instances, values, target, 1, step)
    };
    let needed = observe::assign_instances(&mut projection.obs);
    let instances = if needed > slice.instances() {
        widened.push(format!(
            "{needed} concurrent runs of one process (check uses {})",
            slice.instances()
        ));
        needed
    } else {
        slice.instances()
    };
    let mut values = declared;
    if !first.nums.is_empty()
        && let Some((lo, hi)) = observe::value_span(&projection.obs)
        && (lo < first.values.0 || hi > first.values.1)
    {
        values = (declared.0.min(lo), declared.1.max(hi));
        widened.push(format!(
            "values {}..{} (check uses {}..{})",
            values.0, values.1, first.values.0, first.values.1
        ));
    }
    let model = if widened.iter().all(|w| w.starts_with("values count units")) {
        first
    } else {
        compile(instances, values)
    };
    let name = format!(
        "{}_{}",
        tla::module_name(&model),
        id.chars()
            .filter(char::is_ascii_alphanumeric)
            .take(12)
            .collect::<String>()
    );
    let module = tla::conform_spec(&model).replacen(
        &format!("MODULE {} ", tla::module_name(&model)),
        &format!("MODULE {name} "),
        1,
    );
    let write = |file: String, text: String| {
        fs::write(dir.join(&file), text).map_err(|e| miette!("{file}: {e}"))
    };
    write(format!("{name}.tla"), module)?;
    write(format!("{name}.cfg"), tla::conform_cfg())?;
    write(
        format!("{}.tla", tla::seen_module_name(&model)),
        tla::seen_module(&model, &[]),
    )?;
    let mut lines = vec![serde_json::json!({ "state": {} }).to_string()];
    lines.extend(projection.obs.iter().map(|o| o.json().to_string()));
    write(format!("{name}.jsonl"), lines.join("\n") + "\n")?;
    let leaves = run_conform(
        &opts.everystate,
        dir,
        &name,
        &projection.obs,
        events,
        index,
        ir,
        &model,
    )?;
    let outside = missing(&projection.missing, events, index, ir, slice, id);
    let placed: Vec<usize> = projection
        .obs
        .iter()
        .map(|o| o.event)
        .chain(projection.untold.iter().copied())
        .collect();
    Ok((
        RowReport {
            model: slice.key(),
            row: id.to_owned(),
            steps: projection.obs.len(),
            instances,
            values: (!model.nums.is_empty()).then_some(model.values),
            widened,
            untold: projection
                .untold
                .iter()
                .map(|e| format!("trace line {}", events[*e].line))
                .collect(),
            leaves,
        },
        outside,
        projection.named,
        placed,
    ))
}

#[allow(clippy::too_many_arguments)]
fn run_conform(
    bin: &Path,
    dir: &Path,
    name: &str,
    obs: &[Obs],
    events: &[Event],
    index: &Index,
    ir: &Ir,
    model: &Model,
) -> Result<Option<Leaves>, Error> {
    let out = Command::new(bin)
        .current_dir(dir)
        .args(["conform", "-json", "-trace"])
        .arg(format!("{name}.jsonl"))
        .arg("-config")
        .arg(format!("{name}.cfg"))
        .arg(format!("{name}.tla"))
        .output()
        .map_err(|e| miette!("cannot run {}: {e}", bin.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let fail = |why: &str| {
        miette!(
            "everystate conform on {name}: {why}\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    };
    let json: Value = serde_json::from_str(stdout.trim())
        .map_err(|e| fail(&format!("not the JSON it should print ({e})")))?;
    match json.get("status").and_then(Value::as_str) {
        Some("conforms") => Ok(None),
        Some("mismatch") => {
            // The first line of the observations is the initial state.
            let line = json
                .get("failed")
                .and_then(|f| f.get("line"))
                .and_then(Value::as_u64)
                .ok_or_else(|| fail("no failed line"))?;
            let i = (line as usize)
                .checked_sub(2)
                .filter(|i| *i < obs.len())
                .ok_or_else(|| fail("a failed line outside the observations"))?;
            Ok(Some(leaves(&json, i, obs, events, index, ir, model)))
        }
        other => Err(fail(&format!("no verdict ({other:?})"))),
    }
}

fn leaves(
    json: &Value,
    i: usize,
    obs: &[Obs],
    events: &[Event],
    index: &Index,
    ir: &Ir,
    model: &Model,
) -> Leaves {
    let o = &obs[i];
    let proc = model
        .procs
        .iter()
        .find(|p| p.pid == o.pid)
        .map_or("?", |p| p.id.as_str());
    let (at, via) = match o.site {
        Some(s) => {
            let site = &index.sites[s];
            (
                site.at.to_string(),
                site.via.iter().map(ToString::to_string).collect(),
            )
        }
        None => ("commit".to_owned(), Vec::new()),
    };
    let _ = ir;
    let allowed = json
        .get("enabled")
        .and_then(Value::as_array)
        .map(|steps| {
            steps
                .iter()
                .filter_map(|s| s.get("produces")?.get("step"))
                .filter(|s| {
                    s.get("p").and_then(Value::as_u64) == Some(o.pid as u64)
                        && s.get("k").and_then(Value::as_u64) == Some(u64::from(o.k))
                })
                .map(describe_step)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut allowed_unique = Vec::new();
    for a in allowed {
        if !allowed_unique.contains(&a) {
            allowed_unique.push(a);
        }
    }
    Leaves {
        step: i + 1,
        line: events[o.event].line,
        run: format!("{proc} #{}", o.k),
        at,
        via,
        code: describe_step(&o.json()["state"]["step"]),
        allowed: allowed_unique,
    }
}

/// A step record (`t`, `s`, `o`, `v`, `n`) in words.
fn describe_step(step: &Value) -> String {
    let get = |k: &str| step.get(k).and_then(Value::as_str);
    let mut out = String::new();
    out.push_str(get("t").unwrap_or("statement"));
    if let Some(s) = get("s") {
        let at = s.rsplit(" > ").next().unwrap_or(s);
        let _ = write!(out, " at {at}");
    }
    if let Some(o) = get("o") {
        let _ = write!(out, ", {o}");
    }
    if let Some(v) = get("v").filter(|v| *v != "-") {
        let _ = write!(out, ", status {v}");
    }
    if let Some(n) = step.get("n").and_then(Value::as_object) {
        let parts: Vec<String> = n.iter().map(|(k, v)| format!("{k} {v}")).collect();
        let _ = write!(out, ", {}", parts.join(", "));
    }
    out
}

/// The report for people.
pub fn render(report: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} queries in {} runs; {} ignored (they change nothing a model tracks), {} left out as failures the model does not show",
        report.queries,
        report.runs,
        report.ignored.len(),
        report.failed.len()
    );
    for u in &report.unchecked {
        let _ = writeln!(out, "not checked: {u}");
    }
    for o in &report.outside {
        let _ = writeln!(
            out,
            "outside the IR: trace line {}{}: {}",
            o.line,
            o.at.as_ref().map(|a| format!(" ({a})")).unwrap_or_default(),
            o.why
        );
    }
    for r in &report.rows {
        let bounds = match r.values {
            Some((lo, hi)) => format!("{} concurrent runs, values {lo}..{hi}", r.instances),
            None => format!("{} concurrent runs", r.instances),
        };
        let verdict = if r.leaves.is_some() {
            "does not conform"
        } else if !r.untold.is_empty() {
            "inconclusive"
        } else {
            "conforms"
        };
        let _ = writeln!(
            out,
            "{} row {} ({} steps; {bounds}): {verdict}",
            r.model, r.row, r.steps
        );
        for w in &r.widened {
            let _ = writeln!(out, "  bounds widened to fit the trace: {w}");
        }
        for u in &r.untold {
            let _ = writeln!(
                out,
                "  inconclusive: the trace does not say whether this statement is on this row: {u}"
            );
        }
        if let Some(l) = &r.leaves {
            let _ = writeln!(
                out,
                "  step {} (trace line {}): {} at {}",
                l.step, l.line, l.run, l.at
            );
            for v in &l.via {
                let _ = writeln!(out, "    called from {v}");
            }
            let _ = writeln!(out, "  the code: {}", l.code);
            if l.allowed.is_empty() {
                let _ = writeln!(
                    out,
                    "  the model: this run can take no step there (it waits on a lock, or its run has already ended)"
                );
            } else {
                let _ = writeln!(out, "  the model allows there:");
                for a in &l.allowed {
                    let _ = writeln!(out, "    {a}");
                }
            }
        }
    }
    out
}

struct WorkDir {
    path: PathBuf,
    remove: bool,
}

static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl WorkDir {
    fn new(out: Option<&Path>) -> Result<WorkDir, Error> {
        let (path, remove) = match out {
            Some(p) => (p.to_path_buf(), false),
            None => (
                std::env::temp_dir().join(format!(
                    "anabasis-conform-{}-{}",
                    std::process::id(),
                    COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                )),
                true,
            ),
        };
        fs::create_dir_all(&path).map_err(|e| miette!("{}: {e}", path.display()))?;
        Ok(WorkDir { path, remove })
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        if self.remove {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn gcd(a: i64, b: i64) -> i64 {
    if b == 0 { a } else { gcd(b, a % b) }
}
