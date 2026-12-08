//! Soundness, reduction, and TLC-parity tests for #93 state-space reductions:
//! - R1: Canonical havoc-only process collapsing & intra-process deduplication.
//! - R2: User-promise `single_active_run` under subsumed havoc (with dynamic
//!   disable on refinement widening and guards for `set_later` / rewritten ops).
//! - R3: Dominated lock-free `idle` read bypass & pure read-only process
//!   elimination.
//! - R4: Row-locked transaction prefix merging (`LockRow` + locked reads +
//!   continuation).

use std::collections::BTreeSet;
use std::path::PathBuf;

use anabasis::check::report::{PlaceFinding, UserFinding};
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

fn run_check(ir: &Ir, checker: Checker, out: Option<PathBuf>) -> Report {
    check::check(
        ir,
        &Options {
            checker,
            instances: check::DEFAULT_INSTANCES,
            values: (-2, 2),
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

fn temp_keep(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("anabasis-ssr-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn process(id: &str, file: &str, line: u32, body: Vec<Value>) -> Value {
    json!({
        "id": id,
        "trigger": {"kind": "http", "route": format!("POST /{id}")},
        "at": at(file, line),
        "body": body,
    })
}

fn guarded_havoc_steps(entity: &str, file: &str, base: u32, count: u32) -> Vec<Value> {
    (0..count)
        .flat_map(|j| {
            let l = base + 3 * j;
            [
                json!({
                    "op": "if",
                    "cond": "opaque",
                    "at": at(file, l),
                    "then": [{"op": "havoc", "entity": entity, "at": at(file, l + 1)}],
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

fn user_finding_lines(rep: &Report, name: &str) -> (Verdict, BTreeSet<u32>) {
    let p = rep
        .promises
        .iter()
        .find(|p| p.promise == name)
        .unwrap_or_else(|| panic!("missing user promise {name}"));
    let mut lines = BTreeSet::new();
    for f in &p.findings {
        match f {
            UserFinding::Step { at, .. } => {
                lines.insert(at.line);
            }
            UserFinding::Havoc { places, .. } => {
                for pl in places {
                    lines.insert(pl.at.line);
                }
            }
        }
    }
    (p.verdict, lines)
}

fn builtin_finding_places(rep: &Report, promise: Promise) -> (Verdict, BTreeSet<(String, u32)>) {
    let p = rep.entities[0]
        .promises
        .iter()
        .find(|p| p.promise == promise)
        .unwrap_or_else(|| panic!("missing built-in promise {promise:?}"));
    let mut places = BTreeSet::new();
    for f in p.per_place() {
        match f {
            PlaceFinding::Write { at, .. } | PlaceFinding::Unguarded { at, .. } => {
                places.insert((at.file.clone(), at.line));
            }
            PlaceFinding::State { .. } => {}
        }
    }
    (p.verdict, places)
}

fn builtin_finding_lines(rep: &Report, promise: Promise) -> (Verdict, BTreeSet<u32>) {
    let (v, places) = builtin_finding_places(rep, promise);
    (v, places.into_iter().map(|(_, l)| l).collect())
}

// ---------------------------------------------------------------------------
// R1: Canonical havoc-only process collapsing & intra-process deduplication
// ---------------------------------------------------------------------------

#[test]
fn r1_canonical_havoc_only_collapses_heterogeneous_counts_and_keeps_all_places() {
    let ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "DRAFT",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "DRAFT", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [],
        }],
        "processes": [
            process("Order.create", "src/order.ts", 1, vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "at": at("src/order.ts", 2),
            })]),
            // In-tx havoc disables havoc subsumption so R1's Collapse path runs.
            process("Order.repairInTx", "src/order.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 11),
                "body": [{"op": "havoc", "entity": "Order", "at": at("src/order.ts", 12)}],
            })]),
            // Heterogeneous havoc-only processes (1, 3, and 5 havoc statements).
            process("Batch.one", "src/batch1.ts", 1, guarded_havoc_steps("Order", "src/batch1.ts", 10, 1)),
            process("Batch.three", "src/batch3.ts", 1, guarded_havoc_steps("Order", "src/batch3.ts", 10, 3)),
            process("Batch.five", "src/batch5.ts", 1, guarded_havoc_steps("Order", "src/batch5.ts", 10, 5)),
        ],
        "transition_tables": [],
        "promises": [],
        "uncovered": [],
    }))
    .expect("valid IR");

    let dir = temp_keep("r1-canon");
    let first = run_check(&ir, Checker::everystate(), Some(dir.clone()));
    let tla = std::fs::read_to_string(dir.join("Anabasis_Order.tla")).expect("tla");
    let _ = std::fs::remove_dir_all(&dir);

    // All three havoc-only processes (1 + 3 + 5 = 9 havoc statements) collapse
    // into a single canonical stateless havoc action `P3_A1`.
    assert!(
        tla.contains("P3_A1 =="),
        "expected canonical havoc action P3_A1:\n{tla}"
    );
    assert!(
        !tla.contains("P3_A2 =="),
        "intra-process havoc duplicates must collapse into one action:\n{tla}"
    );
    assert!(
        !tla.contains("P4_A1") && !tla.contains("P5_A1"),
        "heterogeneous havoc-only processes must collapse into P3:\n{tla}"
    );

    let expected_places: BTreeSet<(String, u32)> = [
        ("src/order.ts", 12),
        ("src/batch1.ts", 11),
        ("src/batch3.ts", 11),
        ("src/batch3.ts", 14),
        ("src/batch3.ts", 17),
        ("src/batch5.ts", 11),
        ("src/batch5.ts", 14),
        ("src/batch5.ts", 17),
        ("src/batch5.ts", 20),
        ("src/batch5.ts", 23),
    ]
    .into_iter()
    .map(|(f, l)| (f.to_owned(), l))
    .collect();

    for checker in checkers() {
        let rep = run_check(&ir, checker, None);
        assert_eq!(rep.entities[0].states, first.entities[0].states);
        let (verdict, got) = builtin_finding_places(&rep, Promise::TerminalIsFinal);
        assert_eq!(verdict, Verdict::Violated);
        assert_eq!(
            got, expected_places,
            "every collapsed havoc place must be preserved"
        );
    }
}

