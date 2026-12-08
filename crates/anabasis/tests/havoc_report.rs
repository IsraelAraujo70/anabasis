//! Compact havoc-step findings in check report v10 (#143): one `havoc` group
//! per promise holds every havoc place whose events came from the havoc step
//! alone, with one trace per transition; the per-place view rebinds the last
//! step on demand; places with events of their own stay ordinary findings;
//! over-budget clears groups; and the baseline tracks every `(place,
//! transition)` slot individually.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anabasis::baseline;
use anabasis::check::report::{self, Mark, PlaceFinding, UserFinding};
use anabasis::check::sarif::{self, Root};
use anabasis::check::{self, Budget, Checker, Finding, Options, Promise, Report, Verdict};
use anabasis::ir::Ir;
use serde_json::{Value, json};

fn loc(file: &str, line: u32) -> String {
    format!("{file}:{line}:1")
}

fn process(id: &str, file: &str, line: u32, body: Vec<Value>) -> Value {
    json!({
        "id": id,
        "trigger": {"kind": "http", "route": format!("POST /{id}")},
        "at": loc(file, line),
        "body": body,
    })
}

fn order_ir(processes: Vec<Value>, with_table: bool, promises: Vec<Value>) -> Ir {
    let states: Vec<Value> = ["PENDING", "PAID", "SHIPPED", "CANCELLED"]
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"name": s, "at": format!("prisma/schema.prisma:{}:3", i + 2)}))
        .collect();
    let tables = if with_table {
        vec![json!({
            "name": "ORDER_PREDECESSORS",
            "entity": "Order",
            "at": "src/orders.ts:1:1",
            "predecessors": {
                "PENDING": [],
                "PAID": ["PENDING"],
                "SHIPPED": ["PAID"],
                "CANCELLED": ["PENDING", "PAID"],
            }
        })]
    } else {
        vec![]
    };
    let value = json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:10:3"},
            "default": "PENDING",
            "terminal": ["SHIPPED", "CANCELLED"],
            "generated": ["id"],
            "states": states,
            "fields": [{"name": "total", "at": "prisma/schema.prisma:11:3"}],
        }],
        "processes": processes,
        "transition_tables": tables,
        "promises": promises,
        "uncovered": [],
    });
    serde_json::from_value(value).unwrap_or_else(|e| panic!("not IR: {e}"))
}

fn create_order(file: &str, line: u32) -> Value {
    json!({
        "op": "create",
        "entity": "Order",
        "status": {"default": true},
        "set": {"total": 0},
        "at": loc(file, line),
    })
}

fn write_status(file: &str, line: u32, filter: Value, to: &str) -> Value {
    json!({
        "op": "write",
        "entity": "Order",
        "row": {"id": "id"},
        "where": filter,
        "to": to,
        "on_no_match": "noop",
        "at": loc(file, line),
    })
}

fn havoc(file: &str, line: u32, via: &[&str]) -> Value {
    let mut op = json!({
        "op": "havoc",
        "entity": "Order",
        "at": loc(file, line),
    });
    if !via.is_empty() {
        op["via"] = json!(via);
    }
    op
}

