//! Soundness and scaling tests for local CFG/action reductions, stateless
//! processes, and single-active-run decomposition under subsumed havoc (#113).
//!
//! Each test exercises both the reduction and its soundness guard on
//! hand-written IR (and on `.github/scripts/catch-project.py`) across both
//! `everystate` and TLC.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use anabasis::check::report::PlaceFinding;
use anabasis::check::{self, Budget, Checker, Options, Promise, Report, Verdict};
use anabasis::ir::Ir;
use serde_json::{Value, json};

fn at(line: u32) -> String {
    format!("src/jobs.ts:{line}:1")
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

fn job_ir(states: &[&str], terminal: &[&str], generated: &[&str], processes: Vec<Value>) -> Ir {
    job_ir_with(states, terminal, generated, vec![], vec![], processes)
}

fn job_ir_with(
    states: &[&str],
    terminal: &[&str],
    generated: &[&str],
    fields: Vec<Value>,
    promises: Vec<Value>,
    processes: Vec<Value>,
) -> Ir {
    let states: Vec<Value> = states
        .iter()
        .enumerate()
        .map(|(i, s)| json!({"name": s, "at": format!("prisma/schema.prisma:{}:3", i + 2)}))
        .collect();
    serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Job",
            "status": {"field": "status", "enum": "JobStatus", "at": "prisma/schema.prisma:1:3"},
            "default": states[0]["name"],
            "terminal": terminal,
            "generated": generated,
            "states": states,
            "fields": fields,
        }],
        "processes": processes,
        "transition_tables": [],
        "promises": promises,
        "uncovered": [],
    }))
    .expect("valid IR")
}

fn process(id: &str, line: u32, body: Vec<Value>) -> Value {
    json!({
        "id": id,
        "trigger": {"kind": "http", "route": format!("POST /{id}")},
        "at": at(line),
        "body": body,
    })
}

fn read(bind: &str, line: u32) -> Value {
    json!({
        "op": "read",
        "entity": "Job",
        "row": {"id": "id"},
        "where": "any",
        "bind": bind,
        "on_no_match": "noop",
        "at": at(line),
    })
}

fn write_where(filter: Value, to: &str, line: u32) -> Value {
    json!({
        "op": "write",
        "entity": "Job",
        "row": {"id": "id"},
        "where": filter,
        "to": to,
        "on_no_match": "noop",
        "at": at(line),
    })
}

fn write_in(from: &[&str], to: &str, line: u32) -> Value {
    write_where(json!({"in": from}), to, line)
}

/// Models a `try { body } catch { catch_body }` block in the IR shape produced
/// by the extractor: opaque throw edges before and after each statement.
fn try_catch(label: u32, body: Vec<Value>, catch_body: Vec<Value>, line: u32) -> Value {
    let mut inner = Vec::new();
    for op in body {
        inner.push(json!({
            "op": "if",
            "cond": "opaque",
            "at": at(line),
            "then": [{"op": "leave", "label": label, "at": at(line)}],
        }));
        inner.push(op);
    }
    inner.push(json!({
        "op": "if",
        "cond": "opaque",
        "at": at(line),
        "then": [{"op": "leave", "label": label, "at": at(line)}],
    }));
    // Normal completion leaves the outer try/catch wrapper without running catch.
    let outer = label + 1000;
    inner.push(json!({"op": "leave", "label": outer, "at": at(line)}));
    let mut seq = vec![json!({
        "op": "block",
        "label": label,
        "at": at(line),
        "body": inner,
    })];
    seq.extend(catch_body);
    json!({
        "op": "block",
        "label": outer,
        "at": at(line),
        "body": seq,
    })
}

