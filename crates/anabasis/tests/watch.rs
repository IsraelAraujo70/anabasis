//! Acceptance for M3: `anabasis watch` checks the project once, then on each
//! save checks again only the entities whose slice changed, and every corpus
//! entity is extracted and checked in under 10 s.

mod common;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use anabasis::check::Checker;
use anabasis_corpus::{cases_dir, load};
use common::{BIN, TempDir, UNGUARDED_SEND, copy_fixture, edit, edits, entities, names, verdict};
use serde_json::Value;

/// The M3 bound, per entity checked.
const PER_ENTITY: Duration = Duration::from_secs(10);

/// `anabasis watch` on a copy of `fixtures/two-entities` in `<tmp>/app`.
struct Watch {
    child: Child,
    lines: Receiver<String>,
    dir: TempDir,
}

impl Watch {
    /// With `--format json`.
    fn start(name: &str) -> Watch {
        Watch::start_with(name, "json", |_| {})
    }

    /// `setup` gets the directory above the project before the watch starts.
    fn start_with(name: &str, format: &str, setup: impl FnOnce(&Path)) -> Watch {
        Watch::start_on("two-entities", name, format, setup)
    }

    /// On a copy of `fixtures/<fixture>`.
    fn start_on(fixture: &str, name: &str, format: &str, setup: impl FnOnce(&Path)) -> Watch {
        common::require_everystate();
        let dir = TempDir::new(&format!("watch-{name}"));
        copy_fixture(fixture, &dir.0.join("app"));
        setup(&dir.0);
        let mut child = Command::new(BIN)
            .arg("watch")
            .arg(dir.0.join("app"))
            .args(["--format", format])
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
        self.dir.0.join("app").join(rel)
    }

    fn line(&self) -> String {
        self.lines
            .recv_timeout(Duration::from_secs(60))
            .expect("the watch printed within 60 s")
    }

    /// The next cycle the watch prints, with `--format json`.
    fn next(&self) -> Value {
        let line = self.line();
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("not JSON ({e}): {line}"))
    }

    /// The text printed up to the first line that contains `needle`.
    fn text_until(&self, needle: &str) -> String {
        let mut text = String::new();
        loop {
            let line = self.line();
            text.push_str(&line);
            text.push('\n');
            if line.contains(needle) {
                return text;
            }
        }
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

/// The promises file is watched, and a save that changes one promise checks
/// that promise again, and nothing else.
#[test]
fn a_save_of_one_promise_checks_again_only_that_promise() {
    let watch = Watch::start_on("stock", "promise", "json", |_| {});
    let first = watch.next();
    assert_eq!(
        names(&first["checked"]),
        ["Order", "Stock: units-never-negative"],
        "{first}"
    );
    edit(
        &watch.file("anabasis.promises.ts"),
        "s.units >= 0",
        "s.units >= -1",
    );
    let second = watch.next();
    assert_eq!(
        names(&second["changed"]),
        ["anabasis.promises.ts"],
        "{second}"
    );
    assert_eq!(
        names(&second["checked"]),
        ["Stock: units-never-negative"],
        "{second}"
    );
    assert_eq!(
        second["report"]["promises"][0]["promise"],
        "units-never-negative"
    );
}

/// Import resolution may read a `tsconfig.json` above the project.
#[test]
fn a_tsconfig_above_the_project_is_watched() {
    let watch = Watch::start_with("parent-tsconfig", "json", |dir| {
        fs::write(dir.join("tsconfig.json"), "{}\n").expect("write tsconfig.json");
    });
    watch.next();
    fs::write(
        watch.dir.0.join("tsconfig.json"),
        "{ \"compilerOptions\": {} }\n",
    )
    .expect("edit tsconfig.json");
    let next = watch.next();
    let changed = names(&next["changed"]);
    assert!(
        changed.len() == 1 && changed[0].ends_with("/tsconfig.json"),
        "{next}"
    );
    assert_eq!(names(&next["checked"]), Vec::<String>::new());
}

/// The generated Prisma client is not the project's code, also while the
/// schema that says where it is does not parse.
#[test]
fn a_broken_schema_does_not_bring_back_the_generated_client() {
    let watch = Watch::start_with("broken-schema", "json", |dir| {
        let generated = dir.join("app/src/generated/prisma");
        fs::create_dir_all(&generated).expect("create the client directory");
        fs::write(generated.join("client.ts"), "export {};\n").expect("write the client");
    });
    watch.next();
    let schema = watch.file("prisma/schema.prisma");
    edit(&schema, "enum OrderStatus {", "enum OrderStatus");
    let broken = watch.next();
    assert_eq!(
        names(&broken["changed"]),
        ["prisma/schema.prisma"],
        "{broken}"
    );
    assert!(broken["error"].is_string(), "{broken}");
}

#[test]
fn the_text_output_shows_what_was_checked_again() {
    let watch = Watch::start_with("text", "text", |_| {});
    let first = watch.text_until("Invoice (");
    assert!(first.starts_with("watching "), "{first}");
    assert!(first.contains("Order ("), "{first}");

    let (file, from, to) = UNGUARDED_SEND;
    edit(&watch.file(file), from, to);
    let second = watch.text_until("Order (unchanged)");
    assert!(second.contains(&format!("── changed: {file}")), "{second}");
    assert!(
        second.contains("terminal-is-final         violated"),
        "{second}"
    );
    assert!(
        second.contains("Order (unchanged): nothing violated"),
        "{second}"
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
