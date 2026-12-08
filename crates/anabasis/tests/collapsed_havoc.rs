//! Regression tests for collapsed havoc-only processes expanded in Rust (#110).
//!
//! When havoc subsumption does not apply (for example, because another process
//! runs a havoc inside a transaction, or in a loop), havoc-only processes of
//! the same shape still collapse into one process in the model, and their
//! events carry a compact token (`*<pid>.<stmt>`) in TLA+ that Rust expands
//! back to every place when reading checker output.
//!
//! These tests exercise that exact non-subsumed collapse path on both
//! `everystate` and TLC:
//! - the generated `.tla` module omits `Places` / `Expand` and stays constant
//!   size as the number of collapsed havoc-only processes K grows;
//! - every place across all K processes and statements is reported with exact
//!   parity across `everystate` and TLC, and across JSON (v10), text, SARIF,
//!   and baseline;
//! - a shared helper place reached from multiple collapsed statements and a
//!   non-collapsed process keeps a single finding with the first trace found.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anabasis::baseline;
use anabasis::check::report::{self, PlaceFinding, UserFinding};
use anabasis::check::sarif::{self, Root};
use anabasis::check::{self, Budget, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::Ir;
use serde_json::{Value, json};

fn at(file: &str, line: u32) -> String {
    format!("{file}:{line}:1")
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

fn process(id: &str, file: &str, line: u32, body: Vec<Value>) -> Value {
    json!({
        "id": id,
        "trigger": {"kind": "http", "route": format!("POST /{id}")},
        "at": at(file, line),
        "body": body,
    })
}

fn havoc(entity: &str, file: &str, line: u32, via: &[&str]) -> Value {
    let mut op = json!({
        "op": "havoc",
        "entity": entity,
        "at": at(file, line),
    });
    if !via.is_empty() {
        op["via"] = json!(via);
    }
    op
}

fn opaque_havoc_steps(entity: &str, file: &str, base_line: u32, steps: u32) -> Vec<Value> {
    (0..steps)
        .flat_map(|j| {
            let l = base_line + 3 * j;
            [
                json!({
                    "op": "if",
                    "cond": "opaque",
                    "at": at(file, l),
                    "then": [havoc(entity, file, l + 1, &[])],
                    "otherwise": [],
                }),
                json!({
                    "op": "if",
                    "cond": "opaque",
                    "at": at(file, l + 2),
                    "then": [{"op": "throw", "at": at(file, l + 2)}],
                    "otherwise": [],
                }),
            ]
        })
        .collect()
}

/// An entity `Order` with an in-transaction havoc (`Order.repairInTx`) so havoc
/// subsumption is disabled and `k` havoc-only processes (`Batch.run0..`) use
/// `Collapse` (`Model::collapsed` + `Stmt::places`).
fn non_subsumed_collapsed_ir(k: u32, steps: u32, with_promise: bool) -> Ir {
    let mut processes = vec![
        process(
            "Order.create",
            "src/order.ts",
            1,
            vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "set": {"amount": 0},
                "at": at("src/order.ts", 2),
            })],
        ),
        // In-transaction havoc prevents havoc subsumption so the collapsed
        // havoc-only processes run via compact place tokens in TLA+.
        process(
            "Order.repairInTx",
            "src/order.ts",
            10,
            vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 11),
                "body": [havoc("Order", "src/order.ts", 12, &[])],
            })],
        ),
    ];
    for i in 0..k {
        let base = 100 + 20 * i;
        processes.push(process(
            &format!("Batch.run{i}"),
            "src/batch.ts",
            base,
            opaque_havoc_steps("Order", "src/batch.ts", base + 1, steps),
        ));
    }
    let promises = if with_promise {
        vec![json!({
            "name": "amount-non-negative",
            "entity": "Order",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "amount"}, ">=", 0]},
        })]
    } else {
        vec![]
    };
    serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [{"name": "amount", "at": "prisma/schema.prisma:4:3"}],
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": promises,
        "uncovered": [],
    }))
    .unwrap()
}

