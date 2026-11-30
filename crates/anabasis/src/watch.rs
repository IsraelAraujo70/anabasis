//! `anabasis watch`: checks the project, then re-extracts it whenever one of
//! its files changes and checks again only the entities whose
//! [`Slice`](crate::check::Slice) changed. Extraction is cheap and runs on
//! the whole project every time; the model checker is what it saves.
//!
//! It polls the files the project load reads (their size and modification
//! time) instead of subscribing to file system events: a poll costs one
//! `stat` per file, which is nothing next to a model check, needs no
//! dependency, and sees editors that save by renaming a new file over the
//! old one. A change is handled once two polls in a row agree, so a save
//! that writes several files is one cycle.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, SystemTime};

use miette::{NarratableReportHandler, Report as Error, miette};
use serde::Serialize;

use crate::check::{self, Baseline, Checker, Report, Verdict};
use crate::ir::Uncovered;
use crate::project;

const POLL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy)]
pub enum Format {
    /// For people: what changed, the reports of the entities checked again,
    /// one line per unchanged entity.
    Text,
    /// One JSON object per cycle, on one line, with the whole report.
    Json,
}

/// Watches the project at `dir` until the process is stopped. Errors while
/// reading or checking the project are printed and the watch goes on; only a
/// project directory that cannot be opened at all stops it.
pub fn run(dir: &Path, checker: Checker, format: Format) -> Result<Infallible, Error> {
    let root = dir
        .canonicalize()
        .map_err(|e| miette!("cannot open project {}: {e}", dir.display()))?;
    let mut out = Output {
        format,
        root: root.clone(),
        uncovered: None,
    };
    let mut baseline = Baseline::default();
    let mut files = stamps(&root);
    let mut changed = Vec::new();
    loop {
        out.cycle(&changed, cycle(&root, &checker, &mut baseline));
        let next = settle(&root, &files);
        changed = diff(&files, &next)
            .iter()
            .map(|p| out.relative(p))
            .collect();
        files = next;
    }
}

enum Outcome {
    Checked {
        report: Report,
        checked: Vec<String>,
    },
    Failed(Error),
}

fn cycle(root: &Path, checker: &Checker, baseline: &mut Baseline) -> Outcome {
    let run = || -> Result<check::Incremental, Error> {
        let (ir, config) = crate::load(root)?;
        let opts = check::Options {
            checker: checker.clone(),
            instances: crate::instances(&config)?,
            out: None,
        };
        check::check_since(&ir, &opts, baseline)
    };
    match run() {
        Ok(result) => {
            *baseline = result.baseline;
            Outcome::Checked {
                report: result.report,
                checked: result.checked,
            }
        }
        Err(e) => Outcome::Failed(e),
    }
}

type Stamps = BTreeMap<PathBuf, Option<(SystemTime, u64)>>;

fn stamps(root: &Path) -> Stamps {
    project::inputs(root)
        .into_iter()
        .map(|path| {
            let stamp = path
                .metadata()
                .ok()
                .and_then(|m| Some((m.modified().ok()?, m.len())));
            (path, stamp)
        })
        .collect()
}

/// Waits until the files differ from `files`, then until two polls in a row
/// agree, and returns the last poll.
fn settle(root: &Path, files: &Stamps) -> Stamps {
    let mut last = loop {
        sleep(POLL);
        let now = stamps(root);
        if now != *files {
            break now;
        }
    };
    loop {
        sleep(POLL);
        let now = stamps(root);
        if now == last {
            return now;
        }
        last = now;
    }
}

fn diff(before: &Stamps, after: &Stamps) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = before
        .iter()
        .filter(|(p, s)| after.get(*p) != Some(s))
        .map(|(p, _)| p.clone())
        .chain(after.keys().filter(|p| !before.contains_key(*p)).cloned())
        .collect();
    paths.sort();
    paths.dedup();
    paths
}

struct Output {
    format: Format,
    root: PathBuf,
    /// The not-covered list last printed, to print it again only when it
    /// changes.
    uncovered: Option<Vec<Uncovered>>,
}

#[derive(Serialize)]
struct JsonCycle<'a> {
    /// Files changed since the last cycle; empty on the first.
    changed: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    checked: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    report: Option<&'a Report>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Output {
    fn relative(&self, path: &Path) -> String {
        path.strip_prefix(&self.root)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn cycle(&mut self, changed: &[String], outcome: Outcome) {
        match self.format {
            Format::Json => {
                let line = match &outcome {
                    Outcome::Checked { report, checked } => JsonCycle {
                        changed,
                        checked: Some(checked),
                        report: Some(report),
                        error: None,
                    },
                    Outcome::Failed(e) => JsonCycle {
                        changed,
                        checked: None,
                        report: None,
                        error: Some(plain(e)),
                    },
                };
                match serde_json::to_string(&line) {
                    Ok(json) => println!("{json}"),
                    Err(e) => eprintln!("cannot serialize the report: {e}"),
                }
            }
            Format::Text => print!("{}", self.text(changed, &outcome)),
        }
    }

    fn text(&mut self, changed: &[String], outcome: &Outcome) -> String {
        let mut out = String::new();
        if changed.is_empty() {
            let _ = writeln!(out, "watching {}\n", self.root.display());
        } else {
            let _ = writeln!(out, "── changed: {}\n", changed.join(", "));
        }
        let (report, checked) = match outcome {
            Outcome::Failed(e) => {
                let _ = writeln!(out, "{e:?}");
                return out;
            }
            Outcome::Checked { report, checked } => (report, checked),
        };
        if checked.is_empty() {
            let _ = writeln!(out, "no entity's model changed\n");
        }
        let (now, before): (Vec<_>, Vec<_>) = report
            .entities
            .iter()
            .partition(|e| checked.contains(&e.entity));
        let uncovered = if self.uncovered.as_ref() != Some(&report.uncovered) {
            self.uncovered = Some(report.uncovered.clone());
            report.uncovered.clone()
        } else {
            Vec::new()
        };
        let mut shown = report.clone();
        shown.entities = now.into_iter().cloned().collect();
        shown.uncovered = Vec::new();
        out.push_str(&check::report::render(&shown));
        for e in before {
            let violated: Vec<&str> = e
                .promises
                .iter()
                .filter(|p| p.verdict == Verdict::Violated)
                .map(|p| p.promise.name())
                .collect();
            let verdict = if violated.is_empty() {
                "every promise holds".to_owned()
            } else {
                format!("violated: {}", violated.join(", "))
            };
            let _ = writeln!(out, "{} (unchanged): {verdict}", e.entity);
        }
        if !uncovered.is_empty() {
            shown.entities = Vec::new();
            shown.uncovered = uncovered;
            out.push('\n');
            out.push_str(&check::report::render(&shown));
        }
        // One blank line between cycles.
        let end = out.trim_end().len();
        out.truncate(end);
        out.push_str("\n\n");
        out
    }
}

/// An error as plain text, without colours or box drawing.
fn plain(e: &Error) -> String {
    let mut s = String::new();
    if NarratableReportHandler::new()
        .render_report(&mut s, e.as_ref())
        .is_err()
    {
        return e.to_string();
    }
    s.trim_end().to_owned()
}