#[test]
fn r1_soundness_guard_keeps_in_tx_and_mixed_havoc_processes_separate() {
    let ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "DRAFT",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "DRAFT", "at": "prisma/schema.prisma:2:3"},
                {"name": "ACTIVE", "at": "prisma/schema.prisma:3:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:4:3"},
            ],
            "fields": [],
        }],
        "processes": [
            process("Order.create", "src/order.ts", 1, vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "at": at("src/order.ts", 2),
            })]),
            // In-tx havoc must NOT be classified as havoc-only.
            process("Order.inTxHavoc", "src/order.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 11),
                "body": [{"op": "havoc", "entity": "Order", "at": at("src/order.ts", 12)}],
            })]),
            // Mixed process: reads then writes + conditionally havocs -> NOT havoc-only.
            process("Order.mixed", "src/order.ts", 20, vec![
                json!({
                    "op": "write",
                    "entity": "Order",
                    "row": {"id": "id"},
                    "where": {"in": ["DRAFT"]},
                    "to": "ACTIVE",
                    "on_no_match": "noop",
                    "at": at("src/order.ts", 21),
                }),
                json!({
                    "op": "havoc",
                    "entity": "Order",
                    "at": at("src/order.ts", 22),
                }),
            ]),
            process("Batch.plain", "src/batch.ts", 1, guarded_havoc_steps("Order", "src/batch.ts", 10, 2)),
        ],
        "transition_tables": [],
        "promises": [],
        "uncovered": [],
    }))
    .expect("valid IR");

    let mut prev: Option<(u64, Verdict, BTreeSet<u32>)> = None;
    for checker in checkers() {
        let rep = run_check(&ir, checker, None);
        let (v, lines) = builtin_finding_lines(&rep, Promise::TerminalIsFinal);
        assert_eq!(v, Verdict::Violated);
        assert!(lines.contains(&12));
        assert!(lines.contains(&22));
        assert!(lines.contains(&11));
        assert!(lines.contains(&14));
        let cur = (rep.entities[0].states, v, lines);
        if let Some(p) = &prev {
            assert_eq!(*p, cur, "everystate/TLC parity");
        }
        prev = Some(cur);
    }
}

// ---------------------------------------------------------------------------
// R2: User-promise `single_active_run` under subsumed havoc
// ---------------------------------------------------------------------------