fn run_with_budget(ir: &Ir, budget: Budget) -> Report {
    check::check(
        ir,
        &Options {
            checker: Checker::everystate(),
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

fn run(ir: &Ir) -> Report {
    run_with_budget(ir, Budget::HOUR)
}

/// Every havoc place is in the `havoc` finding of each violated built-in
/// promise exactly once, with every transition and its trace once, and no
/// ordinary write finding duplicates a `(place, transition)` the group gives.
#[test]
fn built_in_havoc_group_lists_every_place_once_without_duplicates() {
    let ir = order_ir(
        vec![
            process(
                "Orders.create",
                "src/orders.ts",
                1,
                vec![create_order("src/orders.ts", 2)],
            ),
            process(
                "Orders.pay",
                "src/orders.ts",
                10,
                vec![write_status(
                    "src/orders.ts",
                    11,
                    json!({"in": ["PENDING"]}),
                    "PAID",
                )],
            ),
            process(
                "Orders.sync",
                "src/orders.ts",
                20,
                vec![
                    json!({
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "order",
                        "on_no_match": "throw",
                        "at": loc("src/orders.ts", 21),
                    }),
                    json!({
                        "op": "if",
                        "cond": {"status": "order", "not_in": ["PAID"]},
                        "at": loc("src/orders.ts", 22),
                        "then": [{"op": "throw", "at": loc("src/orders.ts", 23)}],
                    }),
                    write_status("src/orders.ts", 25, json!("any"), "SHIPPED"),
                    havoc("src/orders.ts", 40, &[]),
                ],
            ),
            process(
                "Orders.legacyA",
                "src/legacy-a.ts",
                10,
                vec![havoc("src/legacy-a.ts", 15, &["src/legacy-a.ts:12:1"])],
            ),
            process(
                "Orders.legacyB",
                "src/legacy-b.ts",
                10,
                vec![havoc("src/legacy-b.ts", 20, &[])],
            ),
        ],
        true,
        vec![],
    );
    let report = run(&ir);
    let expected_places = vec![
        "src/legacy-a.ts:15:1".to_owned(),
        "src/legacy-b.ts:20:1".to_owned(),
        "src/orders.ts:40:1".to_owned(),
    ];

    for promise in [
        Promise::TerminalIsFinal,
        Promise::NoStaleTransition,
        Promise::FollowsTransitionTable,
    ] {
        let pr = report.entities[0]
            .promises
            .iter()
            .find(|p| p.promise == promise)
            .expect("promise report");
        assert_eq!(pr.verdict, Verdict::Violated, "{promise}");

        let mut ordinary_places = BTreeSet::new();
        let mut havoc_groups = 0;
        let mut saw_havoc = false;

        for f in &pr.findings {
            match f {
                Finding::Write { at, .. } => {
                    assert!(!saw_havoc, "{promise}: ordinary write after havoc group");
                    ordinary_places.insert(at.to_string());
                }
                Finding::Havoc {
                    places,
                    transitions,
                } => {
                    saw_havoc = true;
                    havoc_groups += 1;
                    let got_places: Vec<String> = places.iter().map(|p| p.at.to_string()).collect();
                    assert_eq!(got_places, expected_places, "{promise}: havoc places");
                    assert!(!transitions.is_empty(), "{promise}: transitions");

                    // Transitions are unique and sorted by (from, to), each with one trace
                    // whose last step is shown at places[0].
                    let pairs: Vec<(&str, &str)> = transitions
                        .iter()
                        .map(|t| (t.from.as_str(), t.to.as_str()))
                        .collect();
                    let mut sorted = pairs.clone();
                    sorted.sort();
                    sorted.dedup();
                    assert_eq!(pairs, sorted, "{promise}: transitions sorted and unique");

                    for t in transitions {
                        let last = t.trace.last().expect("non-empty trace");
                        assert_eq!(last.at, places[0].at, "{promise}");
                        assert_eq!(last.process, places[0].process, "{promise}");
                        assert_eq!(last.via, places[0].via, "{promise}");
                    }
                    // No ordinary write duplicates any place in the group.
                    for p in places {
                        assert!(
                            !ordinary_places.contains(&p.at.to_string()),
                            "{promise}: {} in both Write and Havoc",
                            p.at
                        );
                    }
                }
                other => panic!("{promise}: unexpected finding {other:?}"),
            }
        }
        assert_eq!(havoc_groups, 1, "{promise}: exactly one havoc group");
        assert!(
            ordinary_places.contains("src/orders.ts:25:1"),
            "{promise}: ordinary write kept"
        );
    }

    // Check JSON shape: `kind: "havoc"`, `via` skipped when empty, `baseline` skipped when unset.
    let json = serde_json::to_value(&report).expect("serializes");
    assert_eq!(json["check"], anabasis::check::report::VERSION);
    let term = json["entities"][0]["promises"]
        .as_array()
        .expect("promises")
        .iter()
        .find(|p| p["promise"] == "terminal-is-final")
        .expect("terminal-is-final");
    let group = term["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .find(|f| f["kind"] == "havoc")
        .expect("havoc finding in JSON");
    assert!(group["places"][0].get("via").is_some(), "{group}");
    assert!(group["places"][1].get("via").is_none(), "{group}");
    assert!(group["places"][0].get("baseline").is_none(), "{group}");
}

/// The per-place view yields every write and havoc place in `at`-text order,
/// and for every havoc place gives a trace whose last step is at that place
/// with that place's process and call path.
#[test]
fn per_place_view_rebinds_last_step_to_each_havoc_place() {
    let ir = order_ir(
        vec![
            process(
                "Orders.create",
                "src/orders.ts",
                1,
                vec![create_order("src/orders.ts", 2)],
            ),
            process(
                "Orders.ordinary",
                "src/orders.ts",
                45,
                vec![
                    json!({
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "order",
                        "on_no_match": "throw",
                        "at": loc("src/orders.ts", 46),
                    }),
                    json!({
                        "op": "if",
                        "cond": {"status": "order", "not_in": ["PAID"]},
                        "at": loc("src/orders.ts", 47),
                        "then": [{"op": "throw", "at": loc("src/orders.ts", 48)}],
                    }),
                    write_status("src/orders.ts", 50, json!("any"), "SHIPPED"),
                ],
            ),
            process(
                "Orders.legacyTen",
                "src/orders.ts",
                9,
                vec![havoc("src/orders.ts", 10, &["src/orders.ts:9:1"])],
            ),
            process(
                "Orders.legacyNinetyNine",
                "src/orders.ts",
                98,
                vec![havoc("src/orders.ts", 99, &[])],
            ),
            process(
                "Orders.legacyHundred",
                "src/orders.ts",
                99,
                vec![havoc("src/orders.ts", 100, &["src/orders.ts:99:1"])],
            ),
        ],
        false,
        vec![],
    );
    let report = run(&ir);
    // String order of `file:line:column`: `'0' < ':'`, so "100:1" < "10:1" < "50:1" < "99:1".
    let expected_order = vec![
        "src/orders.ts:100:1",
        "src/orders.ts:10:1",
        "src/orders.ts:50:1",
        "src/orders.ts:99:1",
    ];
    let expected_proc: BTreeMap<&str, (&str, Vec<&str>)> = BTreeMap::from([
        (
            "src/orders.ts:10:1",
            ("Orders.legacyTen", vec!["src/orders.ts:9:1"]),
        ),
        (
            "src/orders.ts:100:1",
            ("Orders.legacyHundred", vec!["src/orders.ts:99:1"]),
        ),
        ("src/orders.ts:99:1", ("Orders.legacyNinetyNine", vec![])),
    ]);

    for promise in [Promise::TerminalIsFinal, Promise::NoStaleTransition] {
        let pr = report.entities[0]
            .promises
            .iter()
            .find(|p| p.promise == promise)
            .expect("promise");
        let expanded: Vec<_> = pr.per_place().collect();
        let order: Vec<String> = expanded
            .iter()
            .map(|f| match f {
                PlaceFinding::Write { at, .. } => at.to_string(),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(order, expected_order, "{promise}: at-text order");

        for f in expanded {
            let PlaceFinding::Write {
                at, transitions, ..
            } = f
            else {
                unreachable!();
            };
            let key = at.to_string();
            if let Some((proc, via)) = expected_proc.get(key.as_str()) {
                assert!(!transitions.is_empty());
                for t in transitions {
                    let trace = t.trace();
                    let last = trace.last().expect("non-empty trace");
                    assert_eq!(&last.at, at, "{promise} {key}");
                    assert_eq!(last.process, *proc, "{promise} {key}");
                    let got_via: Vec<String> = last.via.iter().map(ToString::to_string).collect();
                    assert_eq!(got_via, *via, "{promise} {key}");
                }
            }
        }
    }

    // Text and SARIF both surface every havoc place and its process.
    let text = report::render(&report);
    for (at, (proc, _)) in &expected_proc {
        assert!(text.contains(at), "missing {at} in text:\n{text}");
        assert!(text.contains(proc), "missing {proc} in text:\n{text}");
    }
    let root = Root::new(Path::new("/project"), Path::new("/project"), None);
    let log = sarif::render(&report, &root);
    let results = log["runs"][0]["results"].as_array().expect("results");
    for (at, (proc, _)) in &expected_proc {
        let line: u64 = at.split(':').nth(1).expect("line").parse().expect("u64");
        assert!(
            results.iter().any(|r| {
                r["ruleId"] == "terminal-is-final"
                    && r["locations"][0]["physicalLocation"]["region"]["startLine"] == line
                    && r["message"]["text"]
                        .as_str()
                        .is_some_and(|m| m.contains(proc))
            }),
            "missing SARIF result for {at} ({proc})"
        );
    }
}

/// A statement that is both a write and a havoc at the same `at` keeps an
/// ordinary `Write` finding with its own transitions and the havoc step's, and
/// is absent from the `Havoc` group.
#[test]
fn place_with_own_events_and_havoc_stays_ordinary_and_leaves_group() {
    let ir = order_ir(
        vec![
            process(
                "Orders.create",
                "src/orders.ts",
                1,
                vec![create_order("src/orders.ts", 2)],
            ),
            process(
                "Orders.mixed",
                "src/orders.ts",
                39,
                vec![
                    // Same location `src/orders.ts:40:1` is both a write and a havoc.
                    write_status("src/orders.ts", 40, json!("any"), "SHIPPED"),
                    havoc("src/orders.ts", 40, &[]),
                ],
            ),
            process(
                "Orders.pureHavocA",
                "src/orders.ts",
                50,
                vec![havoc("src/orders.ts", 51, &[])],
            ),
            process(
                "Orders.pureHavocB",
                "src/orders.ts",
                60,
                vec![havoc("src/orders.ts", 61, &[])],
            ),
        ],
        false,
        vec![],
    );
    let report = run(&ir);
    let pr = report.entities[0]
        .promises
        .iter()
        .find(|p| p.promise == Promise::TerminalIsFinal)
        .expect("terminal-is-final");

    let mut mixed_write = None;
    let mut havoc_places = Vec::new();
    let mut havoc_transitions = BTreeSet::new();
    for f in &pr.findings {
        match f {
            Finding::Write {
                at, transitions, ..
            } if at.to_string() == "src/orders.ts:40:1" => {
                assert!(mixed_write.is_none(), "mixed place reported once");
                mixed_write = Some(transitions);
            }
            Finding::Havoc {
                places,
                transitions,
            } => {
                havoc_places.extend(places.iter().map(|p| p.at.to_string()));
                havoc_transitions
                    .extend(transitions.iter().map(|t| (t.from.clone(), t.to.clone())));
            }
            other => panic!("unexpected finding {other:?}"),
        }
    }

    assert_eq!(
        havoc_places,
        vec!["src/orders.ts:51:1", "src/orders.ts:61:1"],
        "mixed place is absent from the havoc group"
    );
    let mixed = mixed_write.expect("mixed place has an ordinary Write finding");
    let mixed_pairs: BTreeSet<(String, String)> = mixed
        .iter()
        .map(|t| (t.from.clone(), t.to.clone()))
        .collect();
    // Every havoc transition is present on the mixed place, with no duplicates,
    // and every trace ends at `src/orders.ts:40:1`.
    assert!(
        havoc_transitions.is_subset(&mixed_pairs),
        "mixed place has all havoc transitions too: {mixed_pairs:?} vs {havoc_transitions:?}"
    );
    assert_eq!(mixed.len(), mixed_pairs.len(), "no duplicate transitions");
    assert!(
        mixed_pairs.contains(&("CANCELLED".into(), "SHIPPED".into())),
        "own write transition present"
    );
    assert!(
        mixed_pairs.contains(&("SHIPPED".into(), "PENDING".into())),
        "havoc-only transition present on the mixed place"
    );
    for t in mixed {
        let last = t.trace.last().expect("non-empty trace");
        assert_eq!(last.at.to_string(), "src/orders.ts:40:1");
    }

    // The per-place view reports the mixed place exactly once.
    let expanded_ats: Vec<String> = pr
        .per_place()
        .map(|f| match f {
            PlaceFinding::Write { at, .. } => at.to_string(),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        expanded_ats,
        vec![
            "src/orders.ts:40:1",
            "src/orders.ts:51:1",
            "src/orders.ts:61:1"
        ]
    );
}

/// A user promise the havoc step breaks holds every havoc place in one
/// `UserFinding::Havoc` group with one shared trace, and `per_place` rebinds
/// the last step to each place.
#[test]
fn user_promise_havoc_group_holds_every_place_with_one_trace() {
    let promise = json!({
        "name": "total-non-negative",
        "entity": "Order",
        "at": "anabasis.promises.ts:1:1",
        "holds": {"cmp": [{"field": "total"}, ">=", 0]},
    });
    let decrement = json!({
        "op": "write",
        "entity": "Order",
        "row": {"id": "id"},
        "where": "any",
        "set": {"total": {"sub": 1}},
        "on_no_match": "noop",
        "at": loc("src/orders.ts", 25),
    });
    let ir = order_ir(
        vec![
            process(
                "Orders.create",
                "src/orders.ts",
                1,
                vec![create_order("src/orders.ts", 2)],
            ),
            process("Orders.refund", "src/orders.ts", 24, vec![decrement]),
            process(
                "Orders.legacyA",
                "src/orders.ts",
                19,
                vec![havoc("src/orders.ts", 20, &["src/orders.ts:19:1"])],
            ),
            process(
                "Orders.legacyB",
                "src/orders.ts",
                29,
                vec![havoc("src/orders.ts", 30, &[])],
            ),
            process(
                "Orders.legacyC",
                "src/orders.ts",
                39,
                vec![havoc("src/orders.ts", 40, &[])],
            ),
        ],
        false,
        vec![promise],
    );
    let report = run(&ir);
    let up = &report.promises[0];
    assert_eq!(up.verdict, Verdict::Violated);
    assert_eq!(up.findings.len(), 2, "one ordinary step + one havoc group");

    match &up.findings[0] {
        UserFinding::Step { at, .. } => assert_eq!(at.to_string(), "src/orders.ts:25:1"),
        other => panic!("expected ordinary step first, got {other:?}"),
    }
    match &up.findings[1] {
        UserFinding::Havoc { places, trace } => {
            let ats: Vec<String> = places.iter().map(|p| p.at.to_string()).collect();
            assert_eq!(
                ats,
                vec![
                    "src/orders.ts:20:1",
                    "src/orders.ts:30:1",
                    "src/orders.ts:40:1"
                ]
            );
            let last = trace.last().expect("non-empty trace");
            assert_eq!(last.at, places[0].at);
            assert_eq!(last.process, "Orders.legacyA");
            assert_eq!(last.via.len(), 1);
        }
        other => panic!("expected havoc group second, got {other:?}"),
    }

    // Per-place view interleaves ordinary and havoc places in at-text order,
    // rebinding the last step to each place.
    let expanded: Vec<_> = up.per_place().collect();
    let ats: Vec<String> = expanded.iter().map(|f| f.at.to_string()).collect();
    assert_eq!(
        ats,
        vec![
            "src/orders.ts:20:1",
            "src/orders.ts:25:1",
            "src/orders.ts:30:1",
            "src/orders.ts:40:1",
        ]
    );
    let expected_proc: BTreeMap<&str, &str> = BTreeMap::from([
        ("src/orders.ts:20:1", "Orders.legacyA"),
        ("src/orders.ts:30:1", "Orders.legacyB"),
        ("src/orders.ts:40:1", "Orders.legacyC"),
    ]);
    for f in expanded {
        let key = f.at.to_string();
        if let Some(proc) = expected_proc.get(key.as_str()) {
            let trace = f.trace();
            let last = trace.last().expect("non-empty trace");
            assert_eq!(&last.at, f.at);
            assert_eq!(last.process, *proc);
        }
    }

    // Untagged JSON shape: step has `at`, group has `places`.
    let json = serde_json::to_value(up).expect("serializes");
    assert!(json["findings"][0].get("at").is_some());
    assert!(json["findings"][0].get("places").is_none());
    assert!(json["findings"][1].get("places").is_some());
    assert!(json["findings"][1].get("at").is_none());
}

/// A model the budget stops (`over_budget_*`) has no findings at all, groups
/// included; and a violated verdict with only a havoc group still has
/// `findings` non-empty so `Report::failed` treats it as a real failure.
#[test]
fn over_budget_clears_havoc_groups_and_group_alone_fails_report() {
    let promise = json!({
        "name": "total-non-negative",
        "entity": "Order",
        "at": "anabasis.promises.ts:1:1",
        "holds": {"cmp": [{"field": "total"}, ">=", 0]},
    });
    let ir = order_ir(
        vec![
            process(
                "Orders.create",
                "src/orders.ts",
                1,
                vec![create_order("src/orders.ts", 2)],
            ),
            process(
                "Orders.pay",
                "src/orders.ts",
                10,
                vec![write_status(
                    "src/orders.ts",
                    11,
                    json!({"in": ["PENDING"]}),
                    "PAID",
                )],
            ),
            process(
                "Orders.legacyA",
                "src/legacy-a.ts",
                10,
                vec![havoc("src/legacy-a.ts", 11, &[])],
            ),
            process(
                "Orders.legacyB",
                "src/legacy-b.ts",
                20,
                vec![havoc("src/legacy-b.ts", 21, &[])],
            ),
        ],
        false,
        vec![promise],
    );
    let report = run(&ir);

    // Violated solely by a havoc group: `findings` is non-empty and `failed()` is true.
    let term = report.entities[0]
        .promises
        .iter()
        .find(|p| p.promise == Promise::TerminalIsFinal)
        .expect("terminal-is-final");
    assert_eq!(term.verdict, Verdict::Violated);
    assert_eq!(term.findings.len(), 1);
    assert!(matches!(term.findings[0], Finding::Havoc { .. }));

    let up = &report.promises[0];
    assert_eq!(up.verdict, Verdict::Violated);
    assert_eq!(up.findings.len(), 1);
    assert!(matches!(up.findings[0], UserFinding::Havoc { .. }));
    assert!(report.failed());

    // A tight state budget clears every finding (groups included).
    let tight = Budget {
        states: 1,
        ..Budget::HOUR
    };
    let stopped = run_with_budget(&ir, tight);
    assert!(stopped.too_large());
    assert!(!stopped.violated());
    assert!(!stopped.failed());
    assert_eq!(stopped.exit_code(), tight.exit);
    for e in &stopped.entities {
        for p in &e.promises {
            assert_eq!(p.verdict, Verdict::TooLarge);
            assert!(p.findings.is_empty(), "over_budget_entity cleared groups");
        }
    }
    for p in &stopped.promises {
        assert_eq!(p.verdict, Verdict::TooLarge);
        assert!(p.findings.is_empty(), "over_budget_promise cleared groups");
    }
}

/// Baseline through the library: `entries` gives one entry per `(place,
/// transition)` (and per place for a user promise); `apply` with all of them
/// marks every slot `known`; with one removed, exactly that slot is `new`.
#[test]
fn baseline_entries_and_apply_track_every_havoc_place_and_transition() {
    let promise = json!({
        "name": "total-non-negative",
        "entity": "Order",
        "at": "anabasis.promises.ts:1:1",
        "holds": {"cmp": [{"field": "total"}, ">=", 0]},
    });
    let ir = order_ir(
        vec![
            process(
                "Orders.create",
                "src/orders.ts",
                1,
                vec![create_order("src/orders.ts", 2)],
            ),
            process(
                "Orders.legacyA",
                "src/a.ts",
                10,
                vec![havoc("src/a.ts", 11, &[])],
            ),
            process(
                "Orders.legacyB",
                "src/b.ts",
                20,
                vec![havoc("src/b.ts", 21, &[])],
            ),
        ],
        false,
        vec![promise],
    );
    let base_report = run(&ir);
    let entries = baseline::entries(&base_report, &[]);

    // Count expected entries from the groups directly: one per (place, transition)
    // for built-in promises, one per place for user promises, plus unguarded.
    let mut expected_count = 0usize;
    for e in &base_report.entities {
        for p in &e.promises {
            for f in &p.findings {
                match f {
                    Finding::Havoc {
                        places,
                        transitions,
                    } => expected_count += places.len() * transitions.len(),
                    Finding::Write { transitions, .. } => expected_count += transitions.len(),
                    Finding::Unguarded { .. } | Finding::State { .. } => expected_count += 1,
                }
            }
        }
    }
    for p in &base_report.promises {
        for f in &p.findings {
            match f {
                UserFinding::Havoc { places, .. } => expected_count += places.len(),
                UserFinding::Step { .. } => expected_count += 1,
            }
        }
    }
    assert_eq!(entries.len(), expected_count);
    assert!(
        entries
            .iter()
            .any(|e| e.file.as_deref() == Some("src/a.ts") && e.promise == "terminal-is-final"),
        "{entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.file.as_deref() == Some("src/b.ts") && e.promise == "terminal-is-final"),
        "{entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.file.as_deref() == Some("src/b.ts")
                && e.promise == "promise/total-non-negative"),
        "{entries:?}"
    );

    // Apply all entries: every slot is Known and the report passes.
    let mut all_known = base_report.clone();
    baseline::apply(&mut all_known, &entries);
    assert!(!all_known.failed());
    let summary = all_known.baseline.as_ref().expect("baseline summary");
    assert_eq!(summary.known, entries.len());
    assert_eq!(summary.new, 0);
    assert!(summary.stale.is_empty());
    for e in &all_known.entities {
        for p in &e.promises {
            for f in &p.findings {
                if let Finding::Havoc {
                    places,
                    transitions,
                } = f
                {
                    for place in places {
                        assert_eq!(place.baseline.len(), transitions.len());
                        assert!(place.baseline.iter().all(|m| *m == Some(Mark::Known)));
                    }
                }
            }
        }
    }
    for p in &all_known.promises {
        for f in &p.findings {
            if let UserFinding::Havoc { places, .. } = f {
                assert!(places.iter().all(|pl| pl.baseline == Some(Mark::Known)));
            }
        }
    }

    // Remove one built-in (place, transition) entry and one user-promise place entry:
    // exactly those two slots become New, every other slot stays Known.
    let mut partial = entries.clone();
    let dropped_builtin = partial
        .iter()
        .position(|e| {
            e.promise == "terminal-is-final"
                && e.file.as_deref() == Some("src/b.ts")
                && e.transition.as_deref() == Some("CANCELLED -> PAID")
        })
        .expect("b.ts CANCELLED -> PAID entry");
    partial.remove(dropped_builtin);
    let dropped_user = partial
        .iter()
        .position(|e| {
            e.promise == "promise/total-non-negative" && e.file.as_deref() == Some("src/b.ts")
        })
        .expect("b.ts user promise entry");
    partial.remove(dropped_user);

    let mut one_missing = base_report.clone();
    baseline::apply(&mut one_missing, &partial);
    assert!(one_missing.failed());
    let summary = one_missing.baseline.as_ref().expect("baseline summary");
    assert_eq!(summary.known, entries.len() - 2);
    assert_eq!(summary.new, 2);

    let term = one_missing.entities[0]
        .promises
        .iter()
        .find(|p| p.promise == Promise::TerminalIsFinal)
        .expect("terminal-is-final");
    let Finding::Havoc {
        places,
        transitions,
    } = &term.findings[0]
    else {
        panic!("expected Havoc finding");
    };
    let mut new_slots = Vec::new();
    for place in places {
        for (t, m) in transitions.iter().zip(&place.baseline) {
            if *m == Some(Mark::New) {
                new_slots.push((place.at.file.clone(), format!("{} -> {}", t.from, t.to)));
            } else {
                assert_eq!(*m, Some(Mark::Known));
            }
        }
    }
    assert_eq!(
        new_slots,
        vec![("src/b.ts".to_owned(), "CANCELLED -> PAID".to_owned())]
    );

    let UserFinding::Havoc { places, .. } = &one_missing.promises[0].findings[0] else {
        panic!("expected user Havoc finding");
    };
    let user_marks: Vec<(&str, Option<Mark>)> = places
        .iter()
        .map(|p| (p.at.file.as_str(), p.baseline))
        .collect();
    assert_eq!(
        user_marks,
        vec![
            ("src/a.ts", Some(Mark::Known)),
            ("src/b.ts", Some(Mark::New)),
        ]
    );
}
