//! Acceptance for M3: `anabasis watch` checks the project once, then on each
//! save checks again only the entities whose slice changed, and every corpus
//! entity is extracted and checked in under 10 s.

mod common;

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use anabasis::check::Checker;
use anabasis_corpus::{cases_dir, load};
use common::{BIN, TempDir, UNGUARDED_SEND, copy_fixture, edit, edits, entities, names, verdict};
use serde_json::Value;

/// The M3 bound, per entity checked.
const PER_ENTITY: Duration = Duration::from_secs(10);

/// `anabasis watch --format json` on a copy of `fixtures/two-entities`.
struct Watch {
    child: Child,
    lines: Receiver<String>,
    dir: TempDir,
}

impl Watch {
    fn start(name: &str) -> Watch {
        common::require_everystate();
        let dir = TempDir::new(&format!("watch-{name}"));
        copy_fixture("two-entities", &dir.0);
        let mut child = Command::new(BIN)
            .arg("watch")
            .arg(&dir.0)
            .args(["--format", "json"])
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("the binary runs");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Watch { child, lines, dir }
    }

    fn file(&self, rel: &str) -> PathBuf {
        self.dir.0.join(rel)
    }

    /// The next cycle the watch prints.
    fn next(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(60))
            .expect("the watch printed a cycle within 60 s");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"))
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_save_checks_again_only_the_entity_it_changed() {
    let watch = Watch::start("only-changed");
    let first = watch.next();
    assert_eq!(names(&first["checked"]), ["Order", "Invoice"], "{first}");
    assert_eq!(names(&first["changed"]), Vec::<String>::new());
    assert_eq!(
        verdict(&first["report"], "Invoice", "terminal-is-final"),
        "holds"
    );

    let saved = Instant::now();
    let (file, from, to) = UNGUARDED_SEND;
    edit(&watch.file(file), from, to);
    let second = watch.next();
    let took = saved.elapsed();
    assert_eq!(names(&second["changed"]), [file], "{second}");
    assert_eq!(names(&second["checked"]), ["Invoice"]);
    let report = &second["report"];
    assert_eq!(verdict(report, "Invoice", "terminal-is-final"), "violated");
    // Order was not checked again, and keeps its report.
    assert_eq!(entities(report), ["Order", "Invoice"]);
    assert_eq!(verdict(report, "Order", "terminal-is-final"), "holds");
    assert!(took < PER_ENTITY, "from save to report: {took:?}");

    // A comment after the last line moves no statement: no model changed.
    let orders = watch.file("src/orders.controller.ts");
    edit(&orders, "}\n}\n", "}\n}\n// paid orders are final\n");
    let third = watch.next();
    assert_eq!(names(&third["changed"]), ["src/orders.controller.ts"]);
    assert_eq!(names(&third["checked"]), Vec::<String>::new());
    assert_eq!(
        verdict(&third["report"], "Invoice", "terminal-is-final"),
        "violated"
    );
}

#[test]
fn a_save_that_does_not_parse_is_reported_and_the_watch_goes_on() {
    let watch = Watch::start("parse-error");
    watch.next();

    let orders = watch.file("src/orders.controller.ts");
    edit(&orders, "  @Post()\n", "  @Post(\n");
    let broken = watch.next();
    let error = broken["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("cannot parse src/orders.controller.ts"),
        "{broken}"
    );

    // The next save that parses is compared with the last one that did.
    edits(
        &orders,
        &[
            ("  @Post(\n", "  @Post()\n"),
            (
                "where: { id, status: 'OPEN' },\n      data: { status: 'PAID' },",
                "where: { id },\n      data: { status: 'PAID' },",
            ),
        ],
    );
    let fixed = watch.next();
    assert_eq!(names(&fixed["checked"]), ["Order"], "{fixed}");
    assert_eq!(
        verdict(&fixed["report"], "Order", "terminal-is-final"),
        "violated"
    );
}

/// What a watch cycle does on a corpus project, extraction included, takes
/// under 10 s per entity.
#[test]
fn every_corpus_entity_is_checked_in_under_ten_seconds() {
    common::require_everystate();
    let projects = load(&cases_dir()).unwrap_or_else(|e| panic!("{e}"));
    let mut slow = Vec::new();
    for project in &projects {
        let start = Instant::now();
        let report = anabasis::check_project(&project.dir, Checker::everystate(), None)
            .unwrap_or_else(|e| panic!("{}: {e:?}", project.id()));
        let took = start.elapsed();
        let per_entity = took / report.entities.len().max(1) as u32;
        if per_entity >= PER_ENTITY {
            slow.push(format!("{}: {per_entity:?} per entity", project.id()));
        }
    }
    assert!(slow.is_empty(), "{}", slow.join("\n"));
}