fn run_check(ir: &Ir, checker: Checker, out: Option<std::path::PathBuf>) -> Report {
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

fn offending(report: &Report, promise: Promise) -> BTreeSet<(u32, String)> {
    let mut out = BTreeSet::new();
    for e in &report.entities {
        for p in e.promises.iter().filter(|p| p.promise == promise) {
            for f in p.per_place() {
                if let PlaceFinding::Write {
                    at, transitions, ..
                } = f
                {
                    for t in transitions {
                        out.insert((at.line, format!("{} -> {}", t.from, t.to)));
                    }
                }
            }
        }
    }
    out
}

fn spec_of(ir: &Ir, tag: &str) -> (Report, String) {
    let dir = std::env::temp_dir().join(format!("anabasis-catch-red-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let report = run_check(ir, Checker::everystate(), Some(dir.clone()));
    let tla = std::fs::read_to_string(dir.join("Anabasis_Job.tla")).expect("tla module");
    let _ = std::fs::remove_dir_all(&dir);
    (report, tla)
}

/// Dead post-outcome branches (`Hit` + `!matched`, `Miss` + `matched`) and
/// empty `known` narrowings on `!matched` are pruned; compound conditions that
/// can still evaluate true when a second field is uninitialized (`other`) keep
/// their narrowing.
#[test]
fn dead_post_outcome_branches_and_empty_narrows_are_pruned_soundly() {
    let try_proc = process(
        "Jobs.step",
        10,
        vec![try_catch(
            1,
            vec![
                read("row", 11),
                json!({
                    "op": "if",
                    "cond": {"not": {"matched": "row"}},
                    "at": at(12),
                    "then": [{"op": "leave", "label": 1001, "at": at(12)}],
                }),
                write_in(&["PENDING"], "ACTIVE", 13),
            ],
            vec![write_in(&["ACTIVE"], "FAILED", 15)],
            14,
        )],
    );
    let ir = job_ir(
        &["PENDING", "ACTIVE", "FAILED"],
        &["FAILED"],
        &["id"],
        vec![try_proc],
    );
    let (ev, tla) = spec_of(&ir, "dead-branch");
    assert!(
        !tla.contains("\\cap {}"),
        "empty narrows on !matched must not emit `\\cap {{}}`:\n{tla}"
    );
    assert!(
        !tla.contains("p1 ="),
        "fully reduced stateless try/catch process must omit p1:\n{tla}"
    );
    assert_eq!(ev.entities[0].states, 3);
    for checker in checkers() {
        let rep = run_check(&ir, checker, None);
        assert_eq!(rep.entities[0].states, ev.entities[0].states);
        assert_eq!(rep.verdict(Promise::NoStaleTransition), Verdict::Holds);
    }

    // Soundness guard: an `Or(Not(Matched(row)), Status(other, [PENDING]))`
    // where `other` may be `"other"` (uninitialized) can take the true branch
    // while `row` holds a status, so its narrowing MUST NOT be discarded.
    let guard_ir = job_ir(
        &["PENDING", "ACTIVE", "FAILED"],
        &["FAILED"],
        &[],
        vec![process(
            "Jobs.guard",
            20,
            vec![
                read("row", 21),
                json!({
                    "op": "if",
                    "cond": "opaque",
                    "at": at(22),
                    "then": [json!({
                        "op": "read",
                        "entity": "Job",
                        "row": {"id": "id"},
                        "where": {"in": ["ACTIVE"]},
                        "bind": "other",
                        "on_no_match": "noop",
                        "at": at(23),
                    })],
                }),
                json!({
                    "op": "if",
                    "cond": {"or": [
                        {"not": {"matched": "row"}},
                        {"status": "other", "in": ["PENDING"]},
                    ]},
                    "at": at(24),
                    "then": [write_where(json!("any"), "FAILED", 25)],
                }),
            ],
        )],
    );
    for checker in checkers() {
        let rep = run_check(&guard_ir, checker, None);
        assert_eq!(
            rep.verdict(Promise::NoStaleTransition),
            Verdict::Violated,
            "narrowing from Or(Not(Matched), Status(uninit)) must stay sound"
        );
    }
}

/// `known` is reset on entry to a catch PC only when every future write's
/// filter is covered by the guaranteed `known` set. When a try write sets a
/// status not covering the catch write's filter (e.g. `DONE` vs `ACTIVE`, or
/// unguarded catch), `known` stays live and catches stale transitions.
#[test]
fn known_reset_respects_future_write_filters() {
    // 1. Covered: `PENDING -> ACTIVE` followed by catch `ACTIVE -> FAILED`.
    let covered = job_ir(
        &["PENDING", "ACTIVE", "DONE", "FAILED"],
        &["DONE", "FAILED"],
        &["id"],
        vec![process(
            "Jobs.covered",
            10,
            vec![try_catch(
                1,
                vec![write_in(&["PENDING"], "ACTIVE", 11)],
                vec![write_in(&["ACTIVE"], "FAILED", 12)],
                12,
            )],
        )],
    );
    let (rep, tla) = spec_of(&covered, "known-covered");
    assert!(!tla.contains("p1 ="), "covered catch must become stateless");
    assert_eq!(rep.entities[0].states, 4);

    // 2. Uncovered (soundness guard): `ACTIVE -> DONE` followed by catch
    //    `ACTIVE -> FAILED`, with another process able to return `DONE -> ACTIVE`.
    //    Reverting `need.is_subset(&after)` causes a false pass here.
    let uncovered = job_ir(
        &["PENDING", "ACTIVE", "DONE", "FAILED"],
        &["FAILED"],
        &["id"],
        vec![
            process("Jobs.reopen", 5, vec![write_in(&["DONE"], "ACTIVE", 6)]),
            process(
                "Jobs.complete",
                10,
                vec![try_catch(
                    1,
                    vec![write_in(&["ACTIVE"], "DONE", 11)],
                    vec![write_in(&["ACTIVE"], "FAILED", 12)],
                    12,
                )],
            ),
        ],
    );
    for checker in checkers() {
        let rep = run_check(&uncovered, checker, None);
        assert_eq!(rep.verdict(Promise::NoStaleTransition), Verdict::Violated);
        assert!(
            offending(&rep, Promise::NoStaleTransition)
                .contains(&(12, "ACTIVE -> FAILED".to_owned())),
            "catch write must be reported stale when try wrote DONE and row returned to ACTIVE"
        );
    }

    // 3. Unguarded catch (#99 shape): `try` writes `ACTIVE`, another process
    //    moves `ACTIVE -> DONE`, and unguarded `catch` overwrites `DONE -> FAILED`.
    let unguarded = job_ir(
        &["PENDING", "ACTIVE", "DONE", "FAILED"],
        &["DONE", "FAILED"],
        &["id"],
        vec![
            process("Jobs.finish", 1, vec![write_in(&["ACTIVE"], "DONE", 2)]),
            process(
                "Jobs.ship",
                10,
                vec![try_catch(
                    1,
                    vec![write_in(&["PENDING"], "ACTIVE", 11)],
                    vec![write_where(json!("any"), "FAILED", 12)],
                    12,
                )],
            ),
        ],
    );
    for checker in checkers() {
        let rep = run_check(&unguarded, checker, None);
        assert_eq!(rep.verdict(Promise::TerminalIsFinal), Verdict::Violated);
        assert_eq!(rep.verdict(Promise::NoStaleTransition), Verdict::Violated);
    }
}

/// Unobserved non-narrowing reads are bypassed, while reads that narrow
/// `known`, read tracked numeric fields, or guard a `Create` stay intact.
#[test]
fn unobserved_read_bypass_keeps_guarded_reads_and_creates_intact() {
    // 1. Read whose status is tested MUST NOT be bypassed (detects stale write).
    let status_read = job_ir(
        &["PENDING", "ACTIVE", "DONE"],
        &["DONE"],
        &[],
        vec![
            process("Jobs.finish", 1, vec![write_in(&["PENDING"], "DONE", 2)]),
            process(
                "Jobs.activate",
                10,
                vec![
                    read("row", 11),
                    json!({
                        "op": "if",
                        "cond": {"not": {"status": "row", "in": ["PENDING"]}},
                        "at": at(12),
                        "then": [{"op": "throw", "at": at(12)}],
                    }),
                    write_where(json!("any"), "ACTIVE", 13),
                ],
            ),
        ],
    );
    for checker in checkers() {
        let rep = run_check(&status_read, checker, None);
        assert_eq!(rep.verdict(Promise::NoStaleTransition), Verdict::Violated);
        assert_eq!(rep.verdict(Promise::TerminalIsFinal), Verdict::Violated);
    }

    // 2. Read whose numeric field is tested for a user promise MUST NOT be bypassed.
    let num_read = job_ir_with(
        &["OPEN"],
        &[],
        &[],
        vec![json!({"name": "balance", "at": "prisma/schema.prisma:10:3"})],
        vec![json!({
            "name": "non-negative",
            "entity": "Job",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "balance"}, ">=", 0]},
        })],
        vec![process(
            "Jobs.withdraw",
            20,
            vec![
                read("row", 21),
                json!({
                    "op": "if",
                    "cond": {"cmp": ["row.balance", "<", 1]},
                    "at": at(22),
                    "then": [{"op": "throw", "at": at(22)}],
                }),
                json!({
                    "op": "write",
                    "entity": "Job",
                    "row": {"id": "id"},
                    "where": "any",
                    "set": {"balance": {"sub": 1}},
                    "on_no_match": "noop",
                    "at": at(23),
                }),
            ],
        )],
    );
    for checker in checkers() {
        let rep = run_check(&num_read, checker, None);
        assert_eq!(
            rep.promises[0].verdict,
            Verdict::Violated,
            "concurrent check-then-act on balance must remain violated"
        );
    }

    // 3. Precision guard: an unobserved read whose Hit branch leads to a
    //    counted external call (`StmtKind::Event`) must NOT be bypassed,
    //    because `Event` does not check `status # "absent"`. With `create`
    //    always rolling back, the row stays absent and `Api.send` must never
    //    fire (1 distinct state, read PC kept). Bypassing the read lets
    //    `Api.send` fire spuriously on the absent row.
    let read_before_call: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Job",
            "status": {"field": "status", "enum": "JobStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "PENDING",
            "terminal": ["DONE"],
            "generated": [],
            "states": [
                {"name": "PENDING", "at": "prisma/schema.prisma:2:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:3:3"},
            ],
            "fields": [],
        }],
        "processes": [
            process(
                "Jobs.abortedCreate",
                30,
                vec![json!({
                    "op": "transaction",
                    "isolation": "read_committed",
                    "at": at(31),
                    "body": [
                        {
                            "op": "create",
                            "entity": "Job",
                            "status": "PENDING",
                            "at": at(32),
                        },
                        {"op": "throw", "at": at(33)},
                    ],
                })],
            ),
            process(
                "Jobs.guardedCall",
                40,
                vec![
                    json!({
                        "op": "read",
                        "entity": "Job",
                        "row": {"id": "id"},
                        "where": "any",
                        "bind": "row",
                        "on_no_match": "noop",
                        "at": at(41),
                    }),
                    json!({
                        "op": "if",
                        "cond": {"not": {"matched": "row"}},
                        "at": at(42),
                        "then": [{"op": "throw", "at": at(42)}],
                    }),
                    json!({
                        "op": "call",
                        "target": "Api.send",
                        "args": {"jobId": "id"},
                        "at": at(43),
                    }),
                ],
            ),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "no-call-on-absent",
            "entity": "Job",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"calls": {"target": "Api.send", "row": "jobId", "match": []}}, "<=", 0]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");
    let dir = std::env::temp_dir().join(format!("anabasis-read-call-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let rep_ev = run_check(&read_before_call, Checker::everystate(), Some(dir.clone()));
    let ptla = std::fs::read_to_string(dir.join("Anabasis_Job_P_no_call_on_absent.tla"))
        .expect("promise tla");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        ptla.contains("p2 ="),
        "unobserved read guarding a counted call must not be bypassed:\n{ptla}"
    );
    assert_eq!(
        rep_ev.promises[0].states, 1,
        "Api.send must never fire while the row stays absent"
    );
    for checker in checkers() {
        let rep = run_check(&read_before_call, checker, None);
        assert_eq!(rep.promises[0].states, 1);
        assert_eq!(rep.promises[0].verdict, Verdict::Holds);
    }
}