#[test]
fn r2_user_promise_single_active_run_scales_linearly_and_catches_all_violations() {
    let build = |workers: u32| -> Ir {
        let mut procs = vec![process(
            "Ledger.havoc",
            "src/ledger.ts",
            1,
            vec![json!({"op": "havoc", "entity": "Ledger", "at": at("src/ledger.ts", 2)})],
        )];
        for i in 0..workers {
            let base = 20 + i * 10;
            // Read amount, check amount == 0 in JS, then write DONE without
            // checking amount in SQL `where`: races with concurrent havoc.
            procs.push(process(
                &format!("Ledger.finish{i}"),
                "src/ledger.ts",
                base,
                vec![
                    json!({
                        "op": "read",
                        "entity": "Ledger",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/ledger.ts", base + 1),
                    }),
                    json!({
                        "op": "if",
                        "cond": {"cmp": ["r.amount", "!=", 0]},
                        "at": at("src/ledger.ts", base + 2),
                        "then": [{"op": "throw", "at": at("src/ledger.ts", base + 2)}],
                    }),
                    json!({
                        "op": "write",
                        "entity": "Ledger",
                        "row": {"id": "id"},
                        "where": {"in": ["OPEN"]},
                        "to": "DONE",
                        "on_no_match": "noop",
                        "at": at("src/ledger.ts", base + 3),
                    }),
                ],
            ));
        }
        serde_json::from_value(json!({
            "ir": 17,
            "entities": [{
                "name": "Ledger",
                "status": {"field": "status", "enum": "LedgerStatus", "at": "prisma/schema.prisma:1:3"},
                "default": "OPEN",
                "terminal": ["DONE"],
                "generated": ["id"],
                "states": [
                    {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                    {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
                ],
                "fields": [{"name": "amount", "at": "prisma/schema.prisma:4:3"}],
            }],
            "processes": procs,
            "transition_tables": [],
            "promises": [{
                "name": "done-is-empty",
                "entity": "Ledger",
                "at": "anabasis.promises.ts:1:1",
                "holds": {"or": [
                    {"cmp": [{"field": "status"}, "!=", "DONE"]},
                    {"cmp": [{"field": "amount"}, "=", 0]},
                ]},
            }],
            "uncovered": [],
        }))
        .expect("valid IR")
    };

    let dir2 = temp_keep("r2-n2");
    let r2 = run_check(&build(2), Checker::everystate(), Some(dir2.clone()));
    let tla2 = std::fs::read_to_string(dir2.join("Anabasis_Ledger_P_done_is_empty.tla"))
        .expect("user promise tla");
    let _ = std::fs::remove_dir_all(&dir2);

    let dir5 = temp_keep("r2-n5");
    let r5 = run_check(&build(5), Checker::everystate(), Some(dir5.clone()));
    let tla5 = std::fs::read_to_string(dir5.join("Anabasis_Ledger_P_done_is_empty.tla"))
        .expect("user promise tla");
    let _ = std::fs::remove_dir_all(&dir5);

    assert!(
        tla2.contains("active = 0") && tla5.contains("active = 0"),
        "expected user-promise single_active_run:\n{tla2}"
    );
    assert!(
        !tla5.contains("SYMMETRY Sym"),
        "single_active_run must omit SYMMETRY Sym"
    );
    let s2 = r2.promises[0].states;
    let s5 = r5.promises[0].states;
    assert!(
        s5 < s2 * 3,
        "states must grow linearly under R2: 2 procs -> {s2}, 5 procs -> {s5}"
    );

    for checker in checkers() {
        let rep = run_check(&build(5), checker, None);
        assert_eq!(rep.promises[0].states, s5);
        let (verdict, lines) = user_finding_lines(&rep, "done-is-empty");
        assert_eq!(verdict, Verdict::Violated);
        for i in 0..5u32 {
            let line = 20 + i * 10 + 3;
            assert!(
                lines.contains(&line),
                "missing violating write at worker {i} line {line}: {lines:?}"
            );
        }
    }
}

#[test]
fn r2_soundness_guards_disable_single_active_run_for_rewritten_and_refinement() {
    // Guard A: Rewritten related-row promise (`sum(items.amount) <= 2`) must
    // NOT enable `single_active_run`: rewritten writes do not guard `rowLock`
    // and can interleave with a concurrent row-locked transaction.
    let rewritten_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [
            {
                "name": "Refund",
                "status": {"field": "status", "enum": "RefundStatus", "at": "prisma/schema.prisma:1:3"},
                "default": "OPEN",
                "terminal": ["DONE"],
                "generated": ["id"],
                "states": [
                    {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                    {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
                ],
                "fields": [{"name": "limit", "at": "prisma/schema.prisma:4:3"}],
            },
            {
                "name": "Credit",
                "status": null,
                "default": null,
                "terminal": [],
                "generated": ["id"],
                "states": [],
                "fields": [{"name": "amount", "at": "prisma/schema.prisma:10:3"}],
                "relations": [{"field": "refundId", "entity": "Refund", "references": "id", "at": "prisma/schema.prisma:11:3"}],
            },
        ],
        "processes": [
            process("Refund.havoc", "src/refund.ts", 1, vec![json!({
                "op": "havoc",
                "entity": "Refund",
                "at": at("src/refund.ts", 2),
            })]),
            process("Refund.addCredit", "src/refund.ts", 10, vec![
                json!({
                    "op": "read",
                    "entity": "Refund",
                    "row": {"id": "id"},
                    "where": "any",
                    "bind": "r",
                    "on_no_match": "noop",
                    "at": at("src/refund.ts", 11),
                }),
                json!({
                    "op": "create",
                    "entity": "Credit",
                    "status": {"default": true},
                    "set": {"amount": 2, "refundId": "id"},
                    "at": at("src/refund.ts", 12),
                }),
            ]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "credits-within-limit",
            "entity": "Refund",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [
                {"sum": {"entity": "Credit", "field": "refundId", "of": "amount"}},
                "<=",
                {"field": "limit"},
            ]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");

    let dir = temp_keep("r2-rewritten");
    let first = run_check(&rewritten_ir, Checker::everystate(), Some(dir.clone()));
    let tla = std::fs::read_to_string(dir.join("Anabasis_Refund_P_credits_within_limit.tla"))
        .expect("tla");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !tla.contains("active = 0"),
        "rewritten related-row model must not enable single_active_run:\n{tla}"
    );
    for checker in checkers() {
        let rep = run_check(&rewritten_ir, checker, None);
        assert_eq!(rep.promises[0].states, first.promises[0].states);
        assert_eq!(rep.promises[0].verdict, first.promises[0].verdict);
        assert_eq!(rep.promises[0].verdict, Verdict::Violated);
    }

    // Guard B: refinement (`follow != values`) disables `single_active_run` on
    // widened rounds. Here `balance <= 2` holds for all `Values = -2..2`
    // (including `Havoc`), while `Job.tempBump` writes `balance + 2` inside a
    // transaction and rolls it back on the next step — triggering
    // `UncommittedEv` on round 1 and refinement widening on round 2.
    let refine_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Job",
            "status": {"field": "status", "enum": "JobStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN",
            "terminal": [],
            "generated": ["id"],
            "states": [{"name": "OPEN", "at": "prisma/schema.prisma:2:3"}],
            "fields": [{"name": "balance", "at": "prisma/schema.prisma:3:3"}],
        }],
        "processes": [
            process("Job.havoc", "src/job.ts", 1, vec![json!({
                "op": "havoc",
                "entity": "Job",
                "at": at("src/job.ts", 2),
            })]),
            process("Job.tempBump", "src/job.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/job.ts", 10),
                "body": [
                    {
                        "op": "write",
                        "entity": "Job",
                        "row": {"id": "id"},
                        "where": "any",
                        "set": {"balance": {"add": 2}},
                        "on_no_match": "noop",
                        "at": at("src/job.ts", 11),
                    },
                    {
                        "op": "read",
                        "entity": "Job",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/job.ts", 12),
                    },
                    {
                        "op": "throw",
                        "at": at("src/job.ts", 13),
                    },
                ],
            })]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "max-two",
            "entity": "Job",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "balance"}, "<=", 2]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");

    let dir_ref = temp_keep("r2-refine");
    let ref_first = run_check(&refine_ir, Checker::everystate(), Some(dir_ref.clone()));
    let ref_tla = std::fs::read_to_string(dir_ref.join("Anabasis_Job_P_max_two.tla")).expect("tla");
    let _ = std::fs::remove_dir_all(&dir_ref);
    assert!(
        !ref_tla.contains("active = 0"),
        "widened refinement round (follow != values) must disable single_active_run:\n{ref_tla}"
    );
    // `Havoc` picks `3` (one past literal `2`), violating `max-two` at line 2,
    // while refinement proves the rolled-back `tempBump` write at line 11 does
    // not violate it.
    let (v0, lines0) = user_finding_lines(&ref_first, "max-two");
    assert_eq!(v0, Verdict::Violated);
    assert!(
        !lines0.contains(&11),
        "refinement must clear rolled-back uncommitted violation at line 11: {lines0:?}"
    );
    for checker in checkers() {
        let rep = run_check(&refine_ir, checker, None);
        let (v, lines) = user_finding_lines(&rep, "max-two");
        assert_eq!(v, v0);
        assert_eq!(lines, lines0);
        assert_eq!(rep.promises[0].states, ref_first.promises[0].states);
    }
}