fn run_check(ir: &Ir, checker: Checker, out: Option<std::path::PathBuf>) -> Report {
    check::check(
        ir,
        &Options {
            checker,
            instances: 1,
            values: (-1, 1),
            rows: check::DEFAULT_ROWS,
            symmetry: check::DEFAULT_SYMMETRY,
            budget: Budget::HOUR,
            scope: check::Scope::default(),
            entity_scopes: Default::default(),
            out,
        },
    )
    .unwrap_or_else(|e| panic!("{e:?}"))
}

/// Canonical view of a report's verdicts, findings, and traces (timing-free)
/// for comparing `everystate` against TLC.
fn normalize_report(report: &Report) -> Value {
    let mut v = serde_json::to_value(report).expect("report serializes");
    v["checker"] = json!("<checker>");
    if let Some(entities) = v["entities"].as_array_mut() {
        for e in entities {
            e["seconds"] = json!(0.0);
        }
    }
    if let Some(promises) = v["promises"].as_array_mut() {
        for p in promises {
            p["seconds"] = json!(0.0);
        }
    }
    v
}

#[test]
fn collapsed_havoc_tla_has_no_expand_and_stays_constant_size() {
    let inspect = |k: u32| {
        let ir = non_subsumed_collapsed_ir(k, 2, true);
        let dir =
            std::env::temp_dir().join(format!("anabasis-collapsed-tla-{}-{k}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let report = run_check(&ir, Checker::everystate(), Some(dir.clone()));
        let status_tla =
            std::fs::read_to_string(dir.join("Anabasis_Order.tla")).expect("status module");
        let prom_tla =
            std::fs::read_to_string(dir.join("Anabasis_Order_P_amount_non_negative.tla"))
                .expect("promise module");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !status_tla.contains("Places(") && !status_tla.contains("Expand("),
            "status TLA+ must not emit Places/Expand"
        );
        assert!(
            !prom_tla.contains("Places(") && !prom_tla.contains("Expand("),
            "promise TLA+ must not emit Places/Expand"
        );
        // Confirm the model actually used collapse (not havoc subsumption).
        assert!(
            report.entities[0]
                .notes
                .iter()
                .any(|n| n.contains("as another of the same shape")),
            "expected collapsed note: {:?}",
            report.entities[0].notes
        );
        assert!(
            !report.entities[0]
                .notes
                .iter()
                .any(|n| n.contains("run as one step of the model")),
            "expected non-subsumed model: {:?}",
            report.entities[0].notes
        );
        (
            report.entities[0].states,
            report.promises[0].states,
            status_tla,
            prom_tla,
        )
    };

    let (st2, pst2, tla2, ptla2) = inspect(2);
    let (st12, pst12, tla12, ptla12) = inspect(12);
    assert_eq!(st2, st12, "status model states must not grow with K");
    assert_eq!(pst2, pst12, "promise model states must not grow with K");
    assert_eq!(
        tla2, tla12,
        "status TLA+ module must be byte-identical for K=2 and K=12"
    );
    assert_eq!(
        ptla2, ptla12,
        "promise TLA+ module must be byte-identical for K=2 and K=12"
    );
}

#[test]
fn collapsed_havoc_multi_place_expansion_matches_across_checkers_and_formats() {
    let k = 4;
    let steps = 2;
    let ir = non_subsumed_collapsed_ir(k, steps, true);
    let expected_batch_lines: BTreeSet<u32> = (0..k)
        .flat_map(|i| {
            let base = 100 + 20 * i;
            [base + 2, base + 5]
        })
        .collect();
    let mut expected_all_lines = expected_batch_lines.clone();
    expected_all_lines.insert(12); // Order.repairInTx

    let mut reports = Vec::new();
    for checker in checkers() {
        let name = checker.name();
        let report = run_check(&ir, checker, None);
        assert_eq!(report.check, report::VERSION);
        assert_eq!(
            report.verdict(Promise::TerminalIsFinal),
            Verdict::Violated,
            "{name}"
        );
        assert_eq!(
            report.verdict(Promise::NoStaleTransition),
            Verdict::Violated,
            "{name}"
        );
        assert_eq!(report.promises[0].verdict, Verdict::Violated, "{name}");

        // Every collapsed batch place must appear with a trace ending in its own process and line.
        for promise in [Promise::TerminalIsFinal, Promise::NoStaleTransition] {
            let pr = report.entities[0]
                .promises
                .iter()
                .find(|p| p.promise == promise)
                .unwrap();
            let mut seen_lines = BTreeSet::new();
            for finding in pr.per_place() {
                if let PlaceFinding::Write {
                    at, transitions, ..
                } = finding
                {
                    assert!(!transitions.is_empty(), "{name} {promise} {at}");
                    seen_lines.insert(at.line);
                    for t in transitions {
                        let last = t.trace().last().expect("non-empty trace").clone();
                        assert_eq!(last.at, *at, "{name} {promise}");
                        if at.file == "src/batch.ts" {
                            let idx = (at.line - 100) / 20;
                            assert_eq!(
                                last.process,
                                format!("Batch.run{idx}"),
                                "{name} {promise} {at}"
                            );
                        }
                    }
                }
            }
            assert_eq!(
                seen_lines, expected_all_lines,
                "{name} {promise}: every collapsed place must be reported"
            );
        }

        // User promise: every collapsed place reported with its own process and line.
        let mut user_lines = BTreeSet::new();
        for f in &report.promises[0].findings {
            match f {
                UserFinding::Step { at, trace, .. } => {
                    let last = trace.last().expect("non-empty trace");
                    assert_eq!(last.at, *at, "{name} user promise");
                    if at.file == "src/batch.ts" {
                        let idx = (at.line - 100) / 20;
                        assert_eq!(last.process, format!("Batch.run{idx}"), "{name} user");
                    }
                    user_lines.insert(at.line);
                }
                UserFinding::Havoc { .. } => panic!("{name}: non-subsumed model should use Step"),
            }
        }
        assert_eq!(user_lines, expected_all_lines, "{name} user promise places");

        // Text, SARIF, and baseline all contain every collapsed place.
        let text = report::render(&report);
        for &line in &expected_batch_lines {
            assert!(
                text.contains(&format!("src/batch.ts:{line}:1")),
                "{name}: text missing src/batch.ts:{line}:1"
            );
        }
        let sarif_doc = sarif::render(
            &report,
            &Root::new(Path::new("/proj"), Path::new("/proj"), None),
        );
        let sarif_results = sarif_doc["runs"][0]["results"].as_array().unwrap();
        let sarif_batch_lines: BTreeSet<u32> = sarif_results
            .iter()
            .filter_map(|r| {
                let loc = &r["locations"][0]["physicalLocation"];
                let uri = loc["artifactLocation"]["uri"].as_str()?;
                (uri == "src/batch.ts").then(|| loc["region"]["startLine"].as_u64().unwrap() as u32)
            })
            .collect();
        assert_eq!(
            sarif_batch_lines, expected_batch_lines,
            "{name}: SARIF missing collapsed places"
        );
        let entries = baseline::entries(&report, &[]);
        assert!(
            entries
                .iter()
                .any(|e| e.file.as_deref() == Some("src/batch.ts")),
            "{name}: baseline missing collapsed places"
        );

        reports.push((name, report));
    }

    // everystate and TLC must agree on exact verdicts, state counts, findings, and traces.
    if reports.len() == 2 {
        assert_eq!(
            normalize_report(&reports[0].1),
            normalize_report(&reports[1].1),
            "everystate and TLC reports must match verbatim (timings aside)"
        );
    }
}

/// When a shared helper location is reached from multiple collapsed statements
/// AND from a non-collapsed process, it must appear once per `(promise,
/// transition)` with the first trace found, and agree across `everystate` and
/// TLC.
#[test]
fn shared_helper_place_across_collapsed_and_direct_keeps_first_trace_per_place() {
    let direct = || {
        // Non-collapsed (in-tx havoc) that ALSO calls the shared helper at src/helper.ts:50:1.
        process(
            "Order.direct",
            "src/order.ts",
            10,
            vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 11),
                "body": [
                    havoc("Order", "src/helper.ts", 50, &["src/order.ts:12:1"]),
                ],
            })],
        )
    };
    let batch_a = || {
        // Two collapsed havoc-only processes that both call the shared helper
        // twice (two tokens) plus one unique havoc each.
        process(
            "Batch.a",
            "src/batch.ts",
            100,
            vec![
                havoc("Order", "src/helper.ts", 50, &["src/batch.ts:101:1"]),
                havoc("Order", "src/helper.ts", 50, &["src/batch.ts:102:1"]),
                havoc("Order", "src/batch.ts", 103, &[]),
            ],
        )
    };
    let batch_b = || {
        process(
            "Batch.b",
            "src/batch.ts",
            200,
            vec![
                havoc("Order", "src/helper.ts", 50, &["src/batch.ts:201:1"]),
                havoc("Order", "src/helper.ts", 50, &["src/batch.ts:202:1"]),
                havoc("Order", "src/batch.ts", 203, &[]),
            ],
        )
    };

    for (label, processes) in [
        (
            "direct-first",
            vec![
                process(
                    "Order.create",
                    "src/order.ts",
                    1,
                    vec![json!({
                        "op": "create",
                        "entity": "Order",
                        "status": {"default": true},
                        "at": at("src/order.ts", 2),
                    })],
                ),
                direct(),
                batch_a(),
                batch_b(),
            ],
        ),
        (
            "collapsed-first",
            vec![
                process(
                    "Order.create",
                    "src/order.ts",
                    1,
                    vec![json!({
                        "op": "create",
                        "entity": "Order",
                        "status": {"default": true},
                        "at": at("src/order.ts", 2),
                    })],
                ),
                batch_a(),
                batch_b(),
                direct(),
            ],
        ),
    ] {
        let ir: Ir = serde_json::from_value(json!({
            "ir": 17,
            "entities": [{
                "name": "Order",
                "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
                "default": "OPEN",
                "terminal": ["DONE"],
                "generated": ["id"],
                "states": [
                    {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                    {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
                ],
            }],
            "processes": processes,
            "transition_tables": [],
            "promises": [],
            "uncovered": [],
        }))
        .unwrap();

        let mut normalized = Vec::new();
        for checker in checkers() {
            let name = checker.name();
            let report = run_check(&ir, checker, None);
            assert!(
                report.entities[0]
                    .notes
                    .iter()
                    .any(|n| n.contains("as another of the same shape")),
                "{label} {name}: expected Batch.b collapsed into Batch.a: {:?}",
                report.entities[0].notes
            );

            for promise in [Promise::TerminalIsFinal, Promise::NoStaleTransition] {
                let pr = report.entities[0]
                    .promises
                    .iter()
                    .find(|p| p.promise == promise)
                    .unwrap();
                let mut counts: BTreeMap<String, usize> = BTreeMap::new();
                for finding in pr.per_place() {
                    if let PlaceFinding::Write {
                        at, transitions, ..
                    } = finding
                    {
                        *counts.entry(at.to_string()).or_default() += 1;
                        // Every transition at a given place is unique.
                        let pairs: BTreeSet<(&str, &str)> =
                            transitions.iter().map(|t| (t.from, t.to)).collect();
                        assert_eq!(
                            pairs.len(),
                            transitions.len(),
                            "{label} {name} {promise} {at}: duplicate transitions"
                        );
                        if at.file == "src/helper.ts" {
                            for t in transitions {
                                let last = t.trace().last().expect("non-empty trace").clone();
                                assert_eq!(last.at, *at, "{label} {name} {promise}");
                                assert!(
                                    last.process == "Order.direct" || last.process == "Batch.a",
                                    "{label} {name} {promise}: unexpected winner {}",
                                    last.process
                                );
                            }
                        }
                    }
                }
                assert_eq!(
                    counts,
                    BTreeMap::from([
                        ("src/batch.ts:103:1".into(), 1),
                        ("src/batch.ts:203:1".into(), 1),
                        ("src/helper.ts:50:1".into(), 1),
                    ]),
                    "{label} {name} {promise}: shared helper must appear once alongside both unique places"
                );
            }
            normalized.push(normalize_report(&report));
        }

        if normalized.len() == 2 {
            assert_eq!(
                normalized[0], normalized[1],
                "{label}: everystate and TLC must pick the exact same first trace for the shared helper"
            );
        }
    }
}