/// Single-statement committing transactions omit `committed`/`rowLock` while
/// keeping `", commits"` in traces, whereas a transaction that writes and
/// rolls back in the same step MUST keep `has_tx = true` so the rollback undoes
/// the uncommitted write.
#[test]
fn single_step_tx_folding_preserves_same_step_rollback() {
    // 1. Single-statement committing tx drops `committed`/`rowLock`.
    let commit_tx = job_ir(
        &["PENDING", "DONE"],
        &["DONE"],
        &["id"],
        vec![process(
            "Jobs.commitOne",
            10,
            vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at(11),
                "body": [write_in(&["PENDING"], "DONE", 12)],
            })],
        )],
    );
    let (rep, tla) = spec_of(&commit_tx, "single-tx");
    assert!(
        !tla.contains("rowLock"),
        "single-step committing tx should omit rowLock:\n{tla}"
    );
    assert_eq!(rep.entities[0].states, 2);

    // 2. Soundness guard: a transaction that decrements balance below 0 and
    //    immediately throws (rolling back in the same step) MUST keep `has_tx`
    //    so the committed row stays >= 0.
    let rollback_tx = job_ir_with(
        &["OPEN"],
        &[],
        &[],
        vec![json!({"name": "balance", "at": "prisma/schema.prisma:10:3"})],
        vec![json!({
            "name": "non-negative",
            "entity": "Job",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "balance"}, ">=", 0]},
        })],
        vec![process(
            "Jobs.abortDebit",
            20,
            vec![json!({
                "op": "transaction",
                "isolation": "read_committed",
                "at": at(21),
                "body": [
                    json!({
                        "op": "write",
                        "entity": "Job",
                        "row": {"id": "id"},
                        "where": "any",
                        "set": {"balance": {"sub": 1}},
                        "on_no_match": "noop",
                        "at": at(22),
                    }),
                    {"op": "throw", "at": at(23)},
                ],
            })],
        )],
    );
    for checker in checkers() {
        let rep = run_check(&rollback_tx, checker, None);
        assert_eq!(
            rep.promises[0].verdict,
            Verdict::Holds,
            "same-step rollback must not commit an uncommitted violation"
        );
    }

    // 3. Soundness guard: a 2-statement locked transaction MUST NOT be folded
    //    or have its second statement idle-subsumed.
    let locked_tx = job_ir(
        &["PENDING", "ACTIVE", "DONE"],
        &["DONE"],
        &["id"],
        vec![
            process(
                "Jobs.safeFinish",
                30,
                vec![json!({
                    "op": "transaction",
                    "isolation": "read_committed",
                    "at": at(31),
                    "body": [
                        json!({"op": "lock", "kind": "row", "entity": "Job", "row": {"id": "id"}, "at": at(32)}),
                        read("row", 33),
                        json!({
                            "op": "if",
                            "cond": {"status": "row", "not_in": ["ACTIVE"]},
                            "at": at(34),
                            "then": [{"op": "throw", "at": at(34)}],
                        }),
                        write_where(json!("any"), "DONE", 35),
                    ],
                })],
            ),
            process("Jobs.start", 40, vec![write_in(&["PENDING"], "ACTIVE", 41)]),
        ],
    );
    for checker in checkers() {
        let rep = run_check(&locked_tx, checker, None);
        assert_eq!(rep.verdict(Promise::TerminalIsFinal), Verdict::Holds);
        assert_eq!(rep.verdict(Promise::NoStaleTransition), Verdict::Holds);
    }
}