// ---------------------------------------------------------------------------
// R3: Dominated lock-free `idle` read bypass & pure read-only proc elimination
// ---------------------------------------------------------------------------

#[test]
fn r3_dominated_idle_read_bypass_and_read_only_proc_elimination() {
    let ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "DRAFT",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "DRAFT", "at": "prisma/schema.prisma:2:3"},
                {"name": "ACTIVE", "at": "prisma/schema.prisma:3:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:4:3"},
            ],
            "fields": [{"name": "amount", "at": "prisma/schema.prisma:5:3"}],
        }],
        "processes": [
            process("Order.create", "src/order.ts", 1, vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "set": {"amount": 0},
                "at": at("src/order.ts", 2),
            })]),
            // Guarded in-tx read dominated by write `where` status.
            process("Order.activate", "src/order.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 11),
                "body": [
                    {
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 12),
                    },
                    {
                        "op": "if",
                        "cond": {"or": [
                            {"not": {"matched": "r"}},
                            {"status": "r", "not_in": ["DRAFT"]},
                        ]},
                        "at": at("src/order.ts", 13),
                        "then": [{"op": "throw", "at": at("src/order.ts", 13)}],
                    },
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": {"in": ["DRAFT"]},
                        "to": "ACTIVE",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 14),
                    },
                ],
            })]),
            // Guarded in-tx read dominated by write `where` status + numeric match.
            process("Order.finish", "src/order.ts", 20, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 21),
                "body": [
                    {
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 22),
                    },
                    {
                        "op": "if",
                        "cond": {"or": [
                            {"not": {"matched": "r"}},
                            {"status": "r", "not_in": ["ACTIVE"]},
                            {"cmp": ["r.amount", "!=", 0]},
                        ]},
                        "at": at("src/order.ts", 23),
                        "then": [{"op": "throw", "at": at("src/order.ts", 23)}],
                    },
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": {"in": ["ACTIVE"]},
                        "match": [{"field": "amount", "op": "=", "value": 0}],
                        "to": "DONE",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 24),
                    },
                ],
            })]),
            // Pure read-only process: must be emptied so it adds no `p4` state var.
            process("Order.inspect", "src/order.ts", 30, vec![
                json!({
                    "op": "read",
                    "entity": "Order",
                    "row": {"id": "id"},
                    "where": "any",
                    "bind": "r1",
                    "on_no_match": "noop",
                    "at": at("src/order.ts", 31),
                }),
                json!({
                    "op": "read",
                    "entity": "Order",
                    "row": {"id": "id"},
                    "where": "any",
                    "bind": "r2",
                    "on_no_match": "noop",
                    "at": at("src/order.ts", 32),
                }),
            ]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "done-is-empty",
            "entity": "Order",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"or": [
                {"cmp": [{"field": "status"}, "!=", "DONE"]},
                {"cmp": [{"field": "amount"}, "=", 0]},
            ]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");

    let dir = temp_keep("r3-bypass");
    let first = run_check(&ir, Checker::everystate(), Some(dir.clone()));
    let btla = std::fs::read_to_string(dir.join("Anabasis_Order.tla")).expect("builtin tla");
    let ptla = std::fs::read_to_string(dir.join("Anabasis_Order_P_done_is_empty.tla"))
        .expect("promise tla");
    let _ = std::fs::remove_dir_all(&dir);

    for (label, tla) in [("builtin", &btla), ("promise", &ptla)] {
        assert!(
            !tla.contains("rowLock") && !tla.contains("committed ="),
            "{label} model must become single-step and drop tx vars:\n{tla}"
        );
        assert!(
            !tla.contains("p2 =") && !tla.contains("p3 =") && !tla.contains("p4 ="),
            "{label} model must drop stateful vars for activate/finish/inspect:\n{tla}"
        );
    }

    for checker in checkers() {
        let rep = run_check(&ir, checker, None);
        assert_eq!(rep.entities[0].states, first.entities[0].states);
        assert_eq!(rep.promises[0].states, first.promises[0].states);
        assert_eq!(rep.promises[0].verdict, Verdict::Holds);
        for p in &rep.entities[0].promises {
            assert!(
                matches!(p.verdict, Verdict::Holds | Verdict::NotApplicable),
                "{:?}: {:?}",
                p.promise,
                p.verdict
            );
        }
    }
}

