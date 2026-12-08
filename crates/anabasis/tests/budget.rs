//! The budget per model (#92): a model that reaches its distinct states or
//! its time is stopped and reported as too large, not covered. Never a pass:
//! no promise of it holds, and `check` exits with `[check.budget] exit`
//! (default 3), not 0.
//!
//! The models come from the hand-written `expected-ir.json` of corpus case
//! 09, whose fixed twin keeps every promise and whose buggy twin breaks some.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use anabasis::check::{self, Budget, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::Ir;
use common::{BIN, TempDir, copy_project};
use serde_json::Value;

const CASE: &str = "09-wallet-close-deposit";

fn ir(variant: &str) -> Ir {
    let path = anabasis_corpus::cases_dir()
        .join(CASE)
        .join(variant)
        .join("expected-ir.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn checkers() -> Vec<Checker> {
    let mut out = vec![Checker::everystate()];
    match Checker::tlc() {
        Ok(tlc) => out.push(tlc),
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => eprintln!("TLC skipped: ANABASIS_TLC_JAR is not set"),
    }
    out
}

fn check(ir: &Ir, checker: Checker, budget: Budget) -> Report {
    check::check(
        ir,
        &Options {
            checker,
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

fn verdicts(report: &Report) -> Vec<(String, Verdict)> {
    let mut out: Vec<(String, Verdict)> = report
        .entities
        .iter()
        .flat_map(|e| {
            e.promises
                .iter()
                .map(|p| (format!("{} {}", e.entity, p.promise), p.verdict))
        })
        .collect();
    out.extend(
        report
            .promises
            .iter()
            .map(|p| (p.promise.clone(), p.verdict)),
    );
    out
}

/// Every promise of `report` is too large, with a note that says why, and
/// `check` exits with the budget's code.
fn assert_too_large(report: &Report, checker: &str, limit: &str) {
    let verdicts = verdicts(report);
    assert!(!verdicts.is_empty());
    for (name, verdict) in &verdicts {
        assert_eq!(
            *verdict,
            Verdict::TooLarge,
            "{checker}: {name} over its budget must be too large, not covered"
        );
    }
    let notes = report
        .entities
        .iter()
        .map(|e| &e.notes)
        .chain(report.promises.iter().map(|p| &p.notes));
    for notes in notes {
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("too large, not covered") && n.contains(limit)),
            "{checker}: a note says the model is too large ({limit}): {notes:?}"
        );
    }
    for promise in Promise::ALL {
        assert_eq!(
            report.verdict(promise),
            Verdict::TooLarge,
            "{checker}: {promise}"
        );
    }
    assert!(report.too_large());
    assert!(!report.violated() && !report.failed());
    assert_eq!(report.exit_code(), Budget::default().exit, "{checker}");
}

fn states(n: u64) -> Budget {
    Budget {
        states: n,
        ..Budget::default()
    }
}

#[test]
fn a_model_over_its_states_is_too_large_never_a_pass() {
    for checker in checkers() {
        let name = checker.name();
        // Within the default budget, the fixed twin keeps every promise.
        let full = check(&ir("fixed"), checker.clone(), Budget::default());
        assert!(
            verdicts(&full)
                .iter()
                .all(|(_, v)| matches!(v, Verdict::Holds | Verdict::NotApplicable)),
            "{name}: {:?}",
            verdicts(&full)
        );
        assert!(!full.too_large());
        assert_eq!(full.exit_code(), 0);
        let fixed = check(&ir("fixed"), checker.clone(), states(3));
        assert_too_large(&fixed, name, "distinct states");
        // A violation found before the stop does not make it violated either:
        // the model is not covered, and the user lowers its bounds to see it.
        let buggy = check(&ir("buggy"), checker.clone(), states(3));
        assert_too_large(&buggy, name, "distinct states");
        // Over the budget at the initial states, before any step.
        let initial = check(&ir("fixed"), checker.clone(), states(1));
        assert_too_large(&initial, name, "distinct states");
    }
}

#[test]
fn a_model_too_large_is_checked_again_next_time() {
    let opts = |budget| Options {
        checker: Checker::everystate(),
        instances: check::DEFAULT_INSTANCES,
        values: check::DEFAULT_VALUES,
        rows: check::DEFAULT_ROWS,
        symmetry: check::DEFAULT_SYMMETRY,
        budget,
        scope: check::Scope::default(),
        entity_scopes: Default::default(),
        out: None,
    };
    let ir = ir("fixed");
    let first = check::check_since(&ir, &opts(states(3)), &check::Baseline::default())
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(first.report.too_large());
    // The same slices, with a budget they fit: `watch` checks them again
    // rather than keep the earlier report.
    let again = check::check_since(&ir, &opts(Budget::default()), &first.baseline)
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(!again.report.too_large());
    assert_eq!(again.checked.len(), first.checked.len());
    // A pass under one budget is not one under a smaller budget.
    let tighter = check::check_since(&ir, &opts(states(3)), &again.baseline)
        .unwrap_or_else(|e| panic!("{e:?}"));
    assert!(tighter.report.too_large());
    assert_eq!(tighter.checked.len(), first.checked.len());
}

#[test]
fn a_model_out_of_time_is_too_large_never_a_pass() {
    for checker in checkers() {
        let name = checker.name();
        let report = check(
            &ir("fixed"),
            checker,
            Budget {
                total: 0,
                ..Budget::default()
            },
        );
        assert_too_large(&report, name, "time ran out");
    }
}

/// Building a model is inside its budget too (#116): one that cannot be
/// built in its time is too large, never a hang before any checker runs.
#[test]
fn a_model_that_cannot_be_built_in_time_is_too_large() {
    for checker in checkers() {
        let name = checker.name();
        let report = check(
            &ir("fixed"),
            checker,
            Budget {
                seconds: 0,
                ..Budget::default()
            },
        );
        assert_too_large(&report, name, "while the model was being built");
    }
}

/// `Doc` (OPEN, DONE) and one entry point that reads `rows` rows of it,
/// each by an id of its own, and closes the last: its model starts in one
/// case per choice of which of those rows are the tracked one, 2^rows.
fn many_rows(rows: usize) -> Ir {
    let at = |line: usize| format!("src/app.ts:{line}:1");
    let mut body: Vec<Value> = (0..rows)
        .map(|i| {
            serde_json::json!({
                "op": "read", "entity": "Doc", "row": {"id": format!("id{i}")}, "where": "any",
                "bind": format!("doc{i}"), "on_no_match": "throw", "at": at(i + 2),
            })
        })
        .collect();
    body.push(serde_json::json!({
        "op": "write", "entity": "Doc", "row": {"id": format!("id{}", rows - 1)},
        "where": {"in": ["OPEN"]}, "to": "DONE", "on_no_match": "noop", "at": at(rows + 2),
    }));
    let value = serde_json::json!({
        "ir": 14,
        "entities": [{
            "name": "Doc",
            "status": {"field": "status", "enum": "DocStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN", "terminal": ["DONE"], "generated": [],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
        }],
        "processes": [{
            "id": "DocsController.sweep",
            "trigger": {"kind": "http", "route": "POST /docs/sweep"},
            "at": at(1),
            "body": body,
        }],
        "transition_tables": [],
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

/// `Doc`, and one entry point that lists the open docs and, for each, reads
/// `rows` rows of it by ids the element holds: the cases are chosen in
/// the loop, per element.
fn many_rows_in_a_loop(rows: usize) -> Ir {
    let mut ir = many_rows(1);
    let at = |line: usize| format!("src/app.ts:{line}:1");
    let mut body: Vec<Value> = (0..rows)
        .map(|i| {
            serde_json::json!({
                "op": "read", "entity": "Doc", "row": {"id": format!("due[].ref{i}")},
                "where": "any", "bind": format!("doc{i}"), "on_no_match": "throw", "at": at(i + 3),
            })
        })
        .collect();
    body.push(serde_json::json!({
        "op": "write", "entity": "Doc", "row": {"id": "due[].id"}, "where": {"in": ["OPEN"]},
        "to": "DONE", "on_no_match": "noop", "at": at(rows + 3),
    }));
    let process = serde_json::json!({
        "id": "DocsController.sweep",
        "trigger": {"kind": "http", "route": "POST /docs/sweep"},
        "at": at(1),
        "body": [
            {"op": "read_many", "entity": "Doc", "where": {"in": ["OPEN"]}, "bind": "due", "at": at(2)},
            {"op": "for_each", "source": "due", "bind": "due[]", "at": at(2), "body": body},
        ],
    });
    ir.processes = vec![serde_json::from_value(process).unwrap_or_else(|e| panic!("not IR: {e}"))];
    ir
}

/// The same bound holds for the cases a loop chooses per element.
#[test]
fn a_loop_with_more_cases_than_states_is_too_large() {
    let small = check(
        &many_rows_in_a_loop(2),
        Checker::everystate(),
        Budget::default(),
    );
    assert!(!small.too_large(), "{:?}", verdicts(&small));
    let report = check(
        &many_rows_in_a_loop(40),
        Checker::everystate(),
        Budget::default(),
    );
    assert_too_large(&report, "everystate", "starts in 1099511627776 cases");
}

/// A slice whose model could not be built is never unchanged: it keeps only
/// the processes on the entity, so `check --changed` against a base with the
/// same slice still reports it too large (#116, review round 2).
#[test]
fn a_model_that_cannot_be_built_is_never_unchanged() {
    let ir = many_rows(40);
    let budget = Budget::default();
    let base = check::Baseline::unchecked(check::slices_budgeted(
        &ir,
        check::DEFAULT_INSTANCES,
        check::DEFAULT_VALUES,
        check::DEFAULT_ROWS,
        check::DEFAULT_SYMMETRY,
        &check::Scope::default(),
        &budget,
    ));
    let opts = Options {
        checker: Checker::everystate(),
        instances: check::DEFAULT_INSTANCES,
        values: check::DEFAULT_VALUES,
        rows: check::DEFAULT_ROWS,
        symmetry: check::DEFAULT_SYMMETRY,
        budget,
        scope: check::Scope::default(),
        entity_scopes: Default::default(),
        out: None,
    };
    let again = check::check_since(&ir, &opts, &base).unwrap_or_else(|e| panic!("{e:?}"));
    assert!(
        again.report.unchanged.is_empty(),
        "{:?}",
        again.report.unchanged
    );
    assert_too_large(&again.report, "everystate", "cases");
}

/// A process that starts in more cases than a run has states is too large
/// before its model is built: 2^40 cases would never finish building.
#[test]
fn a_process_with_more_cases_than_states_is_too_large() {
    let small = check(&many_rows(2), Checker::everystate(), Budget::default());
    assert!(!small.too_large(), "{:?}", verdicts(&small));
    let report = check(&many_rows(40), Checker::everystate(), Budget::default());
    assert_too_large(&report, "everystate", "starts in 1099511627776 cases");
}

/// A twin of case 09 with `[check.budget]` appended to its `anabasis.toml`.
fn project_variant(test: &str, variant: &str, budget: &str) -> (TempDir, std::path::PathBuf) {
    let dir = TempDir::new(&format!("budget-{test}"));
    let to = dir.0.join("app");
    copy_project(&anabasis_corpus::cases_dir().join(CASE).join(variant), &to);
    let toml = to.join("anabasis.toml");
    let mut text = fs::read_to_string(&toml).expect("anabasis.toml");
    text.push_str(&format!("\n[check.budget]\n{budget}\n"));
    fs::write(&toml, text).expect("anabasis.toml");
    (dir, to)
}

/// The fixed twin of case 09 with `[check.budget]` appended to its
/// `anabasis.toml`.
fn project(test: &str, budget: &str) -> (TempDir, std::path::PathBuf) {
    project_variant(test, "fixed", budget)
}

fn run(project: &Path, args: &[&str]) -> std::process::Output {
    Command::new(BIN)
        .arg("check")
        .arg(project)
        .args(args)
        .output()
        .expect("the binary runs")
}

#[test]
fn check_exits_with_the_configured_code_when_a_model_is_too_large() {
    let (_dir, app) = project("exit", "states = 3\nexit = 7");
    let out = run(&app, &["--format", "json"]);
    assert_eq!(
        out.status.code(),
        Some(7),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).expect("a JSON report");
    let verdicts: Vec<&str> = json["entities"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|e| e["promises"].as_array().into_iter().flatten())
        .chain(json["promises"].as_array().into_iter().flatten())
        .map(|p| p["verdict"].as_str().expect("a verdict"))
        .collect();
    assert!(!verdicts.is_empty());
    assert!(verdicts.iter().all(|v| *v == "too-large"), "{verdicts:?}");
    // The default code, and the text report says so.
    let (_dir, app) = project("default", "states = 3");
    let out = run(&app, &[]);
    assert_eq!(out.status.code(), Some(3));
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("too large, not covered"), "{text}");
    // `--update-baseline` would drop what it cannot see.
    let out = run(&app, &["--update-baseline"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(!app.join("anabasis.baseline.toml").exists());
    // Code scanning would close the alerts of a model with no results.
    let out = run(&app, &["--format", "sarif"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--format sarif needs every model"));
}

#[test]
fn a_model_out_of_time_is_killed_with_its_checker() {
    // Nine runs of the stateful process (`WalletsController.close` in the buggy
    // twin, whose undominated read stays stateful: 9! = 362,880 symmetry
    // permutations) take the checker far past a second, already while it builds
    // the model: it must stop there too.
    let (_dir, app) = project_variant("kill", "buggy", "seconds = 1\ntotal = 2");
    let toml = app.join("anabasis.toml");
    let text = fs::read_to_string(&toml).expect("anabasis.toml");
    fs::write(&toml, format!("[check]\ninstances = 9\n\n{text}")).expect("anabasis.toml");
    let start = std::time::Instant::now();
    let out = run(&app, &[]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        start.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("the time ran out"));
}

#[test]
fn a_budget_cannot_exit_0() {
    let (_dir, app) = project("zero", "exit = 0");
    let out = run(&app, &[]);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("never a pass"), "{err}");
}

#[test]
fn huge_model_fails_fast_without_running_checker() {
    let mut big = ir("fixed");
    let template = big.processes[0].clone();
    for i in 0..55 {
        let mut p = template.clone();
        p.id = format!("BulkController.op{i}");
        big.processes.push(p);
    }
    let start = std::time::Instant::now();
    let report = check(&big, Checker::everystate(), Budget::default());
    assert!(
        start.elapsed() < std::time::Duration::from_secs(5),
        "huge model must fail fast, took {:?}",
        start.elapsed()
    );
    assert_eq!(report.entities[0].runs, 0);
    assert_too_large(&report, "everystate", "5000000 distinct states");
}
