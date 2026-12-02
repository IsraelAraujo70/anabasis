//! Generic entry points (#136, `[entry_points] mode = "generic"`): with no
//! framework adapter, every exported function and every public method of
//! an exported concrete class that reaches the database is an entry point
//! (`exported` trigger). The framework adapter stays a precision layer, the
//! declared scope narrows the over-approximation, and the report says what
//! found each entry point.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::check::{self, Checker, Options, Pattern, Promise, Report, Scope, Verdict};
use anabasis::ir::{FoundBy, Ir, Trigger};
use common::{BIN, TempDir};
use serde_json::Value;

fn case(name: &str, variant: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../corpus/cases")
        .join(name)
        .join(variant)
}

const EXPRESS: &str = "136-order-express-expiry";

fn extract(dir: &Path) -> Ir {
    anabasis::extract(dir).unwrap_or_else(|e| panic!("{}: {e:?}", dir.display()))
}

fn ir_of(dir: &Path) -> Ir {
    let path = dir.join("expected-ir.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn run(ir: &Ir, scope: Scope) -> Report {
    common::require_everystate();
    check::check(
        ir,
        &Options {
            checker: Checker::everystate(),
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope,
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

/// `anabasis.toml` of a copy of `from`, with `edit` applied to its text.
fn copy_with_config(from: &Path, to: &Path, edit: impl Fn(&str) -> String) {
    common::copy_project(from, to);
    let file = to.join("anabasis.toml");
    let text = fs::read_to_string(&file).expect("anabasis.toml");
    fs::write(&file, edit(&text)).expect("write anabasis.toml");
}

/// Without generic mode the Express app has no entry point: nothing is
/// checked, and every write is listed as reached by none.
#[test]
fn without_generic_mode_the_express_app_has_no_entry_point() {
    let tmp = TempDir::new("generic-framework-mode");
    copy_with_config(&case(EXPRESS, "buggy"), &tmp.0, |text| {
        text.split("[entry_points]")
            .next()
            .expect("text")
            .to_owned()
    });
    let ir = extract(&tmp.0);
    assert!(ir.processes.is_empty(), "{:#?}", ir.processes);
    let unreached = ir
        .uncovered
        .iter()
        .filter(|u| u.why.contains("no recognized entry point reaches it"))
        .count();
    // create, markPaid, markShipped, setStatus.
    assert_eq!(unreached, 4, "{:#?}", ir.uncovered);
}

/// The scope is what makes the fixed twin pass: as its own entry point the
/// repository's `setStatus` writes any status by id.
#[test]
fn the_repository_breaks_the_fixed_twin_unless_the_scope_leaves_it_out() {
    let ir = ir_of(&case(EXPRESS, "fixed"));
    let whole = run(&ir, Scope::default());
    assert_eq!(whole.verdict(Promise::TerminalIsFinal), Verdict::Violated);
    assert_eq!(
        whole.verdict(Promise::TransitionIsGuarded),
        Verdict::Violated
    );

    let services = Scope {
        include: vec![Pattern::Class("*Service".into())],
        exclude: vec![],
    };
    let scoped = run(&ir, services);
    for promise in [
        Promise::TerminalIsFinal,
        Promise::TransitionIsGuarded,
        Promise::NoStaleTransition,
        Promise::NoDeadState,
    ] {
        assert_eq!(scoped.verdict(promise), Verdict::Holds, "{promise}");
    }
    let excluded: BTreeSet<&str> = scoped.entities[0]
        .scope
        .as_ref()
        .expect("a scope report")
        .excluded
        .iter()
        .filter(|x| x.writes)
        .map(|x| x.process.as_str())
        .collect();
    assert!(
        excluded.contains("OrderRepository.setStatus"),
        "{excluded:?}"
    );
}

fn check_json(dir: &Path) -> Value {
    common::require_everystate();
    let out = Command::new(BIN)
        .args(["check", "--format", "json"])
        .arg(dir)
        .output()
        .expect("run anabasis");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "{e}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn found_by(report: &Value) -> BTreeSet<(String, String)> {
    report["entry_points"]
        .as_array()
        .expect("entry_points")
        .iter()
        .map(|e| {
            (
                e["process"].as_str().expect("process").to_owned(),
                e["found_by"].as_str().expect("found_by").to_owned(),
            )
        })
        .collect()
}

#[test]
fn the_report_says_what_found_each_entry_point() {
    let express = found_by(&check_json(&case(EXPRESS, "buggy")));
    assert!(
        express.contains(&("ExpiryService.expireUnpaid".into(), "generic".into())),
        "{express:?}"
    );
    assert!(express.iter().all(|(_, by)| by == "generic"), "{express:?}");

    let nest = found_by(&check_json(&case("02-order-ship-cancel", "buggy")));
    assert!(!nest.is_empty());
    assert!(nest.iter().all(|(_, by)| by == "framework"), "{nest:?}");

    let text = Command::new(BIN)
        .arg("check")
        .arg(case(EXPRESS, "buggy"))
        .output()
        .expect("run anabasis");
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains(
            "generic: ExpiryService.expireUnpaid (exported) at src/services/expiry.service.ts:10:3"
        ),
        "{text}"
    );
}

/// In generic mode NestJS is a precision layer: a controller keeps its
/// route, and only what NestJS does not recognize is `exported`.
#[test]
fn nestjs_entry_points_keep_their_triggers_in_generic_mode() {
    let from = case("02-order-ship-cancel", "buggy");
    let framework = extract(&from);
    let tmp = TempDir::new("generic-nestjs");
    copy_with_config(&from, &tmp.0, |text| {
        format!("{text}\n[entry_points]\nmode = \"generic\"\n")
    });
    let generic = extract(&tmp.0);
    for p in &framework.processes {
        let same = generic
            .processes
            .iter()
            .find(|g| g.id == p.id)
            .unwrap_or_else(|| panic!("{} is gone in generic mode", p.id));
        assert_eq!(same, p);
        assert_eq!(same.trigger.found_by(), FoundBy::Framework);
    }
    let added: Vec<&str> = generic
        .processes
        .iter()
        .filter(|g| g.trigger == Trigger::Exported)
        .map(|g| g.id.as_str())
        .collect();
    assert!(
        !added.is_empty(),
        "the services are exported and reach the database"
    );
    assert_eq!(
        generic.processes.len(),
        framework.processes.len() + added.len()
    );
}

/// Every shape of exported code in `fixtures/generic-shapes`: a line marked
/// `// entry: <id>` opens exactly the entry points there are, a line marked
/// `// uncovered` is exactly what is listed as reached by none, and one
/// marked `// unread` an exported class expression generic mode does not
/// read.
#[test]
fn generic_mode_takes_exactly_the_exported_code_that_reaches_the_database() {
    let tmp = TempDir::new("generic-shapes");
    common::copy_fixture("generic-shapes", &tmp.0);
    let ir = extract(&tmp.0);

    let mut want_entries = BTreeSet::new();
    let mut want_uncovered = BTreeSet::new();
    let mut want_unread = BTreeSet::new();
    for file in ["src/jobs.ts", "src/runner.ts", "src/more.ts"] {
        let text = fs::read_to_string(tmp.0.join(file)).expect("source");
        for (i, line) in text.lines().enumerate() {
            if let Some((_, id)) = line.split_once("// entry: ") {
                want_entries.insert((id.trim().to_owned(), file.to_owned(), i + 1));
            }
            if line.ends_with("// uncovered") {
                want_uncovered.insert((file.to_owned(), i + 1));
            }
            if line.ends_with("// unread") {
                want_unread.insert((file.to_owned(), i + 1));
            }
        }
    }
    let got_entries: BTreeSet<(String, String, usize)> = ir
        .processes
        .iter()
        .map(|p| {
            assert_eq!(p.trigger, Trigger::Exported, "{}", p.id);
            (p.id.clone(), p.at.file.clone(), p.at.line as usize)
        })
        .collect();
    assert_eq!(got_entries, want_entries);

    let got_uncovered: BTreeSet<(String, usize)> = ir
        .uncovered
        .iter()
        .filter(|u| u.why.contains("no recognized entry point reaches it"))
        .map(|u| (u.at.file.clone(), u.at.line as usize))
        .collect();
    assert_eq!(got_uncovered, want_uncovered, "{:#?}", ir.uncovered);

    let got_unread: BTreeSet<(String, usize)> = ir
        .uncovered
        .iter()
        .filter(|u| u.why.contains("exported class expression"))
        .map(|u| (u.at.file.clone(), u.at.line as usize))
        .collect();
    assert_eq!(got_unread, want_unread, "{:#?}", ir.uncovered);
}