#[test]
fn r3_soundness_guards_preserve_undominated_stale_and_decimal_verdicts() {
    // Guard A: Undominated numeric guard prevents a false failure.
    // `amount` is always 1, so `r.amount != 0` always returns early and the
    // write to `DONE` is unreachable. Bypassing without domination would make
    // `DONE` falsely reachable!
    let undom_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "ACTIVE",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "ACTIVE", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [{"name": "amount", "at": "prisma/schema.prisma:4:3"}],
        }],
        "processes": [
            process("Order.create", "src/order.ts", 1, vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "set": {"amount": 1},
                "at": at("src/order.ts", 2),
            })]),
            process("Order.finish", "src/order.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 10),
                "body": [
                    {
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 11),
                    },
                    {
                        "op": "if",
                        "cond": {"or": [
                            {"not": {"matched": "r"}},
                            {"cmp": ["r.amount", "!=", 0]},
                        ]},
                        "at": at("src/order.ts", 12),
                        "then": [{"op": "throw", "at": at("src/order.ts", 12)}],
                    },
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": {"in": ["ACTIVE"]},
                        "to": "DONE",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 13),
                    },
                ],
            })]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "never-done",
            "entity": "Order",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"or": [
                {"cmp": [{"field": "status"}, "!=", "DONE"]},
                {"cmp": [{"field": "amount"}, "=", 0]},
            ]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");

    for checker in checkers() {
        let rep = run_check(&undom_ir, checker, None);
        let (verdict, _) = user_finding_lines(&rep, "never-done");
        assert_eq!(
            verdict,
            Verdict::Holds,
            "undominated numeric read must not be bypassed"
        );
    }

    // Guard B: Stale transition via narrowed `known` (`read` checks DRAFT,
    // `write` allows DRAFT or ACTIVE -> concurrent activate causes STALE).
    let stale_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "DRAFT",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "DRAFT", "at": "prisma/schema.prisma:2:3"},
                {"name": "ACTIVE", "at": "prisma/schema.prisma:3:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:4:3"},
            ],
            "fields": [],
        }],
        "processes": [
            process("Order.create", "src/order.ts", 1, vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "at": at("src/order.ts", 2),
            })]),
            process("Order.activate", "src/order.ts", 5, vec![json!({
                "op": "write",
                "entity": "Order",
                "row": {"id": "id"},
                "where": {"in": ["DRAFT"]},
                "to": "ACTIVE",
                "on_no_match": "noop",
                "at": at("src/order.ts", 6),
            })]),
            process("Order.staleFinish", "src/order.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 10),
                "body": [
                    {
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 11),
                    },
                    {
                        "op": "if",
                        "cond": {"status": "r", "not_in": ["DRAFT"]},
                        "at": at("src/order.ts", 12),
                        "then": [{"op": "throw", "at": at("src/order.ts", 12)}],
                    },
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": {"in": ["DRAFT", "ACTIVE"]},
                        "to": "DONE",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 13),
                    },
                ],
            })]),
        ],
        "transition_tables": [],
        "promises": [],
        "uncovered": [],
    }))
    .expect("valid IR");

    for checker in checkers() {
        let rep = run_check(&stale_ir, checker, None);
        let (verdict, lines) = builtin_finding_lines(&rep, Promise::NoStaleTransition);
        assert_eq!(verdict, Verdict::Violated);
        assert!(
            lines.contains(&13),
            "must preserve stale transition at line 13: {lines:?}"
        );
    }

    // Guard C: Decimal model disables JS `PCond::Cmp` extraction so NaN
    // semantics stay exact across everystate and TLC.
    let decimal_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Wallet",
            "status": {"field": "status", "enum": "WalletStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN",
            "terminal": ["CLOSED"],
            "generated": ["id"],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "CLOSED", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [{"name": "bal", "at": "prisma/schema.prisma:4:3", "type": "decimal", "scale": 2}],
        }],
        "processes": [
            process("Wallet.close", "src/wallet.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/wallet.ts", 10),
                "body": [
                    {
                        "op": "read",
                        "entity": "Wallet",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/wallet.ts", 11),
                    },
                    {
                        "op": "if",
                        "cond": {"cmp": ["r.bal", "!=", 0]},
                        "at": at("src/wallet.ts", 12),
                        "then": [{"op": "throw", "at": at("src/wallet.ts", 12)}],
                    },
                    {
                        "op": "write",
                        "entity": "Wallet",
                        "row": {"id": "id"},
                        "where": {"in": ["OPEN"]},
                        "match": [{"field": "bal", "op": "=", "value": 0}],
                        "to": "CLOSED",
                        "on_no_match": "noop",
                        "at": at("src/wallet.ts", 13),
                    },
                ],
            })]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "closed-is-zero",
            "entity": "Wallet",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"or": [
                {"cmp": [{"field": "status"}, "!=", "CLOSED"]},
                {"cmp": [{"field": "bal"}, "=", 0]},
            ]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");

    let dir_dec = temp_keep("r3-decimal");
    let dec_first = run_check(&decimal_ir, Checker::everystate(), Some(dir_dec.clone()));
    let dec_tla =
        std::fs::read_to_string(dir_dec.join("Anabasis_Wallet_P_closed_is_zero.tla")).expect("tla");
    let _ = std::fs::remove_dir_all(&dir_dec);
    assert!(
        dec_tla.contains("p1"),
        "decimal JS Cmp read must not be bypassed:\n{dec_tla}"
    );
    for checker in checkers() {
        let rep = run_check(&decimal_ir, checker, None);
        assert_eq!(rep.promises[0].verdict, dec_first.promises[0].verdict);
        assert_eq!(rep.promises[0].states, dec_first.promises[0].states);
    }

    // Guard D (Round 1 review finding #1): Two-row decimal model with SQL
    // `Read.matches` + `Write.matches` (`bal > 0`) must NOT bypass `Read`:
    // `Read` uses TLA+ `<` (`NaN > 0` = FALSE) while `Write` uses Postgres
    // `sql_cmp` (`NaN > 0` = TRUE); bypassing `Read` would cause a false
    // failure on `NaN`.
    let decimal_two_row_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Wallet",
            "status": {"field": "status", "enum": "WalletStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "OPEN",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "OPEN", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [{"name": "bal", "at": "prisma/schema.prisma:4:3", "type": "decimal", "scale": 2}],
        }],
        "processes": [
            process("Wallet.close", "src/wallet.ts", 20, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/wallet.ts", 20),
                "body": [
                    {
                        "op": "read",
                        "entity": "Wallet",
                        "row": {"id": "id"},
                        "where": {"in": ["OPEN"]},
                        "match": [{"field": "bal", "op": ">", "value": 0}],
                        "bind": "r",
                        "on_no_match": "throw",
                        "at": at("src/wallet.ts", 21),
                    },
                    {
                        "op": "write",
                        "entity": "Wallet",
                        "row": {"id": "id"},
                        "where": {"in": ["OPEN"]},
                        "match": [{"field": "bal", "op": ">", "value": 0}],
                        "to": "DONE",
                        "on_no_match": "noop",
                        "at": at("src/wallet.ts", 22),
                    },
                ],
            })]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "done-positive-pair",
            "entity": "Wallet",
            "rows": ["a", "b"],
            "at": "anabasis.promises.ts:1:1",
            "holds": {"or": [
                {"cmp": [{"field": "status", "row": "a"}, "!=", "DONE"]},
                {"cmp": [{"field": "bal", "row": "a"}, ">", 0]},
            ]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");

    for checker in checkers() {
        let rep = run_check(&decimal_two_row_ir, checker, None);
        assert_eq!(
            rep.promises[0].verdict,
            Verdict::Holds,
            "two-row decimal Read.matches must not be bypassed into Write sql_cmp"
        );
    }
}