/// Ten distinct `try/catch` methods on one entity (without any havoc) all
/// collapse to stateless actions, keeping state count constant (`|States|`) and
/// catching a planted bug in method #9 on both `everystate` and TLC.
#[test]
fn distinct_stateless_try_catch_methods_do_not_multiply_states() {
    let states = [
        "S0", "S1", "S2", "S3", "S4", "S5", "S6", "S7", "S8", "S9", "S10", "FAILED",
    ];
    let make_procs = |buggy: bool| -> Vec<Value> {
        (0..10usize)
            .map(|i| {
                let base = 10 + (i as u32) * 10;
                let from = states[i];
                let to = states[i + 1];
                let catch_write = if buggy && i == 8 {
                    // Planted bug: unguarded catch write in method #9.
                    write_where(json!("any"), "FAILED", base + 5)
                } else {
                    write_in(&[to], "FAILED", base + 5)
                };
                process(
                    &format!("Jobs.step{i}"),
                    base,
                    vec![try_catch(
                        i as u32 + 1,
                        vec![
                            read(&format!("r{i}"), base + 1),
                            json!({
                                "op": "if",
                                "cond": {"not": {"matched": format!("r{i}")}},
                                "at": at(base + 2),
                                "then": [{"op": "leave", "label": i as u32 + 1001, "at": at(base + 2)}],
                            }),
                            write_in(&[from], to, base + 3),
                        ],
                        vec![catch_write],
                        base + 4,
                    )],
                )
            })
            .collect()
    };

    let clean = job_ir(&states, &["FAILED"], &["id"], make_procs(false));
    let (ev_clean, tla) = spec_of(&clean, "ten-distinct");
    assert!(
        !tla.contains("SYMMETRY Sym"),
        "all stateless -> no Sym:\n{tla}"
    );
    assert_eq!(ev_clean.entities[0].states, states.len() as u64);
    for checker in checkers() {
        let rep = run_check(&clean, checker, None);
        assert_eq!(rep.entities[0].states, states.len() as u64);
        assert_eq!(rep.verdict(Promise::TerminalIsFinal), Verdict::Holds);
        assert_eq!(rep.verdict(Promise::NoStaleTransition), Verdict::Holds);
    }

    let buggy = job_ir(&states, &["FAILED"], &["id"], make_procs(true));
    for checker in checkers() {
        let rep = run_check(&buggy, checker, None);
        assert_eq!(rep.verdict(Promise::NoStaleTransition), Verdict::Violated);
        assert!(
            offending(&rep, Promise::NoStaleTransition)
                .iter()
                .any(|(line, _)| *line == 95),
            "planted bug in method #9 must be detected"
        );
    }
}

