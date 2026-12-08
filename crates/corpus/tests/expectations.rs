//! The corpus is the oracle every milestone is accepted against, so these
//! tests check the oracle itself: complete, consistent, and pointing at the
//! code it describes. They need no database; the scenario tests under
//! `corpus/` prove separately that every planted bug is real.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anabasis_corpus::{Location, Project, Promise, Variant, Verdict, cases_dir, load};

fn corpus() -> Vec<Project> {
    load(&cases_dir()).unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn the_corpus_stays_small() {
    let cases: BTreeSet<_> = corpus().into_iter().map(|p| p.case).collect();
    assert!(
        // v1.x, v0.8, and Spec creator add a case per pattern (46 through #136, plus 6 for #150, 2 for #66, 3 for #100, and 1 each for #200, #127, #131, #59, #65, #61, #60, #57, #213, #228, #229, and [trust]).
        (5..=69).contains(&cases.len()),
        "{} cases: {cases:?}",
        cases.len()
    );
}

#[test]
fn every_project_gives_a_verdict_for_every_promise() {
    for project in corpus() {
        let listed: Vec<_> = project.expected.promises.keys().copied().collect();
        assert_eq!(listed, Promise::ALL, "{}", project.id());
    }
}

#[test]
fn violations_say_where_and_why_and_other_verdicts_point_nowhere() {
    for project in corpus() {
        let all = project
            .expected
            .promises
            .iter()
            .map(|(p, e)| (p.name().to_owned(), e))
            .chain(project.expected.user.iter().map(|(n, e)| (n.clone(), e)));
        for (promise, expectation) in all {
            let context = format!("{} {promise}", project.id());
            match expectation.verdict {
                Verdict::Violated => {
                    assert!(
                        !expectation.at.is_empty(),
                        "{context}: a violation needs `at`"
                    );
                    assert!(
                        expectation.why.is_some(),
                        "{context}: a violation needs `why`"
                    );
                }
                Verdict::NotApplicable => {
                    assert!(expectation.at.is_empty(), "{context}: n/a cannot have `at`");
                    assert!(expectation.why.is_some(), "{context}: n/a needs `why`");
                }
                Verdict::Holds => assert!(
                    expectation.at.is_empty(),
                    "{context}: holds cannot have `at`"
                ),
            }
        }
    }
}

#[test]
fn buggy_twins_break_a_promise_and_fixed_twins_break_none() {
    for project in corpus() {
        let broken = project
            .expected
            .promises
            .values()
            .chain(project.expected.user.values())
            .filter(|e| e.verdict == Verdict::Violated)
            .count();
        match project.variant {
            Variant::Buggy => assert!(broken > 0, "{} breaks nothing", project.id()),
            Variant::Fixed => assert_eq!(broken, 0, "{} still breaks a promise", project.id()),
        }
    }
}

#[test]
fn every_promise_is_broken_by_some_buggy_twin() {
    let projects = corpus();
    for promise in Promise::ALL {
        let breakers: Vec<_> = projects
            .iter()
            .filter(|p| p.expected.promises[&promise].verdict == Verdict::Violated)
            .map(Project::id)
            .collect();
        assert!(!breakers.is_empty(), "no case breaks {promise}");
    }
}

#[test]
fn twins_share_their_config_and_which_promises_apply() {
    let projects = corpus();
    for pair in projects.chunks(2) {
        let [buggy, fixed] = pair else {
            unreachable!("load returns twins in pairs")
        };
        assert_eq!(
            format!("{:?}", buggy.config),
            format!("{:?}", fixed.config),
            "{}: the fix must not need different input",
            buggy.case
        );
        for promise in Promise::ALL {
            let applies =
                |p: &Project| p.expected.promises[&promise].verdict != Verdict::NotApplicable;
            assert_eq!(
                applies(buggy),
                applies(fixed),
                "{}: twins disagree on whether {promise} applies",
                buggy.case
            );
        }
    }
}

#[test]
fn locations_point_at_the_code_they_describe() {
    for project in corpus() {
        let promises = project
            .expected
            .promises
            .iter()
            .flat_map(|(p, e)| e.at.iter().map(move |l| (p.name(), l)))
            .chain(
                project
                    .expected
                    .user
                    .iter()
                    .flat_map(|(n, e)| e.at.iter().map(move |l| (n.as_str(), l))),
            );
        for (label, location) in promises {
            check_location(&project, label, location);
        }
        for uncovered in &project.expected.uncovered {
            let location = Location {
                file: uncovered.file.clone(),
                line: uncovered.line,
                snippet: uncovered.snippet.clone(),
                transitions: Vec::new(),
                state: None,
            };
            check_location(&project, "uncovered", &location);
        }
    }
}

fn check_location(project: &Project, label: &str, location: &Location) {
    let path = project.dir.join(&location.file);
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{} {label}: {}: {e}", project.id(), path.display()));
    let line = text
        .lines()
        .nth(location.line.saturating_sub(1))
        .unwrap_or_else(|| {
            panic!(
                "{} {label}: {} has no line {}",
                project.id(),
                location.file.display(),
                location.line
            )
        });
    assert!(
        line.contains(&location.snippet),
        "{} {label}: {}:{} is `{}`, expected it to contain `{}`",
        project.id(),
        location.file.display(),
        location.line,
        line.trim(),
        location.snippet
    );
}

/// `expected.toml` gives a verdict for exactly the promises the project's
/// `anabasis.promises.ts` declares, and both twins declare the same ones: the
/// fix must not need different promises.
#[test]
fn user_promises_in_expected_toml_are_the_ones_the_project_declares() {
    let projects = corpus();
    for project in &projects {
        let file = project.dir.join("anabasis.promises.ts");
        let text = fs::read_to_string(&file).unwrap_or_default();
        // `promise<M>('name', ...)` and `step<M>('name', ...)` declare `name`
        // (written on the next line when the call is split); `lease<M>('name',
        // ...)` declares the two promises of a lease.
        let joined = text.replace(">(\n", ">(");
        let declared: BTreeSet<String> = joined
            .lines()
            .flat_map(|l| {
                let line = l.trim_start();
                let (rest, suffixes): (_, &[&str]) = match line
                    .strip_prefix("promise<")
                    .or_else(|| line.strip_prefix("step<"))
                {
                    Some(rest) => (Some(rest), &[""]),
                    None => (line.strip_prefix("lease<"), &["/after-expiry", "/fenced"]),
                };
                let name = rest
                    .and_then(|r| r.split_once(">("))
                    .and_then(|(_, r)| r.trim_start().strip_prefix('\''))
                    .and_then(|r| r.split_once('\''))
                    .map(|(name, _)| name);
                suffixes
                    .iter()
                    .filter_map(move |s| name.map(|n| format!("{n}{s}")))
                    .collect::<Vec<_>>()
            })
            .collect();
        let expected: BTreeSet<String> = project.expected.user.keys().cloned().collect();
        assert_eq!(declared, expected, "{}", project.id());
        for e in project.expected.user.values() {
            assert!(
                e.at.iter()
                    .all(|l| l.transitions.is_empty() && l.state.is_none()),
                "{}: a user promise lists places only",
                project.id()
            );
        }
    }
    for pair in projects.chunks(2) {
        let read = |p: &Project| fs::read_to_string(p.dir.join("anabasis.promises.ts")).ok();
        assert_eq!(read(&pair[0]), read(&pair[1]), "{}", pair[0].case);
    }
}

#[test]
fn statuses_named_in_expectations_and_config_exist_in_the_schema() {
    for project in corpus() {
        let schema =
            fs::read_to_string(project.dir.join("prisma/schema.prisma")).expect("schema.prisma");
        let mut statuses = BTreeSet::new();
        for (entity, config) in &project.config.entities {
            let values = status_values(&schema, entity)
                .unwrap_or_else(|| panic!("{}: no `status` enum on model {entity}", project.id()));
            for terminal in &config.terminal {
                assert!(
                    values.contains(terminal),
                    "{}: terminal {terminal} is not a {entity} status",
                    project.id()
                );
            }
            statuses.extend(values);
        }
        let named = project
            .expected
            .promises
            .values()
            .flat_map(|e| &e.at)
            .flat_map(|l| {
                let ends = l.transitions.iter().flat_map(|t| {
                    let (from, to) = split_transition(t);
                    [from, to]
                });
                ends.chain(l.state.as_deref())
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            });
        for status in named {
            assert!(
                statuses.contains(&status),
                "{}: {status} is not a status in the schema",
                project.id()
            );
        }
    }
}

#[test]
fn listed_transitions_change_the_status_and_terminal_ones_leave_a_terminal() {
    for project in corpus() {
        let terminal: BTreeSet<_> = project
            .config
            .entities
            .values()
            .flat_map(|e| &e.terminal)
            .map(String::as_str)
            .collect();
        for (promise, expectation) in &project.expected.promises {
            for transition in expectation.at.iter().flat_map(|l| &l.transitions) {
                let (from, to) = split_transition(transition);
                let context = format!("{} {promise}: `{transition}`", project.id());
                assert_ne!(
                    from, to,
                    "{context} changes nothing, so it is not a transition"
                );
                if *promise == Promise::TerminalIsFinal {
                    assert!(
                        terminal.contains(from),
                        "{context} does not leave a terminal status"
                    );
                }
            }
        }
    }
}

/// `"FROM -> TO"` into its two statuses.
fn split_transition(transition: &str) -> (&str, &str) {
    transition
        .split_once(" -> ")
        .unwrap_or_else(|| panic!("`{transition}` is not `FROM -> TO`"))
}

#[test]
fn not_applicable_matches_what_the_project_declares() {
    for project in corpus() {
        let has_terminal = project
            .config
            .entities
            .values()
            .any(|e| !e.terminal.is_empty());
        let terminal_na =
            project.expected.promises[&Promise::TerminalIsFinal].verdict == Verdict::NotApplicable;
        assert_eq!(
            terminal_na,
            !has_terminal,
            "{}: terminal-is-final n/a vs config",
            project.id()
        );

        let has_table = source_contains(&project.dir.join("src"), "_PREDECESSORS");
        let table_na = project.expected.promises[&Promise::FollowsTransitionTable].verdict
            == Verdict::NotApplicable;
        assert_eq!(
            table_na,
            !has_table,
            "{}: follows-transition-table n/a vs code",
            project.id()
        );
    }
}

/// Values of the enum that types `model <entity>`'s `status` field. A line
/// scanner, enough for the corpus schemas; it is not anabasis's schema reader.
fn status_values(schema: &str, entity: &str) -> Option<BTreeSet<String>> {
    let status_type = block(schema, "model", entity)?
        .find_map(|line| {
            line.strip_prefix("status")
                .and_then(|rest| rest.split_whitespace().next())
        })?
        .to_owned();
    let values = block(schema, "enum", &status_type)?
        .filter_map(|line| line.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    Some(values)
}

fn block<'a>(schema: &'a str, keyword: &str, name: &str) -> Option<impl Iterator<Item = &'a str>> {
    let header = format!("{keyword} {name} {{");
    let start = schema.lines().position(|l| l.trim() == header)?;
    Some(
        schema
            .lines()
            .skip(start + 1)
            .map(str::trim)
            .take_while(|l| *l != "}")
            .filter(|l| !l.is_empty()),
    )
}

fn source_contains(dir: &Path, needle: &str) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        if path.file_name().is_some_and(|n| n == "generated") {
            false
        } else if path.is_dir() {
            source_contains(&path, needle)
        } else {
            path.extension().is_some_and(|e| e == "ts")
                && fs::read_to_string(&path).is_ok_and(|text| text.contains(needle))
        }
    })
}