// ---------------------------------------------------------------------------
// R4: Row-locked transaction prefix merging
// ---------------------------------------------------------------------------

#[test]
fn r4_row_locked_tx_prefix_merges_and_eliminates_tx_vars() {
    let ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "DRAFT",
            "terminal": ["ACTIVE"],
            "generated": ["id"],
            "states": [
                {"name": "DRAFT", "at": "prisma/schema.prisma:2:3"},
                {"name": "ACTIVE", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [{"name": "amount", "at": "prisma/schema.prisma:5:3"}],
        }],
        "processes": [
            process("Order.create", "src/order.ts", 1, vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "set": {"amount": 1},
                "at": at("src/order.ts", 2),
            })]),
            process("Order.activate", "src/order.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 11),
                "body": [
                    {
                        "op": "lock",
                        "kind": "row",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "throws": true,
                        "at": at("src/order.ts", 12),
                    },
                    {
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 13),
                    },
                    {
                        "op": "if",
                        "cond": {"status": "r", "not_in": ["DRAFT"]},
                        "at": at("src/order.ts", 14),
                        "then": [{"op": "throw", "at": at("src/order.ts", 14)}],
                    },
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "to": "ACTIVE",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 15),
                    },
                ],
            })]),
            process("Order.debit", "src/order.ts", 20, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 21),
                "body": [
                    {
                        "op": "lock",
                        "kind": "row",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "throws": true,
                        "at": at("src/order.ts", 22),
                    },
                    {
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 23),
                    },
                    {
                        "op": "if",
                        "cond": {"or": [
                            {"not": {"matched": "r"}},
                            {"cmp": ["r.amount", "<", 1]},
                        ]},
                        "at": at("src/order.ts", 24),
                        "then": [{"op": "throw", "at": at("src/order.ts", 24)}],
                    },
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "set": {"amount": {"sub": 1}},
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 25),
                    },
                ],
            })]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "non-negative",
            "entity": "Order",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "amount"}, ">=", 0]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");

    let dir = temp_keep("r4-merge");
    let first = run_check(&ir, Checker::everystate(), Some(dir.clone()));
    let btla = std::fs::read_to_string(dir.join("Anabasis_Order.tla")).expect("builtin tla");
    let ptla = std::fs::read_to_string(dir.join("Anabasis_Order_P_non_negative.tla"))
        .expect("promise tla");
    let _ = std::fs::remove_dir_all(&dir);

    for (label, tla) in [("builtin", &btla), ("promise", &ptla)] {
        assert!(
            !tla.contains("rowLock") && !tla.contains("committed ="),
            "{label} model must merge LockRow+Read+Write into single-step tx:\n{tla}"
        );
        assert!(
            !tla.contains("p2 =") && !tla.contains("p3 ="),
            "{label} model must become stateless after R4 merge:\n{tla}"
        );
    }

    for checker in checkers() {
        let rep = run_check(&ir, checker, None);
        assert_eq!(rep.entities[0].states, first.entities[0].states);
        assert_eq!(rep.promises[0].states, first.promises[0].states);
        assert_eq!(rep.promises[0].verdict, Verdict::Holds);
        for p in &rep.entities[0].promises {
            assert!(
                matches!(p.verdict, Verdict::Holds | Verdict::NotApplicable),
                "{:?}: {:?}",
                p.promise,
                p.verdict
            );
        }
    }
}