/// Under subsumed `Havoc` on a built-in status model, `single_active_run`
/// scales linearly with the number of distinct stateful processes while
/// preserving both stale violations and lock-protected transactions; user
/// promises with numeric fields do NOT enable `single_active_run`.
#[test]
fn single_active_run_under_havoc_scales_linearly_and_preserves_soundness() {
    let build = |n: usize| -> Ir {
        let mut procs = vec![process(
            "Jobs.hook",
            1,
            vec![json!({"op": "havoc", "entity": "Job", "at": at(2)})],
        )];
        for i in 0..n {
            let base = 10 + (i as u32) * 10;
            // Stateful process: try writes `DONE` (`known = {DONE}`), catch
            // writes `ACTIVE -> FAILED` (`ACTIVE \notin {DONE}` -> stale!).
            procs.push(process(
                &format!("Jobs.worker{i}"),
                base,
                vec![try_catch(
                    i as u32 + 1,
                    vec![write_in(&["ACTIVE"], "DONE", base + 1)],
                    vec![write_in(&["ACTIVE"], "FAILED", base + 2)],
                    base + 2,
                )],
            ));
        }
        job_ir(
            &["PENDING", "ACTIVE", "DONE", "FAILED"],
            &["DONE", "FAILED"],
            &["id"],
            procs,
        )
    };

    let (r4, tla4) = spec_of(&build(4), "sar-4");
    let (r8, tla8) = spec_of(&build(8), "sar-8");
    assert!(
        tla4.contains("active = 0"),
        "expected single_active_run:\n{tla4}"
    );
    assert!(
        !tla8.contains("SYMMETRY Sym"),
        "single_active_run needs no Sym"
    );
    assert!(
        r8.entities[0].states < r4.entities[0].states * 3,
        "states must grow linearly: 4 procs -> {}, 8 procs -> {}",
        r4.entities[0].states,
        r8.entities[0].states
    );
    for checker in checkers() {
        let rep = run_check(&build(8), checker, None);
        assert_eq!(rep.entities[0].states, r8.entities[0].states);
        let stale = offending(&rep, Promise::NoStaleTransition);
        for i in 0..8u32 {
            let line = 10 + i * 10 + 2;
            assert!(
                stale.contains(&(line, "ACTIVE -> FAILED".to_owned())),
                "missing stale transition at worker{i} line {line}: {stale:?}"
            );
        }
    }

    // User promise with subsumed havoc enables `single_active_run` while
    // `follow == values` (#93) and keeps exact everystate/TLC parity.
    let user_ir = job_ir_with(
        &["OPEN", "CLOSED"],
        &["CLOSED"],
        &[],
        vec![json!({"name": "balance", "at": "prisma/schema.prisma:10:3"})],
        vec![json!({
            "name": "non-negative",
            "entity": "Job",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "balance"}, ">=", 0]},
        })],
        vec![
            process(
                "Jobs.havoc",
                1,
                vec![json!({"op": "havoc", "entity": "Job", "at": at(2)})],
            ),
            process(
                "Jobs.bump",
                10,
                vec![
                    read("r", 11),
                    json!({
                        "op": "if",
                        "cond": {"cmp": ["r.balance", "<", 0]},
                        "at": at(12),
                        "then": [{"op": "throw", "at": at(12)}],
                    }),
                    json!({
                        "op": "write",
                        "entity": "Job",
                        "row": {"id": "id"},
                        "where": "any",
                        "set": {"balance": {"add": 1}},
                        "on_no_match": "noop",
                        "at": at(13),
                    }),
                ],
            ),
        ],
    );
    let dir = std::env::temp_dir().join(format!("anabasis-sar-user-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let urep = run_check(&user_ir, Checker::everystate(), Some(dir.clone()));
    let ptla = std::fs::read_to_string(dir.join("Anabasis_Job_P_non_negative.tla"))
        .expect("user promise tla");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        ptla.contains("active = 0"),
        "user promise under subsumed havoc with follow == values uses single_active_run:\n{ptla}"
    );
    for checker in checkers() {
        let rep = run_check(&user_ir, checker, None);
        assert_eq!(rep.promises[0].verdict, urep.promises[0].verdict);
        assert_eq!(rep.promises[0].states, urep.promises[0].states);
    }
}

