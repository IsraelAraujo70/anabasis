//! `anabasis watch`: checks the project, then re-extracts it whenever one of
//! its files changes and checks again only the entities whose
//! [`Slice`](crate::check::Slice) changed. Extraction is cheap and runs on
//! the whole project every time; the model checker is what it saves.
//!
//! It polls the files the project load reads (their size, modification time
//! and inode) instead of subscribing to file system events: a poll costs one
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
        first: true,
        uncovered: None,
    };
    let mut baseline = Baseline::default();
    let mut inputs = Inputs::default();
    let mut files = inputs.stamps(&root);
    let mut changed = Vec::new();
    loop {
        out.cycle(&changed, cycle(&root, &checker, &mut baseline));
        let next = settle(&files, || {
            sleep(POLL);
            inputs.stamps(&root)
        });
        changed = diff(&files, &next)
            .iter()
            .map(|p| out.relative(p))
            .collect();
        files = next;
    }
}

enum Outcome {
    Checked {
        report: Box<Report>,
        checked: Vec<String>,
    },
    Failed(Error),
}

fn cycle(root: &Path, checker: &Checker, baseline: &mut Baseline) -> Outcome {
    let run = || -> Result<check::Incremental, Error> {
        let crate::Loaded {
            ir,
            calls,
            config,
            functions,
            ..
        } = crate::load(root)?;
        let opts = crate::options(checker.clone(), &config, None)?;
        let mut result = check::check_since(&ir, &opts, baseline)?;
        result.report.calls = calls;
        functions.annotate(&mut result.report);
        Ok(result)
    };
    match run() {
        Ok(result) => {
            *baseline = result.baseline;
            Outcome::Checked {
                report: Box::new(result.report),
                checked: result.checked,
            }
        }
        Err(e) => Outcome::Failed(e),
    }
}

/// What a poll records of a file; `None` in [`Stamps`] when it is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stamp {
    modified: Option<SystemTime>,
    len: u64,
    /// A save that renames a new file over the old one gives a new inode,
    /// even when the size and the time (to the file system's precision) are
    /// the same.
    inode: u64,
}

type Stamps = BTreeMap<PathBuf, Option<Stamp>>;

#[derive(Default)]
struct Inputs(project::Inputs);

impl Inputs {
    fn stamps(&mut self, root: &Path) -> Stamps {
        self.0
            .list(root)
            .into_iter()
            .map(|path| {
                let stamp = path.metadata().ok().map(|m| Stamp {
                    modified: m.modified().ok(),
                    len: m.len(),
                    inode: inode(&m),
                });
                (path, stamp)
            })
            .collect()
    }
}

/// Polls until the files differ from `files` and two polls in a row agree,
/// and returns the last poll. A change undone before that (a file that
/// appears and goes away) is no change.
fn settle<T: PartialEq>(files: &T, mut poll: impl FnMut() -> T) -> T {
    loop {
        let mut last = loop {
            let now = poll();
            if now != *files {
                break now;
            }
        };
        loop {
            let now = poll();
            if now == last {
                break;
            }
            last = now;
        }
        if last != *files {
            return last;
        }
    }
}

#[cfg(unix)]
fn inode(m: &std::fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(m)
}

#[cfg(not(unix))]
fn inode(_: &std::fs::Metadata) -> u64 {
    0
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
    /// Nothing printed yet.
    first: bool,
    /// The not-covered list last printed, to print it again only when it
    /// changes.
    uncovered: Option<Vec<Uncovered>>,
}

/// The version of a line of `watch --format json`, in its `watch` field.
/// `docs/formats.md` says when it goes up.
pub const VERSION: u32 = 4;