#[test]
fn r4_soundness_guards_catch_locked_write_bugs_and_preserve_rollback_and_key_lock() {
    // Guard A: A bug inside a merged row-locked tx MUST still be caught AND
    // report the violating write's line (line 24), NOT the LockRow line (21).
    let bug_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "DRAFT",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "DRAFT", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [],
        }],
        "processes": [
            process("Order.finish", "src/order.ts", 1, vec![json!({
                "op": "write",
                "entity": "Order",
                "row": {"id": "id"},
                "where": {"in": ["DRAFT"]},
                "to": "DONE",
                "on_no_match": "noop",
                "at": at("src/order.ts", 2),
            })]),
            process("Order.reopenLocked", "src/order.ts", 20, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 20),
                "body": [
                    {
                        "op": "lock",
                        "kind": "row",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "at": at("src/order.ts", 21),
                    },
                    {
                        "op": "read",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "r",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 22),
                    },
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "to": "DRAFT",
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 24),
                    },
                ],
            })]),
        ],
        "transition_tables": [],
        "promises": [],
        "uncovered": [],
    }))
    .expect("valid IR");

    for checker in checkers() {
        let rep = run_check(&bug_ir, checker, None);
        let (verdict, lines) = builtin_finding_lines(&rep, Promise::TerminalIsFinal);
        assert_eq!(verdict, Verdict::Violated);
        assert_eq!(
            lines,
            BTreeSet::from([24]),
            "merged locked tx must report the write line (24), not LockRow (21)"
        );
    }

    // Guard B: Advisory `LockKey` after `LockRow` and rollback after uncommitted
    // write must NOT merge across `LockKey` or drop `has_tx`.
    let key_rollback_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Order",
            "status": {"field": "status", "enum": "OrderStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "DRAFT",
            "terminal": ["DONE"],
            "generated": ["id"],
            "states": [
                {"name": "DRAFT", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [{"name": "amount", "at": "prisma/schema.prisma:4:3"}],
        }],
        "processes": [
            process("Order.create", "src/order.ts", 1, vec![json!({
                "op": "create",
                "entity": "Order",
                "status": {"default": true},
                "set": {"amount": 1},
                "at": at("src/order.ts", 2),
            })]),
            process("Order.rollbackTx", "src/order.ts", 10, vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at("src/order.ts", 10),
                "body": [
                    {
                        "op": "lock",
                        "kind": "row",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "at": at("src/order.ts", 11),
                    },
                    {
                        "op": "lock",
                        "kind": "key",
                        "key": {"fn": "hashtext", "parts": ["global"]},
                        "at": at("src/order.ts", 12),
                    },
                    {
                        "op": "write",
                        "entity": "Order",
                        "row": {"id": "id"},
                        "where": "any",
                        "set": {"amount": {"sub": 2}},
                        "on_no_match": "noop",
                        "at": at("src/order.ts", 13),
                    },
                    {
                        "op": "throw",
                        "at": at("src/order.ts", 14),
                    },
                ],
            })]),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "non-negative",
            "entity": "Order",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "amount"}, ">=", 0]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");

    let dir_kb = temp_keep("r4-key-rollback");
    let kb_first = run_check(
        &key_rollback_ir,
        Checker::everystate(),
        Some(dir_kb.clone()),
    );
    let kb_tla =
        std::fs::read_to_string(dir_kb.join("Anabasis_Order_P_non_negative.tla")).expect("tla");
    let _ = std::fs::remove_dir_all(&dir_kb);
    assert!(
        kb_tla.contains("rowLock") && kb_tla.contains("adv"),
        "LockKey + rollback tx must keep rowLock and adv:\n{kb_tla}"
    );
    for checker in checkers() {
        let rep = run_check(&key_rollback_ir, checker, None);
        assert_eq!(rep.promises[0].verdict, kb_first.promises[0].verdict);
        assert_eq!(rep.promises[0].states, kb_first.promises[0].states);
        // The uncommitted write always rolls back, so the committed promise holds!
        assert_eq!(rep.promises[0].verdict, Verdict::Holds);
    }
}