/// `.github/scripts/catch-project.py` with 8 methods on one entity finishes
/// within the default budget with real verdicts (zero `too-large`) and exact
/// `everystate`/TLC parity on both the issue shape and the default shape.
#[test]
fn catch_project_eight_methods_finishes_with_real_verdicts_on_both_checkers() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .expect("workspace root");
    let script = root.join(".github/scripts/catch-project.py");

    for (tag, extra) in [
        (
            "issue-8",
            vec![
                "--services",
                "1",
                "--methods",
                "8",
                "--throws",
                "2",
                "--depth",
                "1",
                "--tries",
                "1",
            ],
        ),
        // With no-op loop `afterCommit` hooks modeled precisely (0 havocs, no
        // false havoc-subsumption collapse), chained try/catch (`tries=2`) plus
        // `runTransaction` + loop-`afterCommit` finishes with real verdicts.
        (
            "chained-4",
            vec![
                "--services",
                "1",
                "--methods",
                "4",
                "--throws",
                "2",
                "--depth",
                "1",
                "--tries",
                "2",
            ],
        ),
    ] {
        let dir = std::env::temp_dir().join(format!("anabasis-catch-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let status = Command::new("python3")
            .arg(&script)
            .arg(&dir)
            .args(&extra)
            .status()
            .expect("python3 runs catch-project.py");
        assert!(status.success(), "{tag}: catch-project.py failed");

        let ir = anabasis::extract(&dir).unwrap_or_else(|e| panic!("{tag}: extract failed: {e:?}"));
        let mut results = Vec::new();
        for checker in checkers() {
            let name = checker.name();
            let rep = check::check(
                &ir,
                &Options {
                    checker,
                    instances: check::DEFAULT_INSTANCES,
                    values: check::DEFAULT_VALUES,
                    rows: check::DEFAULT_ROWS,
                    symmetry: check::DEFAULT_SYMMETRY,
                    budget: Budget::default(),
                    scope: check::Scope::default(),
                    entity_scopes: Default::default(),
                    out: None,
                },
            )
            .unwrap_or_else(|e| panic!("{tag} {name}: {e:?}"));
            let ent = &rep.entities[0];
            assert!(
                !rep.too_large(),
                "{tag} {name}: expected real verdicts, got too-large: {:?}",
                ent.notes
            );
            let summary: Vec<(Promise, Verdict, usize)> = ent
                .promises
                .iter()
                .map(|p| (p.promise, p.verdict, p.per_place().count()))
                .collect();
            results.push((name, ent.states, summary));
        }
        let _ = std::fs::remove_dir_all(&dir);
        for pair in results.windows(2) {
            assert_eq!(
                pair[0].1, pair[1].1,
                "{tag}: {} and {} state counts differ",
                pair[0].0, pair[1].0
            );
            assert_eq!(
                pair[0].2, pair[1].2,
                "{tag}: {} and {} verdicts/findings differ",
                pair[0].0, pair[1].0
            );
        }
    }
}

/// Regression tests closing Clean-Context Review Round 1 findings:
/// 1. `post_outcome_domain` must not assume a bulk `Write` `Hit` assigns its
///    bound field (in multi-row mode `bulk_write` leaves it `"other"`).
/// 2. `is_silent_read` must not drop a fieldless numeric comparison (`1 = 2`).
/// 3. A read-only process whose sole silent read drops to `actions.is_empty()`
///    is emitted as stateless (no unused `p{pid}` or `SYMMETRY Sym`).
#[test]
fn round1_review_soundness_and_precision_guards() {
    // 1. Bulk write `Hit` with bind + `status(res, [NEW])` in a 2-row promise
    //    model inside a transaction: `else` rolls back `NEW -> OPEN` so `OPEN`
    //    never commits, and `Miss` never produces `OPEN`. Only `Hit` taking
    //    `status(res, [NEW])` (feasible because `bulk_write` leaves `b_res =
    //    "other"`) sees its own uncommitted `OPEN` and commits `DONE`.
    //    Dropping `bulk: false` in `post_outcome_domain` falsely prunes that
    //    step and makes `never-done` falsely pass (`Holds`).
    let bulk_ir: Ir = serde_json::from_value(json!({
        "ir": 17,
        "entities": [{
            "name": "Job",
            "status": {"field": "status", "enum": "JobStatus", "at": "prisma/schema.prisma:1:3"},
            "default": "NEW",
            "terminal": [],
            "generated": [],
            "states": [
                {"name": "NEW", "at": "prisma/schema.prisma:2:3"},
                {"name": "OPEN", "at": "prisma/schema.prisma:3:3"},
                {"name": "DONE", "at": "prisma/schema.prisma:4:3"},
            ],
            "fields": [],
        }],
        "processes": [
            process(
                "Jobs.create",
                5,
                vec![json!({
                    "op": "create",
                    "entity": "Job",
                    "status": "NEW",
                    "at": at(6),
                })],
            ),
            process(
                "Jobs.bulkFail",
                10,
                vec![json!({
                    "op": "transaction",
                    "isolation": "read_committed",
                    "at": at(10),
                    "body": [
                        {
                            "op": "write",
                            "entity": "Job",
                            "row": "*",
                            "where": {"in": ["NEW"]},
                            "to": "OPEN",
                            "bind": "res",
                            "on_no_match": "noop",
                            "at": at(11),
                        },
                        {
                            "op": "if",
                            "cond": {"status": "res", "in": ["NEW"]},
                            "at": at(12),
                            "then": [{
                                "op": "write",
                                "entity": "Job",
                                "row": {"id": "id"},
                                "where": {"in": ["OPEN"]},
                                "to": "DONE",
                                "on_no_match": "noop",
                                "at": at(13),
                            }],
                            "else": [{"op": "throw", "at": at(14)}],
                        },
                    ],
                })],
            ),
        ],
        "transition_tables": [],
        "promises": [{
            "name": "never-done",
            "entity": "Job",
            "rows": ["a", "b"],
            "at": "anabasis.promises.ts:1:1",
            "holds": {"and": [
                {"cmp": [{"field": "status", "row": "a"}, "!=", "DONE"]},
                {"cmp": [{"field": "status", "row": "b"}, "!=", "DONE"]},
            ]},
        }],
        "uncovered": [],
    }))
    .expect("valid IR");
    for checker in checkers() {
        let rep = run_check(&bulk_ir, checker, None);
        assert_eq!(
            rep.promises[0].verdict,
            Verdict::Violated,
            "bulk write Hit leaves bind unknown in multi-row mode; !matched(res) must stay feasible"
        );
    }

    // 2. Fieldless numeric comparison (`1 = 2`) after a silent read must NOT be dropped.
    let cmp_ir = job_ir_with(
        &["OPEN"],
        &[],
        &[],
        vec![json!({"name": "balance", "at": "prisma/schema.prisma:10:3"})],
        vec![json!({
            "name": "non-negative",
            "entity": "Job",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"cmp": [{"field": "balance"}, ">=", 0]},
        })],
        vec![process(
            "Jobs.constFalse",
            20,
            vec![
                read("row", 21),
                json!({
                    "op": "if",
                    "cond": {"cmp": [1, "=", 2]},
                    "at": at(22),
                    "then": [{
                        "op": "write",
                        "entity": "Job",
                        "row": {"id": "id"},
                        "where": "any",
                        "set": {"balance": {"sub": 1}},
                        "on_no_match": "noop",
                        "at": at(23),
                    }],
                }),
            ],
        )],
    );
    for checker in checkers() {
        let rep = run_check(&cmp_ir, checker, None);
        assert_eq!(
            rep.promises[0].verdict,
            Verdict::Holds,
            "unsatisfiable constant comparison `1 = 2` after silent read must not be dropped"
        );
    }

    // 3. Read-only process reduced to zero actions is stateless (no `p1` or `SYMMETRY Sym`).
    let ro_ir = job_ir(
        &["PENDING", "DONE"],
        &["DONE"],
        &["id"],
        vec![
            process("Jobs.peek", 30, vec![read("row", 31)]),
            process("Jobs.finish", 40, vec![write_in(&["PENDING"], "DONE", 41)]),
        ],
    );
    let (rep, tla) = spec_of(&ro_ir, "empty-actions-stateless");
    assert!(
        !tla.contains("p1 =") && !tla.contains("SYMMETRY Sym"),
        "empty-action process must be stateless and not emit p1/Sym:\n{tla}"
    );
    assert_eq!(rep.entities[0].states, 2);
}