#[derive(Serialize)]
struct JsonCycle<'a> {
    /// [`VERSION`].
    watch: u32,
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
                        watch: VERSION,
                        changed,
                        checked: Some(checked),
                        report: Some(report.as_ref()),
                        error: None,
                    },
                    Outcome::Failed(e) => JsonCycle {
                        watch: VERSION,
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
        self.first = false;
    }

    fn text(&mut self, changed: &[String], outcome: &Outcome) -> String {
        let mut out = String::new();
        if self.first {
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
        if checked.is_empty() && !self.first {
            let _ = writeln!(out, "no entity's model changed\n");
        }
        let (now, before): (Vec<_>, Vec<_>) = report
            .entities
            .iter()
            .partition(|e| checked.contains(&e.entity));
        let uncovered = if self.uncovered.as_ref() != Some(&report.uncovered) {
            let before = self.uncovered.replace(report.uncovered.clone());
            if report.uncovered.is_empty() && before.is_some_and(|b| !b.is_empty()) {
                let _ = writeln!(out, "Everything is covered now.\n");
            }
            report.uncovered.clone()
        } else {
            Vec::new()
        };
        let mut shown = report.clone();
        shown.entities = now.into_iter().cloned().collect();
        shown.uncovered = Vec::new();
        if !shown.entities.is_empty() || !shown.promises.is_empty() || before.is_empty() {
            out.push_str(&check::report::render(&shown));
        } else {
            for note in &shown.notes {
                let _ = writeln!(out, "note: {note}\n");
            }
        }
        for e in before {
            let violated: Vec<&str> = e
                .promises
                .iter()
                .filter(|p| p.verdict == Verdict::Violated)
                .map(|p| p.promise.name())
                .collect();
            let verdict = if e.promises.iter().any(|p| p.verdict == Verdict::TooLarge) {
                "too large, not covered".to_owned()
            } else if violated.is_empty() {
                "nothing violated".to_owned()
            } else {
                format!("violated: {}", violated.join(", "))
            };
            let _ = writeln!(out, "{} (unchanged): {verdict}", e.entity);
        }
        if !uncovered.is_empty() {
            out.push('\n');
            check::report::render_uncovered(&mut out, &uncovered);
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Format, Outcome, Output, settle};
    use crate::check::report::{CallCounts, EntityReport, Growth, Report, VERSION};
    use crate::ir::{Loc, Uncovered};

    /// `settle` on polls that return `seq` in order.
    fn settled(files: u32, seq: &[u32]) -> u32 {
        let mut polls = seq.iter().copied();
        settle(&files, || {
            polls.next().expect("settled before the polls ran out")
        })
    }

    fn base_report() -> Report {
        Report {
            check: VERSION,
            checker: "everystate".into(),
            entities: Vec::new(),
            promises: Vec::new(),
            refinements: Vec::new(),
            unchanged: Vec::new(),
            not_selected: Vec::new(),
            since: None,
            notes: Vec::new(),
            assumptions: Vec::new(),
            entry_points: Vec::new(),
            uncovered: Vec::new(),
            calls: CallCounts::default(),
            baseline: None,
            over_budget_exit: 3,
        }
    }

    fn order_entity() -> EntityReport {
        EntityReport {
            entity: "Order".into(),
            at: None,
            processes: 1,
            instances: 2,
            states: 1,
            runs: 1,
            seconds: 0.0,
            notes: Vec::new(),
            promises: Vec::new(),
            growth: Growth {
                rows: 1,
                symmetry: true,
                by_process: Vec::new(),
            },
            scope: None,
        }
    }

    #[test]
    fn a_change_is_handled_once_two_polls_agree() {
        assert_eq!(settled(0, &[0, 0, 1, 2, 2]), 2);
    }

    #[test]
    fn a_change_undone_before_it_settles_is_no_change() {
        // A file appears and is gone by the next poll; then a real save.
        assert_eq!(settled(0, &[1, 0, 0, 0, 3, 3]), 3);
    }

    #[test]
    fn watch_text_only_prints_nothing_checked_when_the_project_has_nothing_to_check() {
        let mut output = Output {
            format: Format::Text,
            root: PathBuf::from("app"),
            first: true,
            uncovered: None,
        };
        let empty = Outcome::Checked {
            report: Box::new(base_report()),
            checked: Vec::new(),
        };
        let text = output.text(&[], &empty);
        assert!(
            text.contains(
                "Nothing checked: no model with a `status` enum field, and no promise in anabasis.promises.ts"
            ),
            "{text}"
        );

        let mut with_entity = base_report();
        with_entity.entities.push(order_entity());
        with_entity.uncovered.push(Uncovered::new(
            Loc {
                file: "src/orders.ts".into(),
                line: 10,
                column: 1,
            },
            "raw query",
        ));
        let mut output = Output {
            format: Format::Text,
            root: PathBuf::from("app"),
            first: true,
            uncovered: None,
        };
        let first = Outcome::Checked {
            report: Box::new(with_entity.clone()),
            checked: vec!["Order".into()],
        };
        let first_text = output.text(&[], &first);
        output.first = false;
        assert!(first_text.contains("Not covered"), "{first_text}");
        assert!(!first_text.contains("Nothing checked:"), "{first_text}");

        let unchanged = Outcome::Checked {
            report: Box::new(with_entity),
            checked: Vec::new(),
        };
        let second_text = output.text(&["src/orders.ts".into()], &unchanged);
        assert!(
            second_text.contains("no entity's model changed"),
            "{second_text}"
        );
        assert!(
            second_text.contains("Order (unchanged): nothing violated"),
            "{second_text}"
        );
        assert!(!second_text.contains("Nothing checked:"), "{second_text}");
    }
}
