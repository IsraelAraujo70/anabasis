//! Acceptance for M2 and M4: on every corpus project, `check` gives the
//! verdict `expected.toml` asks for on each promise (built in, or from
//! `anabasis.promises.ts`), reports a violation exactly at the locations it
//! lists, with exactly the offending transitions it lists, and TLC agrees
//! with everystate on all of it.
//!
//! The models are generated from the hand-written `expected-ir.json` (the
//! extractor is tested up to the IR, the generator from it). everystate is
//! built in; TLC runs when `ANABASIS_TLC_JAR` is set, and must when
//! `ANABASIS_REQUIRE_TLC` is.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anabasis::check::report::PlaceFinding;
use anabasis::check::{self, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::Ir;
use anabasis_corpus::{Project, cases_dir, load};

fn corpus() -> Vec<Project> {
    load(&cases_dir()).unwrap_or_else(|e| panic!("{e}"))
}

fn ir_of(project: &Project) -> Ir {
    let path = project.dir.join("expected-ir.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn everystate() -> Checker {
    Checker::everystate()
}

/// The scope the project's `anabasis.toml` declares.
fn scope_of(project: &Project) -> check::Scope {
    project
        .config
        .scope
        .clone()
        .map(|v| {
            v.try_into()
                .unwrap_or_else(|e| panic!("{}: {e}", project.id()))
        })
        .unwrap_or_default()
}

fn run(ir: &Ir, checker: Checker, scope: check::Scope) -> Report {
    check::check(
        ir,
        &Options {
            checker,
            instances: check::DEFAULT_INSTANCES,
            values: check::DEFAULT_VALUES,
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: check::Budget::HOUR,
            scope,
            entity_scopes: Default::default(),
            out: None,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

fn to_corpus(promise: Promise) -> anabasis_corpus::Promise {
    use anabasis_corpus::Promise as P;
    match promise {
        Promise::TerminalIsFinal => P::TerminalIsFinal,
        Promise::TransitionIsGuarded => P::TransitionIsGuarded,
        Promise::NoStaleTransition => P::NoStaleTransition,
        Promise::NoDeadState => P::NoDeadState,
        Promise::FollowsTransitionTable => P::FollowsTransitionTable,
    }
}

fn to_corpus_verdict(verdict: Verdict) -> anabasis_corpus::Verdict {
    match verdict {
        Verdict::Holds => anabasis_corpus::Verdict::Holds,
        Verdict::Violated => anabasis_corpus::Verdict::Violated,
        Verdict::NotApplicable => anabasis_corpus::Verdict::NotApplicable,
        Verdict::TooLarge => panic!("a corpus model went over its budget"),
    }
}

/// Per promise: where it is violated (`file:line`, or the status for
/// `no-dead-state`) and, for writes, the offending transitions.
type Places = BTreeMap<String, BTreeSet<String>>;

fn reported(report: &Report, promise: Promise) -> Places {
    let mut out = Places::new();
    for entity in &report.entities {
        for p in entity.promises.iter().filter(|p| p.promise == promise) {
            for f in p.per_place() {
                match f {
                    PlaceFinding::Write {
                        at, transitions, ..
                    } => {
                        out.entry(format!("{}:{}", at.file, at.line))
                            .or_default()
                            .extend(
                                transitions
                                    .iter()
                                    .map(|t| format!("{} -> {}", t.from, t.to)),
                            );
                    }
                    PlaceFinding::Unguarded { at, .. } => {
                        out.entry(format!("{}:{}", at.file, at.line)).or_default();
                    }
                    PlaceFinding::State { state, .. } => {
                        out.entry(state.to_owned()).or_default();
                    }
                }
            }
        }
    }
    out
}

fn expected(project: &Project, promise: Promise) -> (anabasis_corpus::Verdict, Places, bool) {
    let e = &project.expected.promises[&to_corpus(promise)];
    let mut places = Places::new();
    let mut exact = true;
    for at in &e.at {
        let key = match &at.state {
            Some(state) => state.clone(),
            None => format!("{}:{}", at.file.display(), at.line),
        };
        if at.transitions.is_empty()
            && at.state.is_none()
            && promise != Promise::TransitionIsGuarded
        {
            exact = false;
        }
        places
            .entry(key)
            .or_default()
            .extend(at.transitions.iter().cloned());
    }
    (e.verdict, places, exact)
}

#[test]
fn every_corpus_project_gets_the_expected_verdict_at_the_expected_places() {
    let checker = everystate();
    let mut failures = Vec::new();
    for project in corpus() {
        let report = run(&ir_of(&project), checker.clone(), scope_of(&project));
        for promise in Promise::ALL {
            let (want, places, exact) = expected(&project, promise);
            let got = to_corpus_verdict(report.verdict(promise));
            if got != want {
                failures.push(format!(
                    "{} {promise}: {got:?}, expected {want:?}\n{}",
                    project.id(),
                    check::report::render(&report)
                ));
                continue;
            }
            let found = reported(&report, promise);
            let same = if exact {
                found == places
            } else {
                found.keys().eq(places.keys())
            };
            if !same {
                failures.push(format!(
                    "{} {promise}: reported {found:?}, expected {places:?}",
                    project.id()
                ));
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n\n"));
}

/// Where each user promise is violated, as `file:line`.
fn user_places(report: &Report) -> BTreeMap<String, (Verdict, BTreeSet<String>)> {
    report
        .promises
        .iter()
        .map(|p| {
            let places = p
                .per_place()
                .map(|f| format!("{}:{}", f.at.file, f.at.line))
                .collect();
            (p.promise.clone(), (p.verdict, places))
        })
        .collect()
}

#[test]
fn every_user_promise_gets_the_expected_verdict_at_the_expected_places() {
    let checker = everystate();
    let mut failures = Vec::new();
    for project in corpus() {
        let report = run(&ir_of(&project), checker.clone(), scope_of(&project));
        let got = user_places(&report);
        let want: BTreeMap<String, (anabasis_corpus::Verdict, BTreeSet<String>)> = project
            .expected
            .user
            .iter()
            .map(|(name, e)| {
                let places =
                    e.at.iter()
                        .map(|at| format!("{}:{}", at.file.display(), at.line))
                        .collect();
                (name.clone(), (e.verdict, places))
            })
            .collect();
        let got: BTreeMap<String, (anabasis_corpus::Verdict, BTreeSet<String>)> = got
            .into_iter()
            .map(|(n, (v, p))| (n, (to_corpus_verdict(v), p)))
            .collect();
        if got != want {
            failures.push(format!(
                "{}: reported {got:?}, expected {want:?}\n{}",
                project.id(),
                check::report::render(&report)
            ));
        }
        // A counterexample ends at the step it is reported for.
        for p in &report.promises {
            for f in p.per_place() {
                let trace = f.trace();
                let last = trace.last().map(|s| &s.at);
                if last != Some(f.at) {
                    failures.push(format!(
                        "{} {}: the counterexample ends at {last:?}, not {}",
                        project.id(),
                        p.promise,
                        f.at
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "\n{}", failures.join("\n\n"));
}

/// Every counterexample ends at the write it is reported for, with the
/// transition it names.
#[test]
fn counterexamples_end_at_the_offending_write() {
    let checker = everystate();
    for project in corpus() {
        let report = run(&ir_of(&project), checker.clone(), scope_of(&project));
        for entity in &report.entities {
            for p in &entity.promises {
                for f in p.per_place() {
                    let PlaceFinding::Write {
                        at, transitions, ..
                    } = f
                    else {
                        continue;
                    };
                    for t in transitions {
                        let trace = t.trace();
                        let last = trace.last().unwrap_or_else(|| {
                            panic!("{} {}: empty counterexample", project.id(), p.promise)
                        });
                        assert_eq!(&last.at, at, "{} {}", project.id(), p.promise);
                        assert!(
                            last.what.contains(&format!("{} -> {}", t.from, t.to)),
                            "{} {}: the last step is `{}`, not {} -> {}",
                            project.id(),
                            p.promise,
                            last.what,
                            t.from,
                            t.to
                        );
                    }
                }
            }
        }
    }
}

/// What two checkers must agree on: verdicts, places, transitions and the
/// size of the state space.
fn summary(report: &Report) -> Vec<String> {
    let mut out = Vec::new();
    for p in &report.promises {
        out.push(format!("{} states={}", p.promise, p.states));
    }
    out.push(format!("{:?}", user_places(report)));
    for e in &report.entities {
        out.push(format!("{} states={}", e.entity, e.states));
        for promise in Promise::ALL {
            out.push(format!(
                "{} {promise} {} {:?}",
                e.entity,
                report.verdict(promise),
                reported(report, promise)
            ));
        }
    }
    out
}

#[test]
fn tlc_agrees_with_everystate_on_every_corpus_project() {
    let tlc = match Checker::tlc() {
        Ok(tlc) => tlc,
        Err(e) if std::env::var_os("ANABASIS_REQUIRE_TLC").is_some() => panic!("{e:?}"),
        Err(_) => {
            eprintln!("skipped: ANABASIS_TLC_JAR is not set");
            return;
        }
    };
    let everystate = everystate();
    let projects = corpus();
    let results: Vec<(String, Vec<String>, Vec<String>)> = std::thread::scope(|s| {
        let handles: Vec<_> = projects
            .iter()
            .map(|project| {
                let (tlc, everystate) = (tlc.clone(), everystate.clone());
                s.spawn(move || {
                    let ir = ir_of(project);
                    let a = summary(&run(&ir, everystate, scope_of(project)));
                    let b = summary(&run(&ir, tlc, scope_of(project)));
                    (project.id(), a, b)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().expect("a checker thread"))
            .collect()
    });
    for (id, a, b) in results {
        assert_eq!(a, b, "{id}: everystate (left) and TLC (right) disagree");
    }
}

/// `--out` relative to where the command runs: the checker reads the
/// modules from there.
#[test]
fn the_cli_checks_with_a_relative_out_directory() {
    let project = cases_dir().join("02-order-ship-cancel/buggy");
    let cwd = std::env::temp_dir().join(format!("anabasis-relative-out-{}", std::process::id()));
    fs::create_dir_all(&cwd).expect("a directory");
    let out = Command::new(env!("CARGO_BIN_EXE_anabasis"))
        .current_dir(&cwd)
        .arg("check")
        .arg(&project)
        .args(["--out", "models"])
        .output()
        .expect("the binary runs");
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("terminal-is-final         violated"),
        "{text}"
    );
    let kept = fs::read_dir(cwd.join("models"))
        .expect("the models are kept")
        .filter(|e| {
            e.as_ref()
                .is_ok_and(|e| e.path().extension().is_some_and(|x| x == "tla"))
        })
        .count();
    assert!(kept > 0);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn the_cli_checks_a_project_and_exits_by_verdict() {
    let bin = env!("CARGO_BIN_EXE_anabasis");
    everystate();
    let projects = corpus();
    let dir = |id: &str| -> PathBuf {
        projects
            .iter()
            .find(|p| p.id() == id)
            .unwrap_or_else(|| panic!("{id} exists"))
            .dir
            .clone()
    };
    let out = Command::new(bin)
        .arg("check")
        .arg(dir("02-order-ship-cancel/buggy"))
        .output()
        .expect("the binary runs");
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for line in [
        "terminal-is-final         violated",
        "src/orders/orders.service.ts:21:14  CANCELLED -> SHIPPED, DELIVERED -> SHIPPED",
        "OrdersController.ship #1: writes CANCELLED -> SHIPPED, commits",
        "no-dead-state             holds",
    ] {
        assert!(text.contains(line), "missing `{line}` in\n{text}");
    }

    let keep = std::env::temp_dir().join(format!("anabasis-cli-{}", std::process::id()));
    let out = Command::new(bin)
        .arg("check")
        .arg(dir("02-order-ship-cancel/fixed"))
        .args(["--format", "json", "--out"])
        .arg(&keep)
        .output()
        .expect("the binary runs");
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("stdout is JSON");
    assert_eq!(json["entities"][0]["entity"], "Order");
    assert!(keep.join("Anabasis_Order.tla").is_file());
    assert!(keep.join("Anabasis_Order.cfg").is_file());
    let _ = fs::remove_dir_all(&keep);
}

#[test]
fn the_cli_says_when_there_is_nothing_to_check() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/no-status-enum");
    let out = Command::new(common::BIN)
        .arg("check")
        .arg(&fixture)
        .output()
        .expect("the binary runs");
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains(
            "Nothing checked: no model with a `status` enum field, and no promise in anabasis.promises.ts"
        ),
        "expected empty-check message in:\n{text}"
    );

    let json_out = Command::new(common::BIN)
        .args(["check", "--format", "json"])
        .arg(&fixture)
        .output()
        .expect("the binary runs");
    assert_eq!(
        json_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&json_out.stdout).expect("stdout is JSON");
    assert_eq!(json["check"], anabasis::check::report::VERSION);
    assert_eq!(json["entities"], serde_json::json!([]));
    assert!(json.get("promises").is_none(), "{json}");
}

#[test]
fn changed_empty_run_keeps_unchanged_message_without_nothing_checked() {
    let dir = common::TempDir::new("check-changed-empty");
    let project = dir.0.join("app");
    common::copy_fixture("two-entities", &project);
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&dir.0)
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "--quiet", "--initial-branch=main"]);
    git(&["add", "--all"]);
    git(&["commit", "--quiet", "-m", "initial"]);

    let out = Command::new(common::BIN)
        .args(["check", "--changed", "HEAD"])
        .arg(&project)
        .output()
        .expect("the binary runs");
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("Unchanged since "), "{text}");
    assert!(text.contains("not checked: Order, Invoice"), "{text}");
    assert!(
        !text.contains("Nothing checked:"),
        "changed run with unchanged entities must not print Nothing checked:\n{text}"
    );
}