/// Regression test closing Clean-Context Review Round 2 Finding #1:
/// On a user promise where `status` is tracked (`narrows` is always empty in
/// promise mode), `is_silent_read` MUST NOT bypass a read whose branch tests
/// `row.status` and rejects some statuses.
#[test]
fn round2_user_promise_status_guard_after_read_is_preserved() {
    let ir = job_ir_with(
        &["PENDING", "ACTIVE"],
        &[],
        &[],
        vec![json!({"name": "balance", "at": "prisma/schema.prisma:10:3"})],
        vec![json!({
            "name": "pending-non-negative",
            "entity": "Job",
            "at": "anabasis.promises.ts:1:1",
            "holds": {"or": [
                {"cmp": [{"field": "status"}, "!=", "PENDING"]},
                {"cmp": [{"field": "balance"}, ">=", 0]},
            ]},
        })],
        vec![
            process(
                "Jobs.create",
                10,
                vec![json!({
                    "op": "create",
                    "entity": "Job",
                    "status": "PENDING",
                    "set": {"balance": 0},
                    "at": at(11),
                })],
            ),
            process(
                "Jobs.chargeIfActive",
                20,
                vec![
                    read("row", 21),
                    json!({
                        "op": "if",
                        "cond": {"status": "row", "not_in": ["ACTIVE"]},
                        "at": at(22),
                        "then": [{"op": "throw", "at": at(22)}],
                    }),
                    json!({
                        "op": "write",
                        "entity": "Job",
                        "row": {"id": "id"},
                        "where": "any",
                        "set": {"balance": {"sub": 1}},
                        "on_no_match": "noop",
                        "at": at(23),
                    }),
                ],
            ),
        ],
    );
    for checker in checkers() {
        let rep = run_check(&ir, checker, None);
        assert_eq!(
            rep.promises[0].verdict,
            Verdict::Holds,
            "status guard after read on a user promise must not be bypassed"
        );
    }
}
